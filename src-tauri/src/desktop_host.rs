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
use crate::scene_runtime::{SceneRuntime, SoundRng};
use parking_lot::Mutex;
use serde::Serialize;
use std::collections::{HashMap, HashSet};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tauri::{AppHandle, Emitter};
use truongpaper_core::AppSettings;
use truongpaper_platform::ScreenRect;
use truongpaper_renderer::{
    clamp_transition_duration, downscale_for_display, next_view_id, transition_progress,
    upload_rgba_texture, CompositorPipeline, CompositorUniforms, FitMode, FrameUniformInputs,
    RgbaImageData, SceneRenderer, VideoFrameSource, VideoPlaybackSettings, WebCursorEventKind,
};
use truongpaper_scenescript::CursorEventKind;
use truongpaper_we_formats::WeVirtualFileSystem;

/// Fallback frame rate for `fps_cap = "display_native"` when the display rate is unknown and
/// for invalid values.
pub const DEFAULT_FPS: u32 = 60;
/// Sane range for a display-native rate: below 24 Hz is not a display mode worth pacing to,
/// above 480 Hz no panel reports one.
pub const MIN_NATIVE_FPS: u32 = 24;
pub const MAX_NATIVE_FPS: u32 = 480;
/// Stack for the render thread and the scene-load worker: scene loading and SceneScript run
/// deep recursion there, and the default 8 MiB (2 MiB on Windows) stack overflows on scenes
/// whose scripts recurse, killing the process. The photo decode worker runs no scripts and
/// keeps the default.
pub const SCRIPT_STACK_SIZE: usize = 16 * 1024 * 1024;
/// Longest sleep while nothing animates. The render thread blocks on the host's change signal
/// ([`WallpaperHost::wait_for_change`]); this timeout only covers state that has no signal
/// (display sleep, platform window notifications).
pub const IDLE_WAIT: Duration = Duration::from_millis(250);
/// Retry delay after a frame could not be drawn (surface lost / timeout).
const RETRY_WAIT: Duration = Duration::from_millis(50);
/// How long a `sync_content` pass treats a webview-preview label with no
/// registered window yet as "insert pending" rather than vanished: the
/// build registers its `WINDOWS` entry only after the load gate (up to
/// ~12 s), and a pass landing between `set_runtime` and that insert must
/// defer (retry next pass without recording the generation or clearing
/// retry state) instead of reading the label as gone for good. Past this
/// grace with still no window, the label really has vanished and the
/// vanished clears apply so the loop cannot spin on it forever.
const PREVIEW_INSERT_GRACE: Duration = Duration::from_secs(20);
/// Safety-net refresh of the shared monitor geometry; real changes arrive as display
/// notifications (`take_changed`) which invalidate the cache immediately.
const GEOMETRY_REFRESH: Duration = Duration::from_secs(15);
/// First retry delay for displays whose surface creation failed during a rebuild; doubled
/// on each still-partial retry up to [`PARTIAL_RETRY_MAX`].
const PARTIAL_RETRY_INITIAL: Duration = Duration::from_secs(2);
const PARTIAL_RETRY_MAX: Duration = Duration::from_secs(30);

/// Next partial-rebuild retry delay: double the current one, capped.
fn next_partial_retry_delay(current: Duration) -> Duration {
    (current * 2).min(PARTIAL_RETRY_MAX)
}

/// Photo-decode retry delay for the `attempt`-th consecutive failure (0-based):
/// the same 2 s doubling-to-30 s schedule as [`next_partial_retry_delay`], so a
/// permanently corrupt photo backs off (2, 4, 8, 16, 30, 30...) instead of
/// re-decoding and warning every [`PARTIAL_RETRY_INITIAL`] forever. The attempt
/// counter resets only on a successful install (decode *and* texture upload;
/// see `finish_photo`). Scene loads (`finish_scene`) share this schedule for
/// their paced reload retry.
fn photo_retry_delay(attempt: u32) -> Duration {
    let mut delay = PARTIAL_RETRY_INITIAL;
    // Four doublings reach the cap (2 -> 4 -> 8 -> 16 -> 30); further attempts
    // stay capped, so never iterate more than that.
    for _ in 0..attempt.min(4) {
        delay = next_partial_retry_delay(delay);
    }
    delay
}

/// Whether a `sync_content` resubmit starts a fresh photo-decode chain for
/// `generation`: only a genuinely different previously-synced generation
/// resets the failure counter. A same-generation resync (span/cap change or
/// a stale-canvas fall-through, which reaches the reset below with the
/// synced generation still recorded) must keep the counter escalating, and
/// so must a backoff retry, which forgets the synced generation as `None`
/// before resubmitting. Pure; unit tested.
fn photo_retry_reset_for_sync(previous_generation: Option<u64>, generation: u64) -> bool {
    matches!(previous_generation, Some(previous) if previous != generation)
}

/// Whether a decoded photo that the worker delivered may still be installed
/// (and, on failure, may arm its paced retry and error emission): it must
/// still be the host's current generation for its monitor. The renderer's
/// own synced generation lags the host between a `set_runtime` landing and
/// the next `sync_content` pass, so a decode superseded in that window
/// would otherwise pass `finish_photo`'s renderer-side check, install (or
/// fail-arm) against a generation the host has already replaced. `None`
/// (the host has no entry for the monitor) keeps the renderer-side checks
/// as the authority. Pure; unit tested.
fn photo_done_is_current(host_generation: Option<u64>, done_generation: u64) -> bool {
    host_generation.is_none_or(|host_generation| host_generation == done_generation)
}

/// Keys of a scene-properties JSON object (empty when it does not parse as
/// one). Pure; unit tested.
#[allow(dead_code)]
fn property_keys(json: &str) -> HashSet<String> {
    serde_json::from_str::<serde_json::Map<String, serde_json::Value>>(json)
        .map(|map| map.keys().cloned().collect())
        .unwrap_or_default()
}

/// Canonical string for a property value, object keys sorted recursively
/// so the same value serializes identically whether it arrived in the
/// host's merged descriptor JSON or in a drained delta JSON.
fn canonical_property_value(value: &serde_json::Value) -> String {
    match value {
        serde_json::Value::Object(map) => {
            let mut entries: Vec<(&String, &serde_json::Value)> = map.iter().collect();
            entries.sort_by(|a, b| a.0.cmp(b.0));
            let parts: Vec<String> = entries
                .iter()
                .map(|(key, value)| {
                    format!(
                        "{}:{}",
                        serde_json::Value::String((*key).clone()),
                        canonical_property_value(value)
                    )
                })
                .collect();
            format!("{{{}}}", parts.join(","))
        }
        serde_json::Value::Array(items) => {
            let parts: Vec<String> = items.iter().map(canonical_property_value).collect();
            format!("[{}]", parts.join(","))
        }
        other => other.to_string(),
    }
}

/// `(key, canonical value)` pairs of a scene-properties JSON object (empty
/// when it does not parse as one): the set a full apply actually delivered
/// this pass, used to dedupe drained deltas by value, not key alone — a
/// delta carrying a *newer* value for an already-applied key must still
/// land. Pure; unit tested.
fn property_pairs(json: &str) -> HashSet<(String, String)> {
    serde_json::from_str::<serde_json::Map<String, serde_json::Value>>(json)
        .map(|map| {
            map.iter()
                .map(|(key, value)| (key.clone(), canonical_property_value(value)))
                .collect()
        })
        .unwrap_or_default()
}

/// Collapse one scene's drained property-delta batch last-wins per key
/// into a single delta: intermediate values for a key within the same
/// batch never apply (or record a `(key, value)` pair) — only the final
/// value per key reaches the pair filter, so a stale intermediate value
/// cannot flap the scene backwards and the recorded pair set holds only
/// the final applied pairs. An unparseable delta anywhere in the batch
/// leaves the batch uncollapsed (the legacy per-delta path:
/// `apply_properties` no-ops on it). Pure; unit tested.
fn collapse_property_deltas(deltas: &[String]) -> Vec<String> {
    let mut merged: serde_json::Map<String, serde_json::Value> = serde_json::Map::new();
    for delta in deltas {
        let Ok(map) = serde_json::from_str::<serde_json::Map<String, serde_json::Value>>(delta)
        else {
            return deltas.to_vec();
        };
        for (key, value) in map {
            merged.insert(key, value);
        }
    }
    if merged.is_empty() {
        Vec::new()
    } else {
        vec![serde_json::Value::Object(merged).to_string()]
    }
}

/// A property-delta JSON with the `(key, value)` pairs already applied
/// this pass removed: `None` when nothing remains (every pair was already
/// applied, so applying again would double-apply it). A pair whose value
/// differs from the applied one is kept. An unparseable delta passes
/// through unchanged (the pre-filter behavior: `apply_properties` no-ops
/// on it). Pure; unit tested.
fn delta_properties_excluding(
    changed_json: &str,
    applied: &HashSet<(String, String)>,
) -> Option<String> {
    match serde_json::from_str::<serde_json::Map<String, serde_json::Value>>(changed_json) {
        Ok(map) => {
            let filtered: serde_json::Map<String, serde_json::Value> = map
                .into_iter()
                .filter(|(key, value)| {
                    !applied.contains(&(key.clone(), canonical_property_value(value)))
                })
                .collect();
            if filtered.is_empty() {
                None
            } else {
                Some(serde_json::Value::Object(filtered).to_string())
            }
        }
        Err(_) => Some(changed_json.to_string()),
    }
}

/// Whether a webview-preview label with no registered window may still be an
/// in-flight build's not-yet-inserted window: the renderer has not recorded
/// this generation yet (`set_runtime` landed, the sync pass ran before the
/// build's `WINDOWS` insert) and the label has been missing for less than
/// [`PREVIEW_INSERT_GRACE`]. Past the grace — or once this generation was
/// already synced (its window existed, then vanished) — the label reads as
/// vanished as before. Pure; unit tested.
fn preview_unregistered_deferrable(
    recorded_generation: Option<u64>,
    generation: u64,
    wait_since: Option<(u64, Instant)>,
    now: Instant,
) -> bool {
    recorded_generation != Some(generation)
        && wait_since.is_some_and(|(seen_generation, since)| {
            seen_generation == generation
                && now.saturating_duration_since(since) < PREVIEW_INSERT_GRACE
        })
}
/// Age after which other threads re-query the shared monitor list.
const LIVE_MONITORS_TTL: Duration = Duration::from_secs(5);
/// Largest raw scene-target edge the renderer's size clamp accepts before
/// fitting (mirrors the `px` clamp in `clamp_scene_size` in
/// `scene_renderer.rs`): there is deliberately no per-side 8192 pre-clamp —
/// the device-limit/pixel-budget fit below is the only scaling, exactly as
/// the renderer applies it, so host and renderer targets keep one aspect.
const MAX_SCENE_TARGET_RAW_DIMENSION: f32 = 1.0e6;
/// Most pixels in the host scene target (mirrors the `SceneRenderer` target
/// budget in `truongpaper-renderer`'s `scene_renderer.rs`).
const MAX_SCENE_TARGET_PIXELS: u64 = 40_000_000;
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
/// Displays were added, removed or changed size: the UI reloads its display list. No payload.
pub const EVENT_MONITORS_CHANGED: &str = "monitors://changed";
/// First delay before the render thread retries after a setup failure / panic.
const INITIAL_BACKOFF: Duration = Duration::from_secs(1);
/// Longest delay between render thread restarts.
const MAX_BACKOFF: Duration = Duration::from_secs(30);
/// Scene run time after which the second diagnostics snapshot is taken.
const DIAGNOSTICS_SETTLE_SECS: f32 = 2.0;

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

/// The runtime one display renders in span mode: the span source's runtime when span mode is
/// on, the source runtime is span-eligible (photo / scene) and this display's own runtime does
/// not keep it per-display (Web / Video / Application stay on their own display); otherwise
/// the display's own runtime.
pub fn spanned_runtime<'a>(
    span_on: bool,
    own: Option<&'a MonitorRuntime>,
    span_rt: Option<&'a MonitorRuntime>,
) -> Option<&'a MonitorRuntime> {
    if display_is_spanned(span_on, own, span_rt) {
        span_rt
    } else {
        own
    }
}

/// `true` when `own`'s display draws the span source's runtime (see [`spanned_runtime`]): span
/// mode on, the span source eligible, and this display not pinned to its own window. A display
/// with no runtime yet spans once the source is eligible.
pub fn display_is_spanned(
    span_on: bool,
    own: Option<&MonitorRuntime>,
    span_rt: Option<&MonitorRuntime>,
) -> bool {
    span_on
        && span_rt.is_some_and(|rt| rt.active.span_eligible())
        && !own.is_some_and(|rt| span_unsupported(&rt.active))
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

/// Geometries last announced to the frontend with [`EVENT_MONITORS_CHANGED`],
/// persisted across renderer runs (the supervisor and every `run_renderer`
/// share this thread/process). Updated *only* when that event is actually
/// emitted (or seeded as the first baseline, which emits nothing): a change
/// that was merely observed, consumed, or deferred by a dying run therefore
/// stays announceable by the next supervisor/entry check, instead of being
/// baselined away by the fresh query that starts the next run.
static LAST_ANNOUNCED_MONITOR_GEOMETRIES: Mutex<Option<Vec<MonitorGeometry>>> = Mutex::new(None);

/// Whether `current` differs from the last *announced* geometries, and the
/// hotplug restore ids that announcement must carry. `None` last (nothing
/// announced/seeded yet) and unchanged-current both announce nothing: the
/// first baseline is seeded silently so startup does not fake a hotplug for
/// every display. The baseline is deliberately the last announced set, not a
/// fresh pre-sleep/pre-entry query — either query can already observe a
/// change whose flag a dying run (or the backoff sleep itself) consumed, and
/// diffing against it would report "unchanged" and never emit.
pub fn monitors_change_announcement(
    last_announced: Option<&[MonitorGeometry]>,
    current: &[MonitorGeometry],
) -> Option<Vec<String>> {
    let last_announced = last_announced?;
    let restore_ids = hotplug_restore_ids(
        &last_announced
            .iter()
            .map(|g| g.id.clone())
            .collect::<Vec<_>>(),
        &current.iter().map(|g| g.id.clone()).collect::<Vec<_>>(),
    );
    (surface_geometry_changed(last_announced, current) || !restore_ids.is_empty())
        .then_some(restore_ids)
}

/// Announces a monitor change iff `current` differs from the last announced
/// geometries (see [`monitors_change_announcement`]): notes the hotplug
/// restores, emits [`EVENT_MONITORS_CHANGED`], and records `current` as
/// last-announced only on a successful emit. Called by the supervisor after
/// every backoff sleep regardless of who consumed the display-change flag,
/// at `run_renderer` entry (covering supervisor paths that restart without
/// a sleep, e.g. a GPU change), and at the render loop's own emit sites.
fn announce_monitors_changed(app: &AppHandle, current: &[MonitorGeometry]) -> bool {
    let announcement = {
        let last = LAST_ANNOUNCED_MONITOR_GEOMETRIES.lock();
        monitors_change_announcement(last.as_deref(), current)
    };
    let Some(restore_ids) = announcement else {
        // First baseline (seed silently) or already announced: nothing emits,
        // so the recorded set must not move.
        let mut last = LAST_ANNOUNCED_MONITOR_GEOMETRIES.lock();
        if last.is_none() {
            *last = Some(current.to_vec());
        }
        return false;
    };
    for id in &restore_ids {
        crate::scheduler::note_monitor_disconnected(id);
    }
    if app.emit(EVENT_MONITORS_CHANGED, ()).is_err() {
        return false;
    }
    *LAST_ANNOUNCED_MONITOR_GEOMETRIES.lock() = Some(current.to_vec());
    true
}

/// Size of the union of `geoms` in logical points (one consistent space on every
/// platform: macOS lays displays out in points, so a per-monitor-scaled physical
/// rect mixes spaces — each origin is points × its own scale — and unions wrongly).
fn logical_union_size(geoms: &[MonitorGeometry]) -> (f64, f64) {
    let min_x = geoms.iter().map(|g| g.logical.x).fold(f64::MAX, f64::min);
    let min_y = geoms.iter().map(|g| g.logical.y).fold(f64::MAX, f64::min);
    let max_x = geoms
        .iter()
        .map(|g| g.logical.x + g.logical.width)
        .fold(f64::MIN, f64::max);
    let max_y = geoms
        .iter()
        .map(|g| g.logical.y + g.logical.height)
        .fold(f64::MIN, f64::max);
    ((max_x - min_x).max(0.0), (max_y - min_y).max(0.0))
}

/// Largest pixel size a photo may be displayed at: the biggest display, or the union canvas
/// in span mode. Photos are decoded no larger than this (plus headroom).
pub fn photo_display_cap(geoms: &[MonitorGeometry], span: bool) -> (u32, u32) {
    if geoms.is_empty() {
        return (1920, 1080);
    }
    if span && geoms.len() > 1 {
        if cfg!(target_os = "windows") {
            // Windows lays displays out in physical pixels (one virtual-screen
            // space), so the physical union is already one consistent space.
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
        // Everywhere else (macOS in particular) the span canvas lives in logical
        // points (see `span_transform`): union those rects, then scale the canvas
        // by the sharpest display's own scale so no spanned slice is decoded
        // below its native resolution. Unioning the per-monitor-scaled physical
        // rects instead mixed spaces and under-capped the decode.
        let (w, h) = logical_union_size(geoms);
        let scale_of = |physical: u32, logical: f64| {
            if logical > 0.0 {
                let s = f64::from(physical) / logical;
                if s.is_finite() && s > 0.0 {
                    return s;
                }
            }
            1.0
        };
        let sx = geoms
            .iter()
            .map(|g| scale_of(g.physical.2, g.logical.width))
            .fold(1.0f64, f64::max);
        let sy = geoms
            .iter()
            .map(|g| scale_of(g.physical.3, g.logical.height))
            .fold(1.0f64, f64::max);
        let cap = |v: f64| (v.round().clamp(1.0, f64::from(u32::MAX)) as u32).max(1);
        return (cap(w * sx), cap(h * sy));
    }
    geoms.iter().fold((1, 1), |acc, g| {
        (acc.0.max(g.physical.2), acc.1.max(g.physical.3))
    })
}

/// The span canvas size scenes see as `engine.screenResolution`: the union of the
/// displays in the one consistent span space (logical points off Windows, where
/// the physical union is divided by the span source's scale as before).
pub fn span_canvas_size(geoms: &[MonitorGeometry]) -> Option<[f32; 2]> {
    if geoms.len() <= 1 {
        return None;
    }
    if cfg!(target_os = "windows") {
        let (w, h) = photo_display_cap(geoms, true);
        let scale = span_source_monitor(geoms)
            .and_then(|id| geoms.iter().find(|g| g.id == id))
            .and_then(|g| {
                (g.logical.width > 0.0)
                    .then_some((f64::from(g.physical.2) / g.logical.width) as f32)
            })
            .unwrap_or(1.0);
        return Some(scene_monitor_size(w, h, scale));
    }
    let (w, h) = logical_union_size(geoms);
    Some([w.round() as f32, h.round() as f32])
}

/// The span canvas size a display's own scene job must load against: the union
/// canvas only when this display actually draws spanned (the same
/// [`display_is_spanned`] gate the frame draw uses). A display drawn unspanned
/// (its own pinned runtime, or no eligible span source) loads its scene at its
/// own size, so scripts sizing from `screenResolution` never lay out against a
/// union canvas they are not drawn on.
pub fn display_span_size(
    span_on: bool,
    own: Option<&MonitorRuntime>,
    span_rt: Option<&MonitorRuntime>,
    geoms: &[MonitorGeometry],
) -> Option<[f32; 2]> {
    display_is_spanned(span_on, own, span_rt)
        .then(|| span_canvas_size(geoms))
        .flatten()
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
    /// Scene diagnostics are still pending (a deferred clear, or a scene whose
    /// settle snapshot has not been emitted): skipping would strand them
    /// until the next unrelated host change.
    pub diagnostics_pending: bool,
    /// A scene was newly blocked by the fault ledger since the last pass:
    /// skipping would strand the blocked scene (its `fail_scene` never runs)
    /// until the next unrelated host change.
    pub fault_blocked: bool,
    /// A webview preview decode is deferred until its reveal window opens
    /// (`sync_content` saw the preview not showable and did not submit):
    /// skipping would strand it — the reveal expiry is wall-clock only, no
    /// host change ever reopens the gate for it.
    pub preview_retry_pending: bool,
    /// A failed photo decode's paced retry came due: skipping would strand
    /// the retry (its due time is wall-clock only, no host change reopens
    /// the gate for it).
    pub photo_retry_due: bool,
    /// An embedded-video pause/settings dispatch timed out and is not yet
    /// confirmed applied (`SceneState::video_sync_pending`): skipping would
    /// strand it — a paused scene is otherwise idle, so no animating/retry
    /// term reopens the gate and the decoder keeps playing audibly.
    pub video_sync_pending: bool,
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
        && !s.diagnostics_pending
        && !s.fault_blocked
        && !s.preview_retry_pending
        && !s.photo_retry_due
        && !s.video_sync_pending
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

/// `Some(current)` when diagnostics differ from what was last emitted — including an
/// empty `current` when `last_sent` was non-empty: the empty list is the clear signal,
/// and suppressing it stranded the previous scene's messages in the UI forever.
pub fn diagnostics_to_emit(current: &[String], last_sent: &[String]) -> Option<Vec<String>> {
    (current != last_sent).then(|| current.to_vec())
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

/// Crash-loop guard: remembers which scene was being loaded or drawn, counts the GPU errors and
/// render-thread panics it caused, and blocks it once it keeps doing so. Without it a scene that
/// triggers a deterministic validation error is restored and reloaded after every restart of the
/// renderer, which shows a black desktop in a loop.
#[derive(Debug, Default)]
pub struct FaultLedger {
    /// Scene being loaded or drawn right now.
    current: Option<String>,
    errors: HashMap<String, Vec<Instant>>,
    panics: HashMap<String, u32>,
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

    pub fn take_newly_blocked(&mut self) -> Vec<String> {
        std::mem::take(&mut self.fresh)
    }

    /// Scene keys whose block expired since the last call (entries
    /// removed): the render loop reloads a monitor still showing the
    /// blocked failure for such a key instead of leaving the failure
    /// card up until the next generation change. `blocked_at` already
    /// reads expired blocks as unblocked; this only *reports* the
    /// transition once (and prunes the stale entry).
    pub fn take_expired_blocks(&mut self) -> Vec<String> {
        let now = Instant::now();
        let expired: Vec<String> = self
            .blocked
            .iter()
            .filter(|(_, t)| now.saturating_duration_since(**t) >= FAULT_BLOCK_FOR)
            .map(|(key, _)| key.clone())
            .collect();
        for key in &expired {
            self.blocked.remove(key);
        }
        expired
    }
}

static SCENE_FAULTS: Mutex<Option<FaultLedger>> = Mutex::new(None);

/// Renderer-live diagnostics snapshot for the panic path: per monitor, its
/// pending `diag_clear` wallpaper and its live scene's wallpaper, refreshed
/// by `MonitorRenderer::mark_current` every pass. When the render thread
/// panics, the monitors (and their pending clears / still-live previous
/// scenes) are dropped by the unwind before the supervisor can read them;
/// the host snapshot alone knows only the *current* host runtime, so the
/// supervisor merges this snapshot's clears into its panic emits.
static RENDERER_DIAG_SNAPSHOT: Mutex<Vec<(String, Option<Option<String>>, Option<String>)>> =
    Mutex::new(Vec::new());

fn with_faults<R>(f: impl FnOnce(&mut FaultLedger) -> R) -> R {
    f(SCENE_FAULTS.lock().get_or_insert_with(FaultLedger::default))
}

fn scene_blocked(desc: &SceneDescriptor) -> bool {
    with_faults(|l| l.is_blocked(&scene_key(desc)))
}

/// Drops a removed monitor incarnation's panic-path snapshot entry (see
/// [`RENDERER_DIAG_SNAPSHOT`]): a kept/carried monitor's entry is refreshed
/// by `mark_current` every pass, but a dropped monitor never marks again,
/// so its stale pending-clear/live-scene pair would otherwise linger until
/// the next panic consumed it (emitting a clear for a gone display).
fn prune_renderer_diag_snapshot(monitor_id: &str) {
    RENDERER_DIAG_SNAPSHOT
        .lock()
        .retain(|(id, _, _)| id != monitor_id);
}

/// Pixel size of the host scene target, mirroring the renderer's `px`
/// conversion in `clamp_scene_size` exactly: finite values round and clamp
/// to `1..=1e6`, non-finite values become 1. (`f32::clamp` passes NaN
/// through and `NaN as u32` is 0, which `create_texture` rejects.)
fn scene_target_dimension(v: f32) -> u32 {
    if v.is_finite() {
        v.round().clamp(1.0, MAX_SCENE_TARGET_RAW_DIMENSION) as u32
    } else {
        1
    }
}

/// Host scene-target extent for a scene of `scene_w`×`scene_h`: the exact
/// clamp `SceneRenderer` applies to its own targets (`fit_extent` over
/// `clamp_scene_size`'s converted size in `scene_renderer.rs`, private
/// there) — each side converted by [`scene_target_dimension`] (no per-side
/// 8192 pre-clamp, which distorted aspect on oversized scenes), then scaled
/// down aspect-kept to the device's `max_texture_dimension_2d` and the
/// [`MAX_SCENE_TARGET_PIXELS`] budget. Never returns a zero side. Pure;
/// unit tested.
fn scene_target_extent(scene_w: f32, scene_h: f32, device_max_dimension: u32) -> (u32, u32) {
    let (w, h) = (
        scene_target_dimension(scene_w),
        scene_target_dimension(scene_h),
    );
    let max_dim = device_max_dimension.max(1);
    let mut scale = 1.0f64
        .min(max_dim as f64 / w as f64)
        .min(max_dim as f64 / h as f64);
    let px = w as f64 * h as f64 * scale * scale;
    if px > MAX_SCENE_TARGET_PIXELS as f64 {
        scale *= (MAX_SCENE_TARGET_PIXELS as f64 / px).sqrt();
    }
    if scale >= 1.0 {
        return (w, h);
    }
    let fit = |v: u32| ((v as f64 * scale).floor() as u32).clamp(1, max_dim);
    (fit(w), fit(h))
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

/// `AppSettings::multi_monitor_mode == "span"`.
pub fn is_span_mode(mode: &str) -> bool {
    mode == "span"
}

// ---------------------------------------------------------------------------------------------
// Pure helpers (unit tested)
// ---------------------------------------------------------------------------------------------

/// Display-native frame rate for a measured refresh rate: rounded and clamped to
/// [`MIN_NATIVE_FPS`]..=[`MAX_NATIVE_FPS`]. Unknown or invalid rates fall back to
/// [`DEFAULT_FPS`].
pub fn native_fps(refresh_rate_hz: Option<f64>) -> u32 {
    match refresh_rate_hz {
        Some(rate) if rate.is_finite() && rate > 0.0 => {
            (rate.round() as u32).clamp(MIN_NATIVE_FPS, MAX_NATIVE_FPS)
        }
        _ => DEFAULT_FPS,
    }
}

/// Frames per second for `AppSettings::fps_cap` (`30 | 60 | 120 | "display_native"`), with an
/// optional measured display refresh rate for the native cap. Tauri's monitor API reports no
/// refresh rate, so the render loop passes the OS-reported rate of the primary display;
/// explicit numeric caps always win over it.
pub fn fps_for_cap_with_rate(fps_cap: &serde_json::Value, refresh_rate_hz: Option<f64>) -> u32 {
    match fps_cap.as_u64() {
        Some(v @ (30 | 60 | 120)) => v as u32,
        _ if fps_cap.as_str() == Some("display_native") => native_fps(refresh_rate_hz),
        _ => DEFAULT_FPS,
    }
}

/// Frames per second for `AppSettings::fps_cap` without a display rate (native falls back to
/// [`DEFAULT_FPS`]).
pub fn fps_for_cap(fps_cap: &serde_json::Value) -> u32 {
    fps_for_cap_with_rate(fps_cap, None)
}

/// Frame interval for `AppSettings::fps_cap` with an optional display refresh rate.
pub fn frame_interval_with_rate(
    fps_cap: &serde_json::Value,
    refresh_rate_hz: Option<f64>,
) -> Duration {
    Duration::from_secs_f64(1.0 / f64::from(fps_for_cap_with_rate(fps_cap, refresh_rate_hz)))
}

/// Frame interval for `AppSettings::fps_cap`.
pub fn frame_interval(fps_cap: &serde_json::Value) -> Duration {
    frame_interval_with_rate(fps_cap, None)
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
/// A known surface set shrinking to empty is a real change, though: every display left, so
/// the surfaces must be torn down (an empty next must not short-circuit to "unchanged" or
/// the dead renderer/window is retained and an identical reconnect reuses it). Display
/// sleep re-enumerates on wake, and the rebuild path restores from there.
pub fn surface_geometry_changed(current: &[MonitorGeometry], next: &[MonitorGeometry]) -> bool {
    (next.is_empty() && !current.is_empty())
        || (!next.is_empty()
            && (current.len() != next.len()
                || current.iter().any(|old| !next.iter().any(|new| old == new))))
}

/// `(stored-at, list, generation, store-seq)` — the generation stamp is what a TTL
/// hit must match: an entry stored before the last invalidation must never
/// be trusted on TTL alone, because the invalidation that bumped the
/// generation clears the cache under the lock *after* bumping, so a reader
/// that loaded the new generation and then locked the cache before the
/// clearer did would otherwise resurrect the pre-change list. The store-seq
/// bumps once per fresh query store, so a TTL hit provably returns the
/// *same* enumeration (Smart Pause confirmations must key on it: two reads
/// of one cached snapshot are not two enumerations).
static LIVE_CACHE: Mutex<
    Option<(
        Instant,
        Vec<crate::commands::monitor::LiveMonitor>,
        u64,
        u64,
    )>,
> = parking_lot::const_mutex(None);
static LIVE_CACHE_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
/// Generation of the shared monitor list, bumped by every invalidation. A
/// query captures it at start: if it changed while the query ran, the query
/// straddles a display notification, so its list (and its store) must not
/// resurrect the pre-invalidation state the invalidation just cleared.
static LIVE_CACHE_GENERATION: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// The monitor list, queried at most once per [`LIVE_MONITORS_TTL`] and shared by the render
/// loop, the webview manager and Smart Pause (each query hops to the main thread).
pub fn live_monitors_cached(app: &AppHandle) -> Vec<crate::commands::monitor::LiveMonitor> {
    live_monitors_cached_stamped(app).0
}

/// [`live_monitors_cached`] with the cache entry's store sequence: TTL hits
/// return the same sequence, a fresh query store bumps it. Callers needing
/// *distinct enumerations* (Smart Pause's partial-list confirmation) key on
/// the sequence changing, never on two reads agreeing.
pub fn live_monitors_cached_stamped(
    app: &AppHandle,
) -> (Vec<crate::commands::monitor::LiveMonitor>, u64) {
    use std::sync::atomic::Ordering;
    'outer: loop {
        let mut generation;
        {
            let cache = LIVE_CACHE.lock();
            // Re-read the generation under the cache lock: an invalidation
            // bumps it before taking this lock to clear, so the generation
            // read here orders against the clear — a stamp mismatch means
            // the entry predates the last display change and must not be
            // TTL-trusted (fall through and re-query instead).
            generation = LIVE_CACHE_GENERATION.load(Ordering::Acquire);
            if let Some((at, list, stamp, seq)) = cache.as_ref() {
                if *stamp == generation && at.elapsed() < LIVE_MONITORS_TTL {
                    return (list.clone(), *seq);
                }
            }
        }
        // Timestamped by query *start*, stored only when no newer-started
        // query has landed meanwhile: two concurrent queries could otherwise
        // store out of order (the slower, older query overwriting the fresher
        // list with a later timestamp and extending its TTL).
        let started = Instant::now();
        let list = live_monitors(app);
        let mut cache = LIVE_CACHE.lock();
        let current = LIVE_CACHE_GENERATION.load(Ordering::Acquire);
        if current != generation {
            // Invalidated while this query ran: its list may predate the
            // display change. Return a newer cached list if one landed
            // under the *current* generation; otherwise re-query under the
            // new generation instead of returning (or storing) this stale
            // one.
            if let Some((_at, cached, _stamp, seq)) = cache
                .as_ref()
                .filter(|(at, _, stamp, _)| *stamp == current && at.elapsed() < LIVE_MONITORS_TTL)
            {
                let cached = (cached.clone(), *seq);
                drop(cache);
                return cached;
            }
            drop(cache);
            continue 'outer;
        }
        if cache.as_ref().is_none_or(|(at, ..)| *at <= started) {
            let seq = LIVE_CACHE_SEQ.fetch_add(1, Ordering::AcqRel) + 1;
            *cache = Some((started, list.clone(), generation, seq));
            return (list, seq);
        }
        // A newer-started query already landed: return ITS list, never the
        // older list this call just queried — unless an invalidation since
        // that store bumped the generation (its stamp is now stale) or the
        // entry's TTL has since elapsed (its query start may be arbitrarily
        // old by the time this call returns), in which case re-query under
        // the new generation / fresh TTL window. Generation and TTL are
        // rechecked here, at return time, not just at store time above.
        {
            let (at, _, stamp, _) = cache.as_ref().expect("newer cache entry");
            if *stamp != LIVE_CACHE_GENERATION.load(Ordering::Acquire)
                || at.elapsed() >= LIVE_MONITORS_TTL
            {
                drop(cache);
                continue 'outer;
            }
        }
        let entry = cache.as_ref().expect("newer cache entry");
        return (entry.1.clone(), entry.3);
    }
}

/// Forgets the shared monitor list (a display notification arrived).
pub fn invalidate_live_monitors() {
    LIVE_CACHE_GENERATION.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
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

/// The primary display's measured refresh rate in Hz, when the OS reports one
/// (`NSScreen::maximumFramesPerSecond` on macOS, `EnumDisplaySettingsW` on Windows).
/// Tauri's monitor API carries no refresh rate, so `monitors_list` uses this for its
/// `refresh_rate_hz` field instead of a hardcoded guess. Blocks briefly (the macOS query
/// hops to the main thread) — callers on async threads should use `spawn_blocking`.
pub fn primary_refresh_hz(app: &AppHandle, geoms: &[MonitorGeometry]) -> Option<f64> {
    platform::DesktopSurfaces::primary_refresh_hz(app, geoms)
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
/// first playing monitor showing it, or the first one showing it when all are paused (so its
/// paused sound layers are kept rather than restarted).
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
    /// Bumped on every `create_except` dispatch and again when its caller times out
    /// waiting: a dispatched-but-unrun closure whose token no longer matches
    /// no-ops instead of creating desktop windows nobody owns (the caller already
    /// returned empty surfaces and may have torn down / retried without them).
    static CREATE_GENERATION: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    /// The dispatch generation currently armed as "abandoned unless the
    /// caller receives": set to the generation before the caller waits,
    /// cleared back to 0 only when the caller actually receives the
    /// surfaces. A closure that already sent therefore decides ownership
    /// deterministically in the wake window instead of racing the
    /// timeout path's store, and a timeout (token left set) is
    /// distinguished from a newer dispatch's generation bump.
    static CREATE_ABANDONED_GENERATION: std::sync::atomic::AtomicU64 =
        std::sync::atomic::AtomicU64::new(0);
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
            self.create_except(app, instance, geoms, &[])
        }

        /// Creates windows/surfaces for every display except those in `keep`, whose
        /// existing windows stay untouched (their surfaces stay valid in the caller's
        /// kept renderers, exactly like the Windows layer). Returns surfaces for the
        /// new windows only.
        fn create_except(
            &mut self,
            app: &AppHandle,
            instance: &Arc<wgpu::Instance>,
            geoms: &[MonitorGeometry],
            keep: &[String],
        ) -> Vec<SurfaceTarget> {
            let (tx, rx) = mpsc::channel();
            let instance = Arc::clone(instance);
            let keep_ids: Vec<String> = keep.to_vec();
            let monitors: Vec<(String, ScreenRect)> =
                geoms.iter().map(|g| (g.id.clone(), g.logical)).collect();
            let generation = CREATE_GENERATION.fetch_add(1, Ordering::SeqCst) + 1;
            let dispatched = app.run_on_main_thread(move || {
                // Timed out (or superseded by a newer dispatch) before running:
                // create nothing — unstaged windows would leak on the desktop.
                if CREATE_GENERATION.load(Ordering::SeqCst) != generation {
                    let _ = tx.send(Vec::new());
                    return;
                }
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
                // Windows of kept displays stay open (their surfaces live on in the
                // caller's kept renderers); every other existing window closes, as
                // `create` has always done. A kept id with no matching screen below
                // is closed here too instead of leaking in `WINDOWS`.
                let existing: Vec<(String, Retained<NSWindow>)> =
                    WINDOWS.with(|w| std::mem::take(&mut *w.borrow_mut()));
                let mut retained: Vec<(String, Retained<NSWindow>)> = Vec::new();
                for (id, window) in existing {
                    if keep_ids.contains(&id) && monitors.iter().any(|(mid, _)| mid == &id) {
                        retained.push((id, window));
                    } else {
                        window.orderOut(None);
                        window.close();
                    }
                }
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
                let mut created: Vec<(String, Retained<NSWindow>)> = Vec::new();
                for ((display_id, window), id) in windows.into_iter().zip(ids) {
                    let Some(monitor_id) = id else {
                        tracing::warn!("display {display_id} has no matching monitor id; skipped");
                        window.orderOut(None);
                        window.close();
                        continue;
                    };
                    // Kept display: the existing window (in `retained`) keeps drawing
                    // through its existing surface; discard the duplicate window
                    // created for this screen and return no surface for it.
                    if keep_ids.contains(&monitor_id)
                        && retained.iter().any(|(rid, _)| rid == &monitor_id)
                    {
                        window.orderOut(None);
                        window.close();
                        continue;
                    }
                    let scale = window.backingScaleFactor().max(1.0);
                    let f = window.frame();
                    let width = (f.size.width * scale).round().max(1.0) as u32;
                    let height = (f.size.height * scale).round().max(1.0) as u32;
                    let keep_id = monitor_id.clone();
                    match surface_for_window(&instance, &window) {
                        Ok(surface) => {
                            out.push(SurfaceTarget {
                                monitor_id,
                                surface,
                                width,
                                height,
                                scale_factor: scale as f32,
                            });
                            created.push((keep_id, window));
                        }
                        Err(err) => {
                            // No surface, no renderer: close the window instead of keeping an
                            // orphaned blank desktop window with no owner.
                            tracing::warn!("desktop surface for {monitor_id}: {err}");
                            window.orderOut(None);
                            window.close();
                        }
                    }
                }
                if CREATE_GENERATION.load(Ordering::SeqCst) != generation {
                    // Superseded while creating: close what was made and put the
                    // retained (kept) windows back, instead of staging surfaces
                    // for a caller that already timed out and moved on.
                    for (_, window) in created {
                        window.orderOut(None);
                        window.close();
                    }
                    WINDOWS.with(|w| {
                        let mut slot = w.borrow_mut();
                        slot.extend(retained);
                    });
                    let _ = tx.send(Vec::new());
                    return;
                }
                WINDOWS.with(|w| {
                    let mut slot = w.borrow_mut();
                    slot.extend(retained);
                    slot.extend(created);
                });
                // Recheck after staging: a timeout/supersede landing between
                // the check above and this send must not hand surfaces to a
                // caller that already moved on — close the staged windows
                // immediately and report nothing (kept windows stay staged).
                if CREATE_GENERATION.load(Ordering::SeqCst) != generation {
                    WINDOWS.with(|w| {
                        let mut slot = w.borrow_mut();
                        let mut kept = Vec::new();
                        for (id, window) in slot.drain(..) {
                            if out.iter().any(|t| t.monitor_id == id) {
                                window.orderOut(None);
                                window.close();
                            } else {
                                kept.push((id, window));
                            }
                        }
                        *slot = kept;
                    });
                    let _ = tx.send(Vec::new());
                    return;
                }
                // Track the created windows by monitor id (they are staged in
                // the WINDOWS registry above, generation-tagged by this
                // closure's token) so a stale-after-send can recover and
                // close exactly them.
                let staged_ids: Vec<String> = out.iter().map(|t| t.monitor_id.clone()).collect();
                let send_failed = tx.send(out).is_err();
                // Close the staged windows only when nobody took the
                // surfaces: the send failed (receiver gone), or this
                // dispatch's own caller timed out and abandoned them.
                // The abandonment token is armed *before* the caller waits
                // (`CREATE_ABANDONED_GENERATION` = this generation, set
                // pre-wait below) and cleared by the caller only when it
                // actually receives the surfaces, so the wake window
                // between this send and the caller's timeout is decided
                // deterministically: poll the token until the caller
                // either takes the surfaces (token cleared) or times out
                // (generation bumped by the timeout path, token left set).
                // A *newer dispatch's* generation bump alone must not close
                // them: the send succeeded and the waiting caller takes
                // them (clearing the token) before any newer dispatch can
                // run on the same (render) thread.
                let abandoned = if send_failed {
                    true
                } else {
                    let poll_deadline = std::time::Instant::now() + Duration::from_secs(12);
                    loop {
                        if CREATE_ABANDONED_GENERATION.load(Ordering::SeqCst) != generation {
                            break false; // caller received and cleared it
                        }
                        if CREATE_GENERATION.load(Ordering::SeqCst) != generation {
                            break true; // caller timed out (past the 10 s wait)
                        }
                        if std::time::Instant::now() >= poll_deadline {
                            break true; // caller never took them
                        }
                        std::thread::sleep(Duration::from_millis(1));
                    }
                };
                if abandoned {
                    WINDOWS.with(|w| {
                        let mut slot = w.borrow_mut();
                        let mut kept = Vec::new();
                        for (id, window) in slot.drain(..) {
                            if staged_ids.contains(&id) {
                                window.orderOut(None);
                                window.close();
                            } else {
                                kept.push((id, window));
                            }
                        }
                        *slot = kept;
                    });
                }
            });
            if let Err(err) = dispatched {
                tracing::warn!("could not reach the main thread for desktop windows: {err}");
                return Vec::new();
            }
            // Arm the abandonment token *before* waiting: the closure's
            // post-send check polls it (see above), so it must already
            // name this generation while the send is in flight. Receiving
            // clears it; timing out leaves it set.
            CREATE_ABANDONED_GENERATION.store(generation, Ordering::SeqCst);
            match rx.recv_timeout(Duration::from_secs(10)) {
                Ok(out) => {
                    // Took the surfaces: disarm the token for this
                    // generation so the closure's wake-window poll sees
                    // ownership transferred and keeps the windows.
                    let _ = CREATE_ABANDONED_GENERATION.compare_exchange(
                        generation,
                        0,
                        Ordering::SeqCst,
                        Ordering::SeqCst,
                    );
                    out
                }
                Err(_) => {
                    // Invalidate the still-queued closure (generation token above):
                    // it must not create desktop windows after this timeout.
                    // The abandonment token stays armed (set pre-wait) so a
                    // closure that already sent its surfaces (into the channel
                    // buffer) knows this caller never took them — unlike a
                    // newer dispatch's bump, which leaves ownership with the
                    // render thread.
                    CREATE_GENERATION.fetch_add(1, Ordering::SeqCst);
                    Vec::new()
                }
            }
        }

        /// `true` once after display hotplug / resolution / scale changes.
        pub fn take_changed(&mut self) -> bool {
            SCREENS_CHANGED.swap(false, Ordering::SeqCst)
        }

        /// macOS keeps the window of a display whose geometry did not change (like
        /// Windows): `create_except` leaves kept windows (and their surfaces) alone
        /// and only recreates the rest, so a partial retry never tears down the
        /// displays that did come up.
        pub const KEEPS_UNCHANGED_WINDOWS: bool = true;

        /// Notifications alone never require new windows on macOS.
        pub fn take_rebuild_required(&mut self) -> bool {
            false
        }

        pub fn recreate_except(
            &mut self,
            app: &AppHandle,
            instance: &Arc<wgpu::Instance>,
            geoms: &[MonitorGeometry],
            keep: &[String],
        ) -> Vec<SurfaceTarget> {
            self.create_except(app, instance, geoms, keep)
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

        /// Releases the desktop window of one display (call after dropping its surface, e.g.
        /// when its renderer setup failed: no orphan blank window may survive).
        pub fn teardown_monitor(&mut self, app: &AppHandle, monitor_id: &str) {
            let monitor_id = monitor_id.to_string();
            let _ = app.run_on_main_thread(move || {
                WINDOWS.with(|w| {
                    let mut w = w.borrow_mut();
                    if let Some(pos) = w.iter().position(|(id, _)| *id == monitor_id) {
                        let (_, window) = w.remove(pos);
                        window.orderOut(None);
                        window.close();
                    }
                });
            });
        }

        /// The primary display's maximum frame rate (`NSScreen::maximumFramesPerSecond`),
        /// matched by rect when possible. Queried on the main thread, like `create`.
        pub fn primary_refresh_hz(app: &AppHandle, geoms: &[MonitorGeometry]) -> Option<f64> {
            let (tx, rx) = mpsc::channel();
            let target = geoms
                .iter()
                .find(|g| g.logical.x.abs() < 0.5 && g.logical.y.abs() < 0.5)
                .or_else(|| geoms.first())
                .map(|g| g.logical);
            let dispatched = app.run_on_main_thread(move || {
                let Some(mtm) = MainThreadMarker::new() else {
                    let _ = tx.send(None);
                    return;
                };
                let screens = NSScreen::screens(mtm);
                // Screen frames are Cocoa (bottom-left); the target rect is Quartz
                // (top-left), so match on the converted rect — origin.y included, or a
                // display stacked above/below the primary could match the wrong screen.
                let primary_h = screens.iter().next().map_or(0.0, |s| s.frame().size.height);
                let picked = target
                    .and_then(|t| {
                        screens.iter().find(|s| {
                            let f = s.frame();
                            let q = truongpaper_platform::cursor::cocoa_rect_to_quartz(
                                ScreenRect::new(
                                    f.origin.x,
                                    f.origin.y,
                                    f.size.width,
                                    f.size.height,
                                ),
                                primary_h,
                            );
                            (q.x - t.x).abs() <= 2.0
                                && (q.y - t.y).abs() <= 2.0
                                && (q.width - t.width).abs() <= 2.0
                                && (q.height - t.height).abs() <= 2.0
                        })
                    })
                    .or_else(|| screens.iter().next());
                let hz = picked.and_then(|s| {
                    let hz = s.maximumFramesPerSecond() as f64;
                    (hz > 0.0).then_some(hz)
                });
                let _ = tx.send(hz);
            });
            if dispatched.is_err() {
                return None;
            }
            rx.recv_timeout(Duration::from_secs(10)).ok().flatten()
        }
    }
}

#[cfg(target_os = "windows")]
mod platform {
    use super::{MonitorGeometry, SurfaceTarget};
    use std::num::NonZeroIsize;
    use std::sync::mpsc::{channel, Receiver, TryRecvError};
    use std::sync::Arc;
    use std::time::{Duration, Instant};
    use tauri::AppHandle;
    use truongpaper_platform::win_desktop::{self, DesktopLifecycleEvent};
    use windows::core::{w, PCWSTR};
    use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, RECT, WPARAM};
    use windows::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows::Win32::System::Threading::GetCurrentProcessId;
    use windows::Win32::UI::WindowsAndMessaging::*;

    /// How often the surface windows are checked against their display's rectangle.
    const POSITION_CHECK_EVERY: Duration = Duration::from_secs(1);

    /// A watcher thread alive at least this long counts as stable: only its
    /// death resets the respawn backoff (see `watcher_started_at`).
    const WATCHER_STABLE_RUN: Duration = Duration::from_secs(30);

    /// Whether `hwnd` is a live window owned by this process. `IsWindow` alone is not
    /// enough before destroying or reparenting a handle: a destroyed surface window's
    /// handle can be recycled by an unrelated window (another app's, or a later window
    /// of ours), and acting on the recycled handle would destroy/reparent a foreign
    /// window. The owning pid plus the surface class name (`GetClassNameW` must match
    /// the class surfaces are created with) separate our surfaces from recycled
    /// handles: a same-process foreign window (another window of ours reusing the
    /// handle) has a different class, and another process's window fails the pid.
    fn window_is_ours(hwnd: HWND) -> bool {
        if hwnd.0.is_null() {
            return false;
        }
        // SAFETY: read-only handle queries; any handle value is accepted.
        unsafe {
            let mut pid: u32 = 0;
            GetWindowThreadProcessId(hwnd, Some(&mut pid));
            if pid == 0 || pid != GetCurrentProcessId() {
                return false;
            }
            let mut class_buf = [0u16; 64];
            let len = GetClassNameW(hwnd, &mut class_buf);
            if len <= 0 {
                return false;
            }
            let len = (len as usize).min(class_buf.len());
            let expected: Vec<u16> = "TruongPaperWallpaperSurface".encode_utf16().collect();
            &class_buf[..len] == expected.as_slice()
        }
    }

    pub struct DesktopSurfaces {
        /// Monitor id, window, the display rectangle (virtual screen) it must cover, and
        /// whether it is intentionally hidden (the drift repair in `pump` re-attaches with
        /// `WS_VISIBLE`, so hidden windows must be re-hidden after a repair).
        hwnds: Vec<(String, HWND, RECT, bool)>,
        /// Lifecycle-event receiver; `None` while the watcher thread is dead (spawn
        /// failed or it exited) and a supervised respawn is pending (see
        /// `watcher_retry_at`).
        events: Option<Receiver<DesktopLifecycleEvent>>,
        /// Owner token for the running watcher: dropping it (with this struct)
        /// stops the watcher promptly even at a stable topology.
        watcher_owner: Option<win_desktop::DesktopLifecycleWatcher>,
        /// When the next watcher respawn is due; the backoff doubles up to 30 s.
        watcher_retry_at: Option<Instant>,
        watcher_backoff: Duration,
        /// When the currently running watcher was spawned: the backoff only
        /// resets after a watcher that stayed alive for
        /// [`WATCHER_STABLE_RUN`] dies — an early death keeps growing the
        /// backoff toward the 30 s cap instead of respawn-looping at 1 s.
        watcher_started_at: Option<Instant>,
        /// `TaskbarCreated` arrived: every window must be attached to the new desktop.
        explorer_restarted: bool,
        last_position_check: Instant,
        /// A surface window was found destroyed or detached by the periodic check: report a
        /// change so the render loop rebuilds (see [`Self::take_rebuild_required`]).
        lost_found: bool,
        /// Handles from the last successful `setup_desktop_layer`, for drift repair in `pump`
        /// (parent/layered/order checks need them; a fresh lookup costs a window message).
        desktop: Option<win_desktop::DesktopHandles>,
        /// When the cached handles were last refreshed after going stale (throttles the
        /// re-lookup `pump` does when a repair fails against dead handles).
        last_handle_refresh: Option<Instant>,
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
            // A failed spawn must not strand the (now sender-less) receiver: supervision
            // in `take_changed` respawns the watcher with backoff instead of leaving
            // Explorer/display-change detection dead for the whole session.
            let (events, watcher_owner, watcher_retry_at) =
                match win_desktop::spawn_desktop_lifecycle_watcher_owned(tx) {
                    Ok(owner) => (Some(rx), Some(owner), None),
                    Err(error) => {
                        tracing::warn!(
                            "desktop lifecycle watcher not started ({error}); will retry"
                        );
                        (None, None, Some(Instant::now() + Duration::from_secs(1)))
                    }
                };
            let watcher_started_at = watcher_owner.as_ref().map(|_| Instant::now());
            Self {
                hwnds: Vec::new(),
                events,
                watcher_owner,
                watcher_retry_at,
                watcher_backoff: Duration::from_secs(1),
                watcher_started_at,
                explorer_restarted: false,
                last_position_check: Instant::now(),
                lost_found: false,
                desktop: None,
                last_handle_refresh: None,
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
            self.hwnds.retain(|(id, hwnd, _, _)| {
                if keep.contains(id) {
                    return true;
                }
                // SAFETY: windows created by this thread in `create` — but a handle
                // whose window died behind our back may have been recycled by a
                // foreign window; only ever destroy handles still owned by this
                // process (the entry is dropped either way).
                if window_is_ours(*hwnd) {
                    unsafe {
                        let _ = DestroyWindow(*hwnd);
                    }
                }
                false
            });
            self.create_except(app, instance, geoms, keep)
        }

        /// `true` once after Explorer restarted or a surface window was destroyed behind our
        /// back (its desktop layer went away): every window must be created again.
        pub fn take_rebuild_required(&mut self) -> bool {
            let restarted = std::mem::take(&mut self.explorer_restarted);
            // The pid+class gate first: a recycled foreign HWND is still a live
            // window for raw `IsWindow`, so without the gate it would read as
            // present and only be reparented/destroyed by later repairs. A
            // foreign handle must force the full rebuild (whose recreation drops
            // the entry without touching the foreign window).
            let foreign = self
                .hwnds
                .iter()
                .any(|(_, hwnd, _, _)| !window_is_ours(*hwnd));
            if foreign {
                self.lost_found = true;
            }
            // SAFETY: read-only checks of window handles. A `GetParent`
            // Err (no parent / dead handle) is detached, i.e. lost — our
            // windows are always parented to the desktop layer, so
            // treating Err as fine left a detached window unrebuilt.
            let lost = self.hwnds.iter().any(|(_, hwnd, _, _)| unsafe {
                !IsWindow(Some(*hwnd)).as_bool()
                    || GetParent(*hwnd).map_or(true, |p| !IsWindow(Some(p)).as_bool())
            });
            let rebuild = restarted || lost || foreign;
            if rebuild {
                // Consumed: the caller recreates every window from this verdict, so
                // a sticky `lost_found` must not fire a second spurious rebuild on
                // the next pass. Losses found *during* that recreation (`create_except`
                // sets it again for kept windows it could not attach) still surface.
                self.lost_found = false;
            }
            rebuild
        }

        /// Whether the handles cached at creation no longer name live windows (Explorer
        /// recreated its desktop layer — on 24H2 a fresh `WorkerW` — under our windows).
        /// `IsWindow` alone is not enough: a destroyed desktop handle can be recycled
        /// by an unrelated window, which reads as live while naming the wrong window.
        /// Each non-null handle must still be a window of its expected class
        /// (`Progman` / `WorkerW` / `SHELLDLL_DefView`) owned by the same process as
        /// the others (Explorer's pid — the three desktop windows are siblings there,
        /// never ours), so a recycled foreign handle and a mixed-generation set both
        /// read as stale instead of verifying repairs against the wrong windows.
        fn desktop_handles_stale(&self) -> bool {
            let Some(d) = self.desktop.as_ref() else {
                return false;
            };
            // SAFETY: read-only handle queries; any handle value is accepted.
            unsafe {
                let handles: [(HWND, &str); 3] = [
                    (d.progman, "Progman"),
                    (d.worker_w, "WorkerW"),
                    (d.shell_dll_defview, "SHELLDLL_DefView"),
                ];
                let mut owner_pid: u32 = 0;
                for (hwnd, class) in handles {
                    if hwnd.0.is_null() {
                        continue;
                    }
                    if !IsWindow(Some(hwnd)).as_bool() {
                        return true;
                    }
                    let mut pid: u32 = 0;
                    GetWindowThreadProcessId(hwnd, Some(&mut pid));
                    if pid == 0 || (owner_pid != 0 && pid != owner_pid) {
                        return true;
                    }
                    owner_pid = pid;
                    let mut class_buf = [0u16; 64];
                    let len = GetClassNameW(hwnd, &mut class_buf);
                    if len <= 0 {
                        return true;
                    }
                    let len = (len as usize).min(class_buf.len());
                    let expected: Vec<u16> = class.encode_utf16().collect();
                    if &class_buf[..len] != expected.as_slice() {
                        return true;
                    }
                }
                false
            }
        }

        /// Re-looks-up Explorer's desktop handles (throttled): repairs in `pump` verify
        /// against the cached handles, so a recreated desktop layer must replace them or
        /// every later repair keeps failing against the dead set.
        fn refresh_desktop_handles(&mut self) {
            if self
                .last_handle_refresh
                .is_some_and(|t| t.elapsed() < Duration::from_secs(5))
            {
                return;
            }
            self.last_handle_refresh = Some(Instant::now());
            // SAFETY: plain Win32 window lookups on this (render) thread.
            if let Some(fresh) = unsafe { win_desktop::setup_desktop_layer() } {
                self.desktop = Some(fresh);
            }
        }

        fn create_except(
            &mut self,
            _app: &AppHandle,
            instance: &Arc<wgpu::Instance>,
            geoms: &[MonitorGeometry],
            keep: &[String],
        ) -> Vec<SurfaceTarget> {
            let mut out = Vec::new();
            // Whether every kept window re-attached and every new window
            // was created+attached in this call: only then are pre-existing
            // lost verdicts superseded (cleared at the end). Any failure
            // below clears this, so a real loss still surfaces.
            let mut reattach_clean = true;
            // SAFETY: Win32 window creation on this (render) thread, which also pumps its
            // messages in `pump`; handles are destroyed in `teardown`.
            unsafe {
                let Some(desktop) = win_desktop::setup_desktop_layer() else {
                    tracing::warn!("Progman/WorkerW not found; desktop renderer not attached");
                    return out;
                };
                self.desktop = Some(desktop);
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
                // Caller geoms are authoritative (ids + rects): enumerate
                // only to reconcile each caller display with its GDI
                // device (by stable id, else by physical rect — the
                // enumerated `monitor_id` is the GDI device name, which
                // renumbers on reconnect). Re-enumerating as the source
                // of truth created surfaces for displays the caller did
                // not ask for (and missed ones it did).
                let enumerated = win_desktop::enumerate_monitors_win32();
                for geom in geoms {
                    let r = RECT {
                        left: geom.physical.0,
                        top: geom.physical.1,
                        right: geom.physical.0 + geom.physical.2 as i32,
                        bottom: geom.physical.1 + geom.physical.3 as i32,
                    };
                    let Some(m) = enumerated.iter().find(|m| {
                        m.monitor_id == geom.id
                            || (m.monitor_rect.left == r.left
                                && m.monitor_rect.top == r.top
                                && m.monitor_rect.right == r.right
                                && m.monitor_rect.bottom == r.bottom)
                    }) else {
                        reattach_clean = false;
                        continue;
                    };
                    let m_id = &geom.id;
                    if keep.contains(m_id) {
                        // Still drawing: only follow the desktop layer if it moved.
                        if let Some(index) =
                            self.hwnds.iter().position(|(id, _, _, _)| *id == *m_id)
                        {
                            let hwnd = self.hwnds[index].1;
                            let hidden = self.hwnds[index].3;
                            // Pid+class (`window_is_ours`) cannot tell a kept
                            // window from a just-created surface window of this
                            // same loop reusing its handle value: a kept HWND
                            // colliding with another monitor's live surface
                            // entry is not this monitor's window to reparent.
                            let collides_with_surface = self
                                .hwnds
                                .iter()
                                .any(|(id, h, _, _)| id != m_id && h.0 == hwnd.0);
                            if !window_is_ours(hwnd) || collides_with_surface {
                                // Dead (or recycled/colliding) handle: never reparent
                                // it. Force a full rebuild, whose recreation drops
                                // the entry without touching the foreign window.
                                self.lost_found = true;
                                self.explorer_restarted = true;
                                reattach_clean = false;
                                continue;
                            }
                            if win_desktop::attach_hwnd_to_desktop(hwnd, &desktop, r) {
                                // Only a verified attach may record the new rect / re-hide:
                                // recording a failed one left the window elsewhere while the
                                // drift repair believed it in place.
                                self.hwnds[index].2 = r;
                                // Attach forces WS_VISIBLE: re-hide windows that are hidden on
                                // purpose (macOS's own wallpaper showing through).
                                if hidden {
                                    let _ = ShowWindow(hwnd, SW_HIDE);
                                }
                            } else {
                                tracing::warn!(
                                    "keeping window of {} failed to attach to the desktop",
                                    m.monitor_id
                                );
                                // Surface the failure so the render loop rebuilds instead of
                                // trusting this window again (`lost_found` wakes it,
                                // `explorer_restarted` makes the rebuild a full one).
                                self.lost_found = true;
                                self.explorer_restarted = true;
                                reattach_clean = false;
                            }
                        } else {
                            // A kept display with no retained window was not
                            // re-attached by this recreation. Like the other
                            // kept-window failures above, surface it as a lost
                            // surface (full rebuild) instead of trusting the
                            // missing window again next pass.
                            self.lost_found = true;
                            self.explorer_restarted = true;
                            reattach_clean = false;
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
                        reattach_clean = false;
                        continue;
                    };
                    if !win_desktop::attach_hwnd_to_desktop(hwnd, &desktop, r) {
                        let _ = DestroyWindow(hwnd);
                        reattach_clean = false;
                        continue;
                    }
                    let Some(raw) = NonZeroIsize::new(hwnd.0 as isize) else {
                        let _ = DestroyWindow(hwnd);
                        reattach_clean = false;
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
                        Ok(surface) => {
                            // Duplicate-HWND guard for newly created surfaces
                            // too (the kept path checks its retained handle
                            // against the surfaces; this side was unchecked):
                            // a recycled handle value equal to a retained
                            // entry's would leave two entries owning one HWND.
                            // Drop this surface/window and force a rebuild,
                            // whose recreation drops the stale entry without
                            // touching this window again.
                            if self.hwnds.iter().any(|(_, h, _, _)| h.0 == hwnd.0) {
                                drop(surface);
                                let _ = DestroyWindow(hwnd);
                                self.lost_found = true;
                                self.explorer_restarted = true;
                                reattach_clean = false;
                                continue;
                            }
                            // Only windows with a live surface are retained: an orphaned
                            // visible desktop window with no owner must never survive.
                            self.hwnds.push((m_id.clone(), hwnd, r, false));
                            out.push(SurfaceTarget {
                                monitor_id: m_id.clone(),
                                surface,
                                width: width as u32,
                                height: height as u32,
                                scale_factor,
                            });
                        }
                        Err(err) => {
                            tracing::warn!("desktop surface for {}: {err}", m.device_name);
                            let _ = DestroyWindow(hwnd);
                            reattach_clean = false;
                        }
                    }
                }
            }
            // A fully clean recreation (every kept window re-attached, every
            // new window created and attached) supersedes lost verdicts
            // recorded before it: clear them so the next pass does not
            // rebuild pointlessly. Failures above set the flags and clear
            // `reattach_clean`, so they still surface.
            if reattach_clean {
                self.lost_found = false;
                self.explorer_restarted = false;
            }
            out
        }

        /// `true` after explorer.exe restarted (TaskbarCreated) or the display topology changed.
        ///
        /// Also supervises the lifecycle watcher thread: if it exited (or its spawn
        /// failed in `new`), the disconnected receiver is dropped here and a respawn
        /// is attempted with exponential backoff (1 s doubling to 30 s), so a watcher
        /// death at login does not disable display/Explorer detection for the session.
        /// `run_renderer` calls this every loop iteration, which is the supervision
        /// cadence.
        pub fn take_changed(&mut self) -> bool {
            let mut changed = std::mem::take(&mut self.lost_found);
            let mut watcher_dead = false;
            loop {
                let received = match self.events.as_ref() {
                    Some(rx) => rx.try_recv(),
                    None => break,
                };
                match received {
                    Ok(event) => {
                        changed = true;
                        if matches!(event, DesktopLifecycleEvent::ExplorerRestarted) {
                            self.explorer_restarted = true;
                        }
                    }
                    Err(TryRecvError::Empty) => break,
                    Err(TryRecvError::Disconnected) => {
                        // Watcher thread gone (its sender was dropped with it).
                        watcher_dead = true;
                        break;
                    }
                }
            }
            if watcher_dead {
                self.events = None;
                self.watcher_owner = None;
                // Reset the backoff only after a stable run: a watcher that
                // died young keeps growing it (to the 30 s cap), so a
                // crash-looping watcher respawns ever more slowly instead
                // of spinning at the 1 s floor.
                let stable_run = self
                    .watcher_started_at
                    .is_some_and(|at| at.elapsed() >= WATCHER_STABLE_RUN);
                self.watcher_started_at = None;
                if stable_run {
                    self.watcher_backoff = Duration::from_secs(1);
                } else {
                    self.watcher_backoff = (self.watcher_backoff * 2).min(Duration::from_secs(30));
                }
                self.watcher_retry_at = Some(Instant::now() + self.watcher_backoff);
            }
            if self.events.is_none() && self.watcher_retry_at.is_some_and(|at| Instant::now() >= at)
            {
                let (tx, rx) = channel();
                match win_desktop::spawn_desktop_lifecycle_watcher_owned(tx) {
                    Ok(owner) => {
                        tracing::info!("desktop lifecycle watcher respawned");
                        self.watcher_owner = Some(owner);
                        self.events = Some(rx);
                        self.watcher_retry_at = None;
                        self.watcher_started_at = Some(Instant::now());
                        // No backoff reset here: it resets only once this
                        // incarnation proves stable (see `watcher_dead`).
                    }
                    Err(error) => {
                        self.watcher_backoff =
                            (self.watcher_backoff * 2).min(Duration::from_secs(30));
                        self.watcher_retry_at = Some(Instant::now() + self.watcher_backoff);
                        tracing::warn!(
                            "desktop lifecycle watcher respawn failed ({error}); \
                             retrying in {:?}",
                            self.watcher_backoff
                        );
                    }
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
            // SAFETY: read-only checks of window handles. Ownership by this process is
            // part of "lost": a recycled handle passes `IsWindow` but is foreign now.
            let lost = self.hwnds.iter().any(|(_, hwnd, _, _)| {
                !window_is_ours(*hwnd)
                    || unsafe {
                        !IsWindow(Some(*hwnd)).as_bool()
                            // GetParent Err (detached / dead handle) is lost
                            // too — see `take_rebuild_required`.
                            || GetParent(*hwnd).map_or(true, |p| !IsWindow(Some(p)).as_bool())
                    }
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
            // Explorer may have recreated its desktop layer (a new `WorkerW` on 24H2) since
            // creation: the handles cached then are dead, and every repair below would
            // verify (and fail) against them forever. Refresh them when stale.
            if self.desktop_handles_stale() {
                self.refresh_desktop_handles();
            }
            // Raised-layer (24H2) sibling order under Progman must be
            // DefView -> ... -> hwnd -> ... -> WorkerW (mirrors the platform
            // crate's verify in `attach_hwnd_to_desktop`, which is crate-private).
            unsafe fn raised_order_ok(defview: HWND, hwnd: HWND, worker_w: HWND) -> bool {
                let mut seen_self = false;
                let mut cur = GetWindow(defview, GW_HWNDNEXT).ok();
                let mut hops = 0;
                while let Some(h) = cur {
                    if h.0.is_null() || hops > 64 {
                        return false;
                    }
                    if h == hwnd {
                        seen_self = true;
                    } else if h == worker_w {
                        return seen_self;
                    }
                    hops += 1;
                    cur = GetWindow(h, GW_HWNDNEXT).ok();
                }
                false
            }
            let mut repair_failed = false;
            for (id, hwnd, rect, hidden) in &self.hwnds {
                // Never reparent/move a handle that is no longer ours (dead, or
                // recycled by a foreign window): the lost check above rebuilds.
                if !window_is_ours(*hwnd) {
                    continue;
                }
                // SAFETY: windows created by this thread in `create`.
                let moved =
                    unsafe { win_desktop::keep_over_monitor(*hwnd, self.desktop.as_ref(), *rect) };
                if moved {
                    tracing::info!(
                        "wallpaper window of {id} had moved off its display; moved back"
                    );
                    // The repair re-attaches with WS_VISIBLE: a window hidden on purpose
                    // (system wallpaper showing through) must stay hidden, or it would
                    // repaint its stale surface over Explorer's desktop until the loop's
                    // next visibility pass. A re-hide that does not take (the window is
                    // still visible afterwards) is a repair failure, not a success to
                    // trust: flag it so the loop rebuilds instead.
                    if *hidden {
                        let _ = ShowWindow(*hwnd, SW_HIDE);
                        // SAFETY: read-only query of our own window.
                        let still_visible = unsafe { IsWindowVisible(*hwnd).as_bool() };
                        if still_visible {
                            repair_failed = true;
                        }
                    }
                }
                // Verify the final state against the expected rect/parent/
                // order, whichever way the repair returned: a rollback that
                // restored the parent but left the wrong rect (or wrong
                // sibling order on the raised layer) previously read as
                // "already in place" and drifted forever with no rebuild.
                // SAFETY: read-only queries of our own window.
                let mismatch = unsafe {
                    use windows::Win32::Graphics::Gdi::GetWindowRect;
                    let mut now = RECT::default();
                    let rect_bad = GetWindowRect(*hwnd, &mut now).is_err() || now != *rect;
                    let parent_bad = self.desktop.as_ref().is_some_and(|d| {
                        let target = if d.is_raised_layered_desktop {
                            d.progman
                        } else {
                            d.worker_w
                        };
                        // An Err (no parent / dead handle) is a mismatch too:
                        // treating it as fine left the window unparented forever.
                        GetParent(*hwnd).map_or(true, |p| p != target)
                    });
                    let order_bad = self.desktop.as_ref().is_some_and(|d| {
                        d.is_raised_layered_desktop
                            && !raised_order_ok(d.shell_dll_defview, *hwnd, d.worker_w)
                    });
                    // Raised-layered (24H2) windows must also still carry
                    // WS_EX_LAYERED with alpha 255 (set by the attach before
                    // parenting): parent/order/rect alone accepted a window
                    // whose layered style was stripped — or whose alpha was
                    // lowered — leaving it drawn wrong-or-not-at-all with no
                    // rebuild ever firing.
                    let layered_bad = self.desktop.as_ref().is_some_and(|d| {
                        if !d.is_raised_layered_desktop {
                            return false;
                        }
                        if GetWindowLongPtrW(*hwnd, GWL_EXSTYLE) as u32 & WS_EX_LAYERED.0 == 0 {
                            return true;
                        }
                        let mut alpha: u8 = 0;
                        GetLayeredWindowAttributes(*hwnd, None, Some(&mut alpha), None).is_err()
                            || alpha != 255
                    });
                    // Visibility must match the recorded hidden state: a
                    // window shown although it should stay hidden (or hidden
                    // although it should show) drifted from the render loop's
                    // last visibility decision — a mismatch like any other.
                    let visible_bad = {
                        let vis = GetWindowLongPtrW(*hwnd, GWL_STYLE) as u32 & WS_VISIBLE.0 != 0;
                        vis == *hidden
                    };
                    rect_bad || parent_bad || order_bad || layered_bad || visible_bad
                };
                if mismatch {
                    repair_failed = true;
                }
            }
            if repair_failed {
                // Failed repair against (possibly) stale handles: re-look them up so the
                // next check repairs against the live desktop layer. The
                // mismatch is also a loss: flag it so the render loop's
                // rebuild verdict fires (lost_found wakes the loop,
                // explorer_restarted makes the rebuild a full one) instead
                // of re-verifying the same drift every pump forever.
                self.lost_found = true;
                self.explorer_restarted = true;
                self.refresh_desktop_handles();
            }
        }

        /// Shows or hides the surface window of one display. Hidden, Explorer's desktop
        /// window behind it paints the Windows wallpaper.
        pub fn set_visible(&mut self, _app: &AppHandle, monitor_id: &str, visible: bool) {
            for (id, hwnd, _, hidden) in &mut self.hwnds {
                if id != monitor_id {
                    continue;
                }
                *hidden = !visible;
                if !window_is_ours(*hwnd) {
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
            for (_, hwnd, _, _) in self.hwnds.drain(..) {
                // SAFETY: windows created by this thread in `create` — unless the
                // handle died and was recycled by a foreign window, which must never
                // be destroyed (the entry is dropped either way).
                if window_is_ours(hwnd) {
                    unsafe {
                        let _ = DestroyWindow(hwnd);
                    }
                }
            }
        }

        /// Destroys the surface window of one display (call after dropping its surface, e.g.
        /// when its renderer setup failed: no orphan blank window may survive).
        pub fn teardown_monitor(&mut self, _app: &AppHandle, monitor_id: &str) {
            self.hwnds.retain(|(id, hwnd, _, _)| {
                if id != monitor_id {
                    return true;
                }
                // SAFETY: windows created by this thread in `create`, still ours.
                if window_is_ours(*hwnd) {
                    unsafe {
                        let _ = DestroyWindow(*hwnd);
                    }
                }
                false
            });
        }

        /// The primary display's current refresh rate (`EnumDisplaySettingsW`).
        pub fn primary_refresh_hz(_app: &AppHandle, _geoms: &[MonitorGeometry]) -> Option<f64> {
            use windows::Win32::Graphics::Gdi::{
                EnumDisplaySettingsW, DEVMODEW, ENUM_CURRENT_SETTINGS,
            };
            let monitors = win_desktop::enumerate_monitors_win32();
            let monitor = monitors
                .iter()
                .find(|m| m.is_primary)
                .or_else(|| monitors.first())?;
            let wide: Vec<u16> = monitor
                .device_name
                .encode_utf16()
                .chain(std::iter::once(0))
                .collect();
            let mut devmode = DEVMODEW::default();
            // `EnumDisplaySettingsW` requires `dmSize` set to the struct size
            // before the call; a zeroed `dmSize` can fail the query outright.
            devmode.dmSize = std::mem::size_of::<DEVMODEW>() as u16;
            // SAFETY: `wide` is a NUL-terminated GDI device name from `enumerate_monitors_win32`
            // and `devmode` is a valid output struct.
            let ok = unsafe {
                EnumDisplaySettingsW(
                    windows::core::PCWSTR::from_raw(wide.as_ptr()),
                    ENUM_CURRENT_SETTINGS,
                    &mut devmode,
                )
            }
            .as_bool();
            // A zero frequency is "unknown", never a real rate: fall back to
            // `None` (the caller's default frame interval) instead of
            // reporting an absurd 0 Hz.
            (ok && devmode.dmDisplayFrequency > 0).then_some(f64::from(devmode.dmDisplayFrequency))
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

        pub fn teardown_monitor(&mut self, _app: &AppHandle, _monitor_id: &str) {}

        pub fn primary_refresh_hz(_app: &AppHandle, _geoms: &[MonitorGeometry]) -> Option<f64> {
            None
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Embedded `.tex` MP4 decoders
// ---------------------------------------------------------------------------------------------

/// An embedded-video source whose settings/pause dispatch can fail without
/// taking effect. [`VideoFrameSource::apply_settings`] / `set_paused` return
/// `()`, so a timed-out dispatch would be indistinguishable from an applied
/// one and the caller's cache (`SceneState::video_settings` / its paused
/// state) would never retry it. These tracked variants report whether the
/// dispatch actually ran; the caller caches only on `true` and retries on
/// the next sync. (The Windows decoder's calls cannot fail this way and
/// always report `true`.)
trait TrackedVideoSource {
    fn latest_frame(&mut self) -> Option<truongpaper_renderer::VideoFrame>;
    fn apply_settings_tracked(&mut self, settings: VideoPlaybackSettings) -> bool;
    fn set_paused_tracked(&mut self, paused: bool) -> bool;
    fn recycle_frame(&mut self, frame: truongpaper_renderer::VideoFrame);
}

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
        let _ = self.apply_settings_tracked(settings);
    }

    fn set_paused(&mut self, paused: bool) {
        let _ = self.set_paused_tracked(paused);
    }

    fn recycle_frame(&mut self, frame: truongpaper_renderer::VideoFrame) {
        self.pool = frame.data;
    }
}

#[cfg(target_os = "macos")]
impl TrackedVideoSource for MacVideoSource {
    fn latest_frame(&mut self) -> Option<truongpaper_renderer::VideoFrame> {
        <Self as VideoFrameSource>::latest_frame(self)
    }

    fn apply_settings_tracked(&mut self, settings: VideoPlaybackSettings) -> bool {
        let s = settings.clamped();
        // Every call is attempted (a timeout restores the decoder's previous
        // value for that one, so a retry re-asserts all three); applied only
        // when all three main-queue dispatches actually ran.
        let rate = self.decoder.set_rate(s.speed);
        let volume = self.decoder.set_volume(s.effective_volume());
        let muted = self.decoder.set_muted(s.is_effectively_muted());
        rate & volume & muted
    }

    fn set_paused_tracked(&mut self, paused: bool) -> bool {
        if paused {
            self.decoder.pause()
        } else {
            self.decoder.play()
        }
    }

    fn recycle_frame(&mut self, frame: truongpaper_renderer::VideoFrame) {
        <Self as VideoFrameSource>::recycle_frame(self, frame)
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

#[cfg(target_os = "windows")]
impl TrackedVideoSource for WinVideoSource {
    fn latest_frame(&mut self) -> Option<truongpaper_renderer::VideoFrame> {
        <Self as VideoFrameSource>::latest_frame(self)
    }

    fn apply_settings_tracked(&mut self, settings: VideoPlaybackSettings) -> bool {
        <Self as VideoFrameSource>::apply_settings(self, settings);
        true
    }

    fn set_paused_tracked(&mut self, paused: bool) -> bool {
        <Self as VideoFrameSource>::set_paused(self, paused);
        true
    }

    fn recycle_frame(&mut self, frame: truongpaper_renderer::VideoFrame) {
        <Self as VideoFrameSource>::recycle_frame(self, frame)
    }
}

struct EmbeddedVideo {
    path: String,
    source: Box<dyn TrackedVideoSource>,
}

/// Opens a platform decoder for every embedded MP4 `.tex` of the loaded scene.
fn open_embedded_videos(
    renderer: &SceneRenderer,
    vfs: &WeVirtualFileSystem,
    desc: &SceneDescriptor,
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
        let extracted = vfs
            .read_bytes(&path)
            .map_err(|e| e.to_string())
            .and_then(|b| truongpaper_we_formats::parse_tex(&b).map_err(|e| e.to_string()))
            .and_then(|tex| {
                truongpaper_renderer::extract_embedded_tex_mp4(&tex, &desc.install_dir, &path)
                    .map_err(|e| e.to_string())
            });
        let mp4 = match extracted {
            Ok(Some(p)) => p,
            Ok(None) => continue,
            Err(err) => {
                tracing::warn!("embedded video {path}: {err}");
                continue;
            }
        };
        #[cfg(target_os = "macos")]
        match truongpaper_platform::mac_video::MacVideoDecoder::open(&mp4) {
            Ok(decoder) => {
                let mut source = MacVideoSource {
                    decoder,
                    pool: Vec::new(),
                };
                // Muted until the render loop makes this monitor the scene's sound owner.
                source.apply_settings_tracked(VideoPlaybackSettings {
                    muted: true,
                    ..video_settings(adj)
                });
                source.set_paused_tracked(false);
                out.push(EmbeddedVideo {
                    path,
                    source: Box::new(source),
                });
            }
            Err(err) => tracing::warn!("embedded video {}: {err}", mp4.display()),
        }
        // A file the installed codecs cannot decode (e.g. HEVC without the Store extension) is
        // reported and logged by the decoder thread; the texture keeps its placeholder.
        #[cfg(target_os = "windows")]
        match truongpaper_platform::win_video::WinVideoDecoder::open(&mp4) {
            Ok(decoder) => {
                let mut source = WinVideoSource {
                    decoder,
                    pool: Vec::new(),
                };
                // Muted until the render loop makes this monitor the scene's sound owner.
                source.apply_settings_tracked(VideoPlaybackSettings {
                    muted: true,
                    ..video_settings(adj)
                });
                source.set_paused_tracked(false);
                out.push(EmbeddedVideo {
                    path,
                    source: Box::new(source),
                });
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
    /// The wallpaper this decode belongs to, captured at submit: a failed
    /// decode's `pending_error` payload names it on the done result (see
    /// `finish_photo`), the same way a scene failure names its runtime's
    /// wallpaper.
    wallpaper_id: Option<String>,
    input: PhotoInput,
    max_display: (u32, u32),
    /// Webview preview still instead of a regular photo.
    preview: bool,
}

struct PhotoDone {
    monitor_id: String,
    generation: u64,
    /// Carried from the job (see `PhotoJob::wallpaper_id`): the wallpaper a
    /// failed decode's error payload names.
    wallpaper_id: Option<String>,
    preview: bool,
    /// The display cap this decode ran against, captured at submit: a decode
    /// still in flight across a resize rebuild must not install at the
    /// pre-resize cap (see `MonitorRenderer::finish_photo`).
    max_display: (u32, u32),
    result: Result<Arc<RgbaImageData>, String>,
}

fn run_photo_job(job: PhotoJob) -> PhotoDone {
    let PhotoJob {
        monitor_id,
        generation,
        wallpaper_id,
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
        wallpaper_id,
        preview,
        max_display,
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
                        // Mirror the scene load worker: a panicking decode (a corrupt image
                        // reaching a decoder edge) must neither kill this thread for good
                        // nor strand the monitor's `awaiting_photo` — deliver an error done
                        // for the job so the render thread clears its load-pending marker.
                        let (monitor_id, generation, wallpaper_id, preview, max_display) = (
                            job.monitor_id.clone(),
                            job.generation,
                            job.wallpaper_id.clone(),
                            job.preview,
                            job.max_display,
                        );
                        let done = catch_unwind(AssertUnwindSafe(|| run_photo_job(job)))
                            .unwrap_or_else(|_| PhotoDone {
                                monitor_id: monitor_id.clone(),
                                generation,
                                wallpaper_id,
                                preview,
                                max_display,
                                result: Err("photo decode panicked".into()),
                            });
                        if done_tx.send(done).is_err() {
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
}

/// CPU half of a scene: the mounted VFS and the runtime (graph + script context). The GPU half
/// is built from it on the render thread by [`finish_scene_gpu`].
struct SceneCpu {
    vfs: WeVirtualFileSystem,
    runtime: SceneRuntime,
    /// Textures decoded on the worker; the render thread only uploads them.
    textures: truongpaper_renderer::PredecodedTextures,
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
                    // The freed pages are only back with the allocator
                    // once the drop above actually ran (here, not at the
                    // caller's enqueue): trim on this thread so the heap
                    // relief lands after the discard instead of racing it.
                    // Discards with a previous scene still installed rely
                    // on this too — that scene's own later drop trims
                    // again, but nothing else would trim for a discard
                    // observed while no previous scene was installed.
                    release_free_memory();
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
    /// The monitor size this load ran against, captured at submit: a load
    /// still in flight across a resize rebuild must not install its
    /// pre-resize graph (see `MonitorRenderer::finish_scene`).
    monitor_size: [f32; 2],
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
    } = job;
    let started = std::time::Instant::now();
    if !is_current() {
        return None;
    }
    let vfs = WeVirtualFileSystem::mount(desc.install_dir.clone(), desc.core_assets_dir.clone());
    if !is_current() {
        return None;
    }
    let runtime = SceneRuntime::load(
        &vfs,
        &desc.scene_file,
        Some(&desc.user_properties_json),
        monitor_size,
    );
    let result = match runtime {
        Ok(runtime) => {
            if !is_current() {
                discard(runtime);
                return None;
            }
            let decode_started = std::time::Instant::now();
            let textures =
                truongpaper_renderer::predecode_textures(&vfs, runtime.graph(), is_current);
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
            })
        }
        Err(err) => Err(err.to_string()),
    };
    Some(SceneDone {
        monitor_id,
        generation,
        desc,
        monitor_size,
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
            .stack_size(SCRIPT_STACK_SIZE)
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
                    let (monitor_id, generation, desc, monitor_size) = (
                        job.monitor_id.clone(),
                        job.generation,
                        job.desc.clone(),
                        job.monitor_size,
                    );
                    let is_current = || worker_latest.is_current(&monitor_id, generation);
                    let done = catch_unwind(AssertUnwindSafe(|| run_scene_job(job, &is_current)))
                        .unwrap_or_else(|_| {
                            Some(SceneDone {
                                monitor_id: monitor_id.clone(),
                                generation,
                                desc,
                                monitor_size,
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
    sample_view: wgpu::TextureView,
    /// Cache id of `sample_view` (compositor bind group).
    view_id: u64,
    /// Changes whenever the scene texture got new pixels (fit-blur is recomputed only then).
    content_serial: u64,
    aspect: f32,
    /// Only the sound owner (see [`sound_owners`]) opens an audio output and plays the scene's
    /// sound layers / embedded-video audio, so a scene on several monitors is heard once.
    sounds: Option<truongpaper_audio::SceneSoundPlayer>,
    sound_owner: bool,
    sound_unavailable: bool,
    /// When the audio-output construction last failed (the retry clock for a
    /// permanent owner, whose ownership never lapses to clear the latch).
    sound_unavailable_at: Option<Instant>,
    sound_volume: Option<f32>,
    /// Plans the player is currently playing (last `play_plans` argument), so a
    /// reload replays only when the new plans actually differ instead of
    /// restarting every layer from its first sample on every GPU reload.
    sound_plans: Vec<truongpaper_audio::SoundLayerPlan>,
    /// A property change may have altered sound-layer visibility/volume since
    /// the last plan check. Such changes bump neither GPU epoch, so the flush
    /// below cannot key off the epochs alone.
    sound_dirty: bool,
    /// Sound-layer visibility/volume signature at the last plan build
    /// (`SceneRuntime::sound_layer_signature`): script visibility writes
    /// during `render_scene`'s step move it without any epoch or
    /// property event, so the flush gate compares it directly.
    sound_vis_snapshot: Vec<(usize, bool, u32)>,
    videos: Vec<EmbeddedVideo>,
    /// Settings the embedded videos are known to have applied: recorded only
    /// when every source's tracked dispatch ran (see
    /// [`TrackedVideoSource`]), so a timed-out dispatch is retried on the
    /// next `apply_adjustments` instead of being cached as applied.
    video_settings: Option<VideoPlaybackSettings>,
    /// The latest desired settings whose tracked dispatch failed (see
    /// [`TrackedVideoSource`]): `video_settings` alone cannot express this
    /// (it still holds the previously confirmed settings), so the render
    /// loop's idle gate keys off this flag as well — a timed-out settings
    /// dispatch on an otherwise idle/paused scene must retry next pass
    /// instead of stranding the decoder at the old volume/mute/speed.
    video_settings_unapplied: bool,
    /// Paused state the embedded videos are known to have applied (`None` =
    /// not yet confirmed): like `video_settings`, recorded only on a
    /// successful tracked dispatch, and `set_paused` retries the videos
    /// (only) while it disagrees with `paused`.
    video_paused: Option<bool>,
    /// A tracked video dispatch already timed out this render pass (see
    /// [`TrackedVideoSource`]): later same-pass syncs (the post-flush and
    /// frame passes) must not immediately re-dispatch it — each macOS
    /// dispatch can block its caller for seconds, and the retries would
    /// stack in one pass before any frame presents. Cleared at the start
    /// of the next pass, whose sync retries the dispatch.
    video_dispatch_deferred: bool,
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
    /// `SceneRuntime::effect_render_epoch` at the last `SceneRenderer::load` (script-driven
    /// `effectvisible.*` changes ride the same debounced reload).
    loaded_effect_epoch: u64,
    /// When the last property-triggered reload ran (for the debounce).
    last_reload: Option<Instant>,
    /// An epoch change is waiting for the debounce to elapse.
    reload_pending: bool,
}

/// Minimum gap between property-triggered scene reloads.
const PROPERTY_RELOAD_DEBOUNCE: Duration = Duration::from_millis(150);

/// How long a failed audio-output construction stays latched for a scene that
/// keeps ownership: a permanent owner (sole display, always the owner) never
/// lapses ownership to clear the latch, so without a timed retry a transient
/// failure (output unplugged at scene load, device busy) silenced the scene
/// for its whole life.
const SOUND_UNAVAILABLE_RETRY: Duration = Duration::from_secs(30);

/// Whether two sound-plan sets would play identically: same layers in order,
/// same files, modes, volumes and delays. Candidate bytes compare by content
/// (a replan re-reads the VFS, so the `Arc`s are fresh even when unchanged).
/// Random-mode layers shuffle their candidate play order (and with it the
/// initially selected file) on every replan: that shuffle is inaudible, so
/// for `Random` the candidate *sets* compare sorted (plus the audible
/// volumes/delays above) and the initial pick is ignored — otherwise every
/// property reload restarted random layers from a fresh first sample.
fn sound_plans_equal(
    a: &[truongpaper_audio::SoundLayerPlan],
    b: &[truongpaper_audio::SoundLayerPlan],
) -> bool {
    a.len() == b.len()
        && a.iter().zip(b).all(|(x, y)| {
            let random = x.mode == truongpaper_audio::SoundPlaybackMode::Random;
            x.object_name == y.object_name
                && (random || (x.path == y.path && x.bytes == y.bytes))
                && x.mode == y.mode
                && x.volume.to_bits() == y.volume.to_bits()
                && x.layer_volume.to_bits() == y.layer_volume.to_bits()
                && x.master_volume.to_bits() == y.master_volume.to_bits()
                && x.min_delay_s.to_bits() == y.min_delay_s.to_bits()
                && x.max_delay_s.to_bits() == y.max_delay_s.to_bits()
                && candidates_equal(x, y, random)
        })
}

/// Candidate comparison for [`sound_plans_equal`]: ordered for ordered modes,
/// as a sorted multiset (path, then bytes) for `Random` shuffles.
fn candidates_equal(
    x: &truongpaper_audio::SoundLayerPlan,
    y: &truongpaper_audio::SoundLayerPlan,
    unordered: bool,
) -> bool {
    if x.candidates.len() != y.candidates.len() {
        return false;
    }
    if !unordered {
        return x
            .candidates
            .iter()
            .zip(&y.candidates)
            .all(|((px, bx), (py, by))| px == py && bx == by);
    }
    let mut left: Vec<&(String, std::sync::Arc<[u8]>)> = x.candidates.iter().collect();
    let mut right: Vec<&(String, std::sync::Arc<[u8]>)> = y.candidates.iter().collect();
    let by_path_then_bytes = |a: &&(String, std::sync::Arc<[u8]>),
                              b: &&(String, std::sync::Arc<[u8]>)| {
        a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1))
    };
    left.sort_by(by_path_then_bytes);
    right.sort_by(by_path_then_bytes);
    left.iter()
        .zip(&right)
        .all(|((px, bx), (py, by))| px == py && bx == by)
}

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
    /// Wall-clock moment stage 1 began: the settle gate also accepts
    /// wall-clock elapsed, because the engine elapsed behind
    /// `runtime.elapsed()` freezes while the scene is paused (a paused
    /// scene's settle — and the idle-skip release that keys off the stage
    /// — would otherwise never happen).
    stage_started: Option<Instant>,
}

impl SceneState {
    /// Applies changed user properties: bound values and scripts update live; when a changed
    /// property feeds an effect / bloom binding (baked into GPU plans) the renderer reloads in
    /// place. Decoded textures stay on the GPU ([`SceneRenderer::reload`]) and reloads are
    /// debounced, so dragging a slider does not rebuild the scene on every event.
    fn apply_properties(&mut self, device: &wgpu::Device, queue: &wgpu::Queue, json: &str) {
        if let Err(err) = self.runtime.apply_user_properties(json) {
            tracing::warn!("scene {}: property update: {err}", self.desc.scene_file);
            // A failed apply may still have partially landed sound-bound
            // state before the trap (graph re-resolution and handler
            // writes precede the surfacing error): flag + flush so the
            // plans replan from whatever state actually landed instead
            // of leaving the pre-apply plans playing.
            self.sound_dirty = true;
            self.flush_pending_reload(device, queue);
            return;
        }
        // Only sound-bound keys (a sound layer's visibility/volume binding)
        // dirty the sound flush: other property changes cannot move the
        // plans (script writes the apply pulled are caught by the flush
        // gate's visibility-signature comparison instead). OR, never
        // assign: a still-pending replan (`sound_dirty` left set by the
        // debounce gate or by a non-owner flush, which consume nothing —
        // only a replan that actually ran clears it in
        // `flush_pending_reload`) must survive a later non-sound apply
        // instead of being overwritten back to false.
        self.sound_dirty |=
            match serde_json::from_str::<serde_json::Map<String, serde_json::Value>>(json) {
                Ok(changed) => {
                    let bound = self.runtime.sound_bound_property_keys();
                    changed.keys().any(|key| bound.contains(key))
                }
                // Unparseable here (the runtime already accepted it): stay
                // conservative and replan.
                Err(_) => true,
            };
        self.flush_pending_reload(device, queue);
    }

    /// Runs the property reload when the graph changed and the debounce has elapsed. Returns
    /// `true` while a reload is still waiting (the host keeps ticking until it ran).
    fn flush_pending_reload(&mut self, device: &wgpu::Device, queue: &wgpu::Queue) -> bool {
        let epoch = self.runtime.graph().render_epoch();
        let effect_epoch = self.runtime.effect_render_epoch();
        let gpu_changed = epoch != self.loaded_epoch || effect_epoch != self.loaded_effect_epoch;
        // Script visibility writes during `render_scene`'s step bump no
        // epoch and set no flag: compare the sound-layer visibility
        // signature against the last plan build so they replan too.
        let vis_changed = self.runtime.sound_layer_signature() != self.sound_vis_snapshot;
        if !gpu_changed && !self.sound_dirty && !vis_changed {
            self.reload_pending = false;
            return false;
        }
        let now = Instant::now();
        if !reload_due(self.last_reload, now) {
            self.reload_pending = true;
            return true;
        }
        self.reload_pending = false;
        if gpu_changed {
            self.loaded_epoch = epoch;
            self.loaded_effect_epoch = effect_epoch;
            self.last_reload = Some(now);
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
            // Replace (not append) the renderer's load-time notes: the reload
            // supersedes the previous load's set, and appending left stale
            // notes from earlier loads in the report forever.
            self.runtime
                .replace_diagnostics(self.renderer.diagnostics());
            self.diag.load_warnings = warnings;
        } else {
            // Sound-only flush: stamp the debounce clock too, so rapid
            // property changes cannot replan sounds on every pass.
            self.last_reload = Some(now);
        }
        // Sound layers may have changed even when the GPU epochs did not
        // (visibility/volume bound to the changed properties), and a GPU reload
        // may have changed them too: rebuild the plans on the same path as the
        // first-volume build instead of leaving the old plans playing — but
        // replay only when they actually differ, or every property reload
        // restarted every layer from its first sample. The caller syncs
        // paused/owner/volume into this state *before* the flush (render loop
        // does so ahead of the property events), so the plans are computed and
        // started with fresh state, paused first.
        let mut replanned = false;
        if self.sound_owner {
            if let (Some(sounds), Some(volume)) = (&mut self.sounds, self.sound_volume) {
                sounds.set_paused(self.paused);
                let plans = self.runtime.sound_plans(&self.vfs, volume, &mut self.rng);
                if !sound_plans_equal(&plans, &self.sound_plans) {
                    self.sound_plans = plans.clone();
                    sounds.play_plans(plans);
                }
                replanned = true;
            }
        }
        // The signature the plans (or the next owner gain's first build)
        // now reflect: record it so the gate above stays quiet until a
        // script write moves visibility/volume again. Recorded ONLY when
        // the replan actually ran: a non-owner flush builds no plans, and
        // recording the signature then would silence the gate while the
        // kept plans replay stale on the next ownership gain. `sound_dirty`
        // clears on that same condition only — a non-owner flush consumed
        // nothing, and clearing it would drop the pending replan while the
        // kept plans stay stale until some unrelated change re-dirties it.
        if replanned {
            self.sound_dirty = false;
            self.sound_vis_snapshot = self.runtime.sound_layer_signature();
        }
        false
    }

    /// Load warnings plus whatever the scene runtime reports, under the same
    /// bounds as every other diagnostics log: built through a
    /// [`truongpaper_renderer::DiagnosticsLog`] so the combined list is
    /// deduplicated (internal load-warning duplicates and load-vs-runtime
    /// duplicates alike), capped at `MAX_DIAGNOSTICS` (50), and each message
    /// truncated to 1024 chars. Cloning `load_warnings` uncapped and then
    /// appending the runtime's (also up to 50) bypassed those bounds and
    /// sent an unbounded payload to the UI.
    fn diagnostics(&self) -> Vec<String> {
        let mut log = truongpaper_renderer::DiagnosticsLog::default();
        log.extend(self.diag.load_warnings.iter().cloned());
        log.extend(self.runtime.diagnostics());
        log.to_vec()
    }

    /// Whether [`Self::diagnostics`] would be empty, without materializing
    /// it: the cross-monitor suppression snapshots only need emptiness, and
    /// building the full (cloned, deduplicated) list per scene per pass —
    /// then again in `take_diagnostics` — wasted the double clone. Peekable
    /// sources answer without cloning (load warnings, the graph's log, the
    /// skipped-script slots); the runtime's extra/disabled-slot notes have
    /// no peek accessor, so only in the all-peek-empty case is the runtime
    /// log materialized (an empty one is cheap to build).
    fn diagnostics_is_empty(&self) -> bool {
        if !self.diag.load_warnings.is_empty()
            || !self.runtime.graph().diagnostics.as_slice().is_empty()
            || !self.runtime.skipped_script_slots().is_empty()
        {
            return false;
        }
        self.runtime.diagnostics().is_empty()
    }

    /// Whether an embedded-video pause/settings dispatch is still
    /// unconfirmed (a timed-out tracked dispatch, or never-yet-applied
    /// state): the next sync pass must run to retry it, so the render
    /// loop's idle gate and pass-end idle accounting treat it as pending
    /// work — a paused scene has nothing animating, and without this the
    /// loop idles with the decoder still playing audibly / unmuted.
    fn video_sync_pending(&self) -> bool {
        !self.videos.is_empty()
            && (self.video_paused != Some(self.paused)
                || self.video_settings_unapplied
                || self.video_settings.is_none())
    }

    fn set_paused(&mut self, paused: bool) {
        // A video dispatch that timed out (see `TrackedVideoSource`) must be
        // retried on the next sync even though the scene's own paused state
        // already matches: only the videos are re-driven in that case.
        let video_needs_sync = self.video_paused != Some(paused);
        if self.paused == paused && !video_needs_sync {
            return;
        }
        let changed = self.paused != paused;
        self.paused = paused;
        if changed {
            self.runtime.set_paused(paused);
            if let Some(sounds) = &mut self.sounds {
                sounds.set_paused(paused);
            }
            // No catch-up step after a pause.
            self.last_frame = Instant::now();
        }
        if video_needs_sync && !self.video_dispatch_deferred {
            // A dispatch that already timed out this pass defers its retry
            // to the next sync pass (see `video_dispatch_deferred`).
            let mut applied = true;
            for v in &mut self.videos {
                let ok = v.source.set_paused_tracked(paused);
                applied &= ok;
            }
            if applied {
                self.video_paused = Some(paused);
            } else {
                self.video_dispatch_deferred = true;
            }
        }
    }

    /// Opens (owner) or releases (non-owner) the scene's audio output. The next
    /// [`Self::apply_adjustments`] (re)starts the sound layers and re-applies the embedded-video
    /// mute state.
    fn set_sound_owner(&mut self, owner: bool) {
        if self.sound_owner == owner {
            // Permanent owner whose construction failed keeps ownership forever,
            // so the loss-clearing below never runs: retry construction once the
            // latch has aged out instead of staying silent for the scene's life.
            let retry_due = owner
                && self.sound_unavailable
                && self.sounds.is_none()
                && self
                    .sound_unavailable_at
                    .is_some_and(|at| at.elapsed() >= SOUND_UNAVAILABLE_RETRY);
            if !retry_due {
                return;
            }
            self.sound_unavailable = false;
            self.sound_unavailable_at = None;
            match truongpaper_audio::SceneSoundPlayer::new() {
                Ok(player) => {
                    self.sounds = Some(player);
                    self.sound_plans.clear();
                    // Force the following `apply_adjustments` down its first-volume
                    // path so the recovered player actually starts the plans.
                    self.sound_volume = None;
                    self.video_settings = None;
                }
                Err(err) => {
                    tracing::warn!("scene sounds disabled (audio output unavailable): {err}");
                    self.sound_unavailable = true;
                    self.sound_unavailable_at = Some(Instant::now());
                }
            }
            return;
        }
        self.sound_owner = owner;
        // Resuming a kept player with its kept plans (below) must not go
        // down the first-volume path, which would replan/restarts every
        // layer from its first sample on every ownership flap. Loss keeps
        // the volume too, so the regain compares against the same level.
        let mut keep_volume = !owner;
        if owner {
            if self.sounds.is_none() && !self.sound_unavailable {
                match truongpaper_audio::SceneSoundPlayer::new() {
                    Ok(player) => self.sounds = Some(player),
                    Err(err) => {
                        tracing::warn!("scene sounds disabled (audio output unavailable): {err}");
                        self.sound_unavailable = true;
                        self.sound_unavailable_at = Some(Instant::now());
                    }
                }
            } else if self.sounds.is_some() && !self.sound_plans.is_empty() {
                // Resume the kept player/plans: pause first (a paused scene
                // must not blip), then replay the stored plans. The plans'
                // master volume is zeroed for the replay and `sound_volume`
                // reset to match: the stored plans can carry a stale
                // pre-loss volume (adjustments that changed while this
                // monitor was a non-owner — e.g. muted while hidden, when
                // the flush/frame loops skip `apply_adjustments` — never
                // retuned them), and `play_plans` adopts the first plan's
                // master volume, so replaying as stored could briefly
                // unmute before the following `apply_adjustments` retunes.
                // Every caller applies adjustments right after gaining
                // ownership, which retunes the player and the stored plans
                // to the current volume (or stays at 0 when muted).
                if let Some(sounds) = &mut self.sounds {
                    sounds.set_paused(self.paused);
                    let plans: Vec<truongpaper_audio::SoundLayerPlan> = self
                        .sound_plans
                        .iter()
                        .map(|plan| {
                            let mut plan = plan.clone();
                            plan.master_volume = 0.0;
                            plan.volume =
                                truongpaper_audio::effective_volume(plan.layer_volume, 0.0);
                            plan
                        })
                        .collect();
                    sounds.play_plans(plans);
                    self.sound_volume = Some(0.0);
                }
                keep_volume = true;
            }
        } else if let Some(sounds) = &mut self.sounds {
            // Ownership loss suspends playback but keeps the player, its
            // plans, each layer's current candidate and the finished-Single
            // records: construction can fail or stall, and a resume (the
            // same scene regaining ownership next pass) should replay what
            // was playing instead of rebuilding from scratch. `stop_all`
            // would clear the layers and finished records, restarting every
            // layer (finished Singles included) on the next gain.
            sounds.suspend_all_preserving();
        }
        if !owner {
            // Ownership loss clears the construction-failure latch: the next
            // ownership gain retries player construction instead of staying
            // silent for the rest of the scene's life (recoverable device
            // failures — output unplugged/replugged — must not latch forever).
            self.sound_unavailable = false;
            self.sound_unavailable_at = None;
        }
        if !keep_volume {
            self.sound_volume = None;
        }
        self.video_settings = None;
    }

    /// Applies volume / mute / speed changes to the sound layers and embedded videos.
    fn apply_adjustments(&mut self, adj: &UniversalAdjustments) {
        let volume = if self.sound_owner {
            scene_master_volume(adj)
        } else {
            0.0
        };
        if self.sound_volume != Some(volume) {
            // First volume for this player (owner just gained): start the plans. Later
            // changes only retune the master volume live — stopping and re-playing every
            // layer on a volume drag restarted looped sounds from their first sample.
            let first = self.sound_volume.is_none();
            self.sound_volume = Some(volume);
            if let Some(sounds) = &mut self.sounds {
                if first {
                    // Pause before the first play: playing first and pausing
                    // after let a paused scene blip audibly until `set_paused`.
                    sounds.set_paused(self.paused);
                    let plans = self.runtime.sound_plans(&self.vfs, volume, &mut self.rng);
                    self.sound_plans = plans.clone();
                    sounds.play_plans(plans);
                    self.sound_vis_snapshot = self.runtime.sound_layer_signature();
                } else {
                    sounds.set_master_volume(volume);
                }
            }
            // Keep the stored plans' master/volume in step with the live
            // volume change: a later replan compares against these, and a
            // stale master would read as a plan change and restart every
            // layer on the next property flush.
            if !first {
                for plan in &mut self.sound_plans {
                    plan.master_volume = volume;
                    plan.volume = truongpaper_audio::effective_volume(plan.layer_volume, volume);
                }
            }
        }
        self.speed = truongpaper_renderer::clamp_playback_speed(adj.playback_speed);
        let mut settings = video_settings(adj);
        settings.muted |= !self.sound_owner;
        if self.video_settings != Some(settings) {
            if self.video_dispatch_deferred {
                // A dispatch already timed out this pass: defer the retry
                // to the next sync pass instead of re-dispatching at every
                // later same-pass sync (flush -> post-flush -> frame).
                self.video_settings_unapplied = true;
            } else {
                // Cache only when every source's dispatch actually ran: a
                // timed-out dispatch (see `TrackedVideoSource`) leaves the
                // previous settings in effect, so record nothing and retry on
                // the next sync instead of stranding the video muted/audible
                // at the old volume. The failure is also flagged unapplied so
                // the idle gate/pass-end accounting keeps a pass coming to
                // retry it (`video_sync_pending`): `video_settings` still
                // holding the old confirmed value cannot express "pending".
                let mut applied = true;
                for v in &mut self.videos {
                    let ok = v.source.apply_settings_tracked(settings);
                    applied &= ok;
                }
                if applied {
                    self.video_settings = Some(settings);
                    self.video_settings_unapplied = false;
                } else {
                    self.video_settings_unapplied = true;
                    self.video_dispatch_deferred = true;
                }
            }
        } else {
            // Desired settings are the confirmed ones again (e.g. a volume
            // drag reverted after a timed-out dispatch): nothing pending.
            self.video_settings_unapplied = false;
        }
    }
}

enum Content {
    /// Nothing loaded (no source yet, webview / application wallpaper, or load failure).
    None,
    Photo,
    WebviewPreview,
    Scene(Box<SceneState>),
}

/// Whether the installed scene's layout size (`installed_scene_size`, the
/// concrete size its load ran against) no longer matches the size the
/// current span/config requires: the installed scene was laid out for the
/// wrong canvas and must be reloaded, however the *synced* span record
/// reads. Pure; unit tested.
fn installed_scene_is_stale(installed: Option<[f32; 2]>, desired: [f32; 2]) -> bool {
    installed != Some(desired)
}

/// Whether the installed scene may be kept across this sync pass. The
/// installed canvas must match the desired one; a span-size change since
/// the last sync normally forbids the keep (the running copy was laid
/// out for the old canvas) — but a span toggle *away and back* lands on
/// the same canvas again, and when no correct-size resubmit is in
/// flight to preserve (`load_preservable` false), the span change alone
/// must not force a pointless reload of a scene already laid out for
/// exactly the desired canvas. With a preservable resubmit in flight
/// the keep is still refused on a span change, so `finish_scene`
/// installs it instead of stranding it behind the kept copy. Pure;
/// unit tested.
fn keep_installed_scene(
    span_size_changed: bool,
    load_preservable: bool,
    installed_matches_desired: bool,
) -> bool {
    installed_matches_desired && (!span_size_changed || !load_preservable)
}

/// Whether an in-flight (`awaiting_*`) scene load already targets
/// `desired` for `generation`, so a sync pass must preserve it instead of
/// clearing the await / discarding a ready result and submitting a
/// duplicate. The in-flight markers alone decide: a stale `ready_scene`
/// (an older size or generation that finished first and is waiting in the
/// slot) must not veto the correct in-flight load — `finish_scene`
/// discards a stale-size ready result while keeping the await for the
/// correctly-sized resubmit, so preserving both is safe and the correct
/// load wins. The `ready` argument is kept for the call sites' symmetry
/// with the slot they pass; it no longer gates the answer. Pure; unit
/// tested.
fn scene_load_preservable(
    awaiting_generation: Option<u64>,
    awaiting_size: Option<[f32; 2]>,
    ready: Option<(u64, [f32; 2])>,
    generation: u64,
    desired: [f32; 2],
) -> bool {
    let _ = ready;
    awaiting_generation == Some(generation) && awaiting_size == Some(desired)
}

struct MonitorRenderer {
    monitor_id: String,
    surface: wgpu::Surface<'static>,
    config: wgpu::SurfaceConfiguration,
    scale_factor: f32,
    compositor: CompositorPipeline,
    generation: Option<u64>,
    /// The span size `generation` was synced (submitted/kept) against: the
    /// span canvas a scene load was laid out for (`None` = unspanned, its own
    /// size). A span toggle/hotplug changes this with no host generation
    /// change, so `sync_content` keys on it alongside the generation or
    /// spanned scene copies stay on the old union canvas. `None` is also the
    /// never-synced value, but the `generation: None` check keeps the first
    /// sync from ever reading as a keep.
    synced_span_size: Option<[f32; 2]>,
    /// The photo-display cap (`max_display`) `generation` was synced against
    /// (`None` = never synced): a span toggle grows the cap (the union
    /// canvas), and a content kept at the pre-span cap would stay decoded
    /// blurry, so `sync_content` resubmits when it changes too.
    synced_photo_cap: Option<(u32, u32)>,
    /// The concrete monitor size the *installed* scene (`content`) was laid
    /// out at (its `SceneDone::monitor_size`): the span canvas while spanned,
    /// else the display's own size. Tracked separately from
    /// `synced_span_size`, which is recorded at *submit* time: a sync pass
    /// that records the new span size and then keeps the old scene (see the
    /// keep path in `sync_content`) must not strand that old-canvas scene —
    /// with only the synced record, every later pass reads as a keep. The
    /// keep/resubmit decision keys on this installed size instead. `None`
    /// when no scene is installed.
    installed_scene_size: Option<[f32; 2]>,
    content: Content,
    from: Option<LayerTexture>,
    to: Option<LayerTexture>,
    transition_started: Option<Instant>,
    last_uniforms: Option<CompositorUniforms>,
    dirty: bool,
    was_rendering: bool,
    started: Instant,
    /// The last scene load failed and nothing could be kept: show black.
    load_failed: bool,
    /// Scene load error waiting to be emitted as `wallpaper://error`.
    pending_error: Option<WallpaperErrorPayload>,
    /// A photo for this generation is being decoded on the worker; the previous frame stays.
    awaiting_photo: Option<u64>,
    /// The monitor size the in-flight scene load was submitted against
    /// (see `awaiting_photo`): a generation match alone is not enough
    /// across a resize rebuild at the same host generation, which
    /// resubmits at the new size — a done result at any other size is
    /// stale and must not clear the await (see `finish_scene`).
    awaiting_scene_size: Option<[f32; 2]>,
    /// The display cap the in-flight photo decode was submitted against:
    /// same stale-size hazard as `awaiting_scene_size` on the photo path
    /// (see `finish_photo`).
    awaiting_photo_cap: Option<(u32, u32)>,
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
    /// A webview-preview generation whose decode was deferred by the reveal
    /// window (see `IdleState::preview_retry_pending`): keeps the loop
    /// retrying until `sync_content` can submit it.
    preview_retry_pending: bool,
    /// First sync pass that saw the current generation's preview label with
    /// no registered window yet: `(generation, since)`, bounded by
    /// [`PREVIEW_INSERT_GRACE`] (see `preview_unregistered_deferrable`).
    preview_insert_wait_since: Option<(u64, Instant)>,
    /// A photo decode failed for the current generation (`finish_photo`):
    /// when this comes due the sync pass forgets the synced generation so
    /// `sync_content` re-submits the decode (paced, with exponential backoff
    /// per [`photo_retry_delay`]) instead of stranding the failure forever.
    photo_retry_at: Option<Instant>,
    /// Consecutive photo-decode failures for the current decode chain: the
    /// next failure's delay is `photo_retry_delay(photo_retry_attempt)`.
    /// Reset on a successful install (decode + upload) and on a genuinely
    /// new generation (not on a backoff retry, which forgets the synced
    /// generation as `None`).
    photo_retry_attempt: u32,
    /// A scene load failed for the current generation (`finish_scene`):
    /// when this comes due the sync pass forgets the synced generation so
    /// `sync_content` re-submits the load (paced, with exponential backoff
    /// per [`photo_retry_delay`]) instead of stranding the failure until a
    /// manual reapply — a transient CPU/GPU load failure (unreadable file,
    /// loader panic on the worker) must recover on its own. Blocked scenes
    /// do not arm this: `fail_scene` clears it and their reload rides the
    /// fault-block expiry instead.
    scene_retry_at: Option<Instant>,
    /// Consecutive scene-load failures for the current load chain: the
    /// next failure's delay is `photo_retry_delay(scene_retry_attempt)`.
    /// Reset on a successful install and on a genuinely new generation
    /// (not on a backoff retry, which forgets the synced generation as
    /// `None`).
    scene_retry_attempt: u32,
    /// `(key, value)` property pairs already applied to this monitor's
    /// scene *this pass* by a full apply: `sync_content`'s keep-path apply
    /// of the host descriptor or `finish_scene`'s replay of the descriptor
    /// merged while the scene loaded (and pairs the flush loop itself
    /// applied). Cleared at the top of every render pass (before the sync
    /// loop); the property-flush loop consults it so a drained delta
    /// repeating one of these exact pairs is not applied a second time in
    /// the same pass, while a delta with a newer value for the same key
    /// still lands. Pass-scoped only: never carried across a rebuild.
    pass_applied_properties: HashSet<(String, String)>,
}

/// Renderer state that survives a surface rebuild of an unchanged display.
struct Carry {
    generation: Option<u64>,
    /// The span size / photo cap the carried generation was synced against
    /// (see `MonitorRenderer::synced_span_size`): carried so a rebuild does
    /// not read as a keep at a size/cap the content was never submitted at.
    synced_span_size: Option<[f32; 2]>,
    synced_photo_cap: Option<(u32, u32)>,
    /// The installed scene's layout size, carried with the content it
    /// describes (see `MonitorRenderer::installed_scene_size`): dropping it
    /// across a rebuild would read every kept scene as stale (a needless
    /// reload), and inventing the synced size would re-strand a stale one.
    installed_scene_size: Option<[f32; 2]>,
    content: Content,
    from: Option<LayerTexture>,
    to: Option<LayerTexture>,
    transition_started: Option<Instant>,
    last_uniforms: Option<CompositorUniforms>,
    started: Instant,
    awaiting_photo: Option<u64>,
    /// The size/cap the carried in-flight load was submitted against (see
    /// `MonitorRenderer::awaiting_scene_size`): carried with the await so a
    /// load finishing after an unchanged-display rebuild is still
    /// size-keyed against the resubmit it races.
    awaiting_scene_size: Option<[f32; 2]>,
    awaiting_photo_cap: Option<(u32, u32)>,
    /// A pending diagnostics-clear must survive the rebuild or the UI keeps the old scene's
    /// messages forever.
    diag_clear: Option<Option<String>>,
    /// Whether the (new) surface window must stay hidden (system wallpaper showing through).
    hidden: bool,
    /// The carried content is a failed scene load: keep showing the failure state instead
    /// of retrying the load on the rebuilt surface.
    load_failed: bool,
    /// A deferred webview-preview decode (see `MonitorRenderer`): a surface
    /// rebuild must not drop the retry or the preview strands idle-skipped.
    preview_retry_pending: bool,
    /// The unregistered-label wait carried across the rebuild (see
    /// `MonitorRenderer::preview_insert_wait_since`).
    preview_insert_wait_since: Option<(u64, Instant)>,
    /// A failed photo decode's paced retry (see `MonitorRenderer`): a
    /// rebuild must not drop it or the failure strands until a generation
    /// change.
    photo_retry_at: Option<Instant>,
    /// Consecutive photo-decode failures carried across the rebuild (see
    /// `MonitorRenderer::photo_retry_attempt`).
    photo_retry_attempt: u32,
    /// A failed scene load's paced retry (see `MonitorRenderer`): carried
    /// across the rebuild so the retry still fires instead of stranding.
    scene_retry_at: Option<Instant>,
    /// Consecutive scene-load failures carried across the rebuild (see
    /// `MonitorRenderer::scene_retry_attempt`).
    scene_retry_attempt: u32,
}

/// Prefers an sRGB swapchain format (photos are uploaded as `Rgba8UnormSrgb`).
fn pick_surface_format(caps: &wgpu::SurfaceCapabilities) -> Option<wgpu::TextureFormat> {
    caps.formats
        .iter()
        .copied()
        .find(|f| f.is_srgb())
        .or_else(|| caps.formats.first().copied())
}

/// Cross-monitor empty-diagnostics suppression inputs for one
/// [`MonitorRenderer::take_diagnostics`] call, computed once per render pass
/// after the mutable frame pass (post-step diagnostics): per-wallpaper
/// running-copy counts and,
/// per wallpaper, whether any running copy's *current* diagnostics are
/// non-empty. Current (not last-sent) is the signal: a copy whose current
/// list is non-empty has already sent it or sends it at its next emission
/// point, so it owns the UI's list for that wallpaper; a copy whose current
/// list has emptied owns nothing, and keying suppression on its stale
/// last-sent list suppressed every copy's clear in turn (each copy's
/// `last_sent` advanced past the pending clear without emitting it),
/// stranding the previous scene's messages in the UI forever.
struct DiagnosticsSuppression<'a> {
    counts: &'a HashMap<String, usize>,
    any_nonempty_current: &'a HashMap<String, bool>,
}

/// The one empty-suppression rule: an empty payload/clear for a wallpaper is
/// suppressed only while *another* running copy of the same wallpaper has
/// non-empty current diagnostics (the UI keys diagnostics by wallpaper
/// alone, so the empty replace would wipe that copy's live list with no
/// re-emit coming). `own_copies` is how many of the counted copies are this
/// monitor's own (1 for its scene payload, 1 when its replacement scene
/// itself carries the cleared key). With no such other copy — including
/// when this monitor is the only/last copy — the empty payload emits: it
/// is the clear the UI needs.
fn suppress_empty_diagnostics(
    suppression: &DiagnosticsSuppression<'_>,
    wallpaper_id: &str,
    own_copies: usize,
) -> bool {
    suppression
        .counts
        .get(wallpaper_id)
        .copied()
        .unwrap_or(0)
        .saturating_sub(own_copies)
        > 0
        && suppression
            .any_nonempty_current
            .get(wallpaper_id)
            .copied()
            .unwrap_or(false)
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
            synced_span_size: None,
            synced_photo_cap: None,
            installed_scene_size: None,
            content: Content::None,
            from: None,
            to: None,
            transition_started: None,
            last_uniforms: None,
            dirty: true,
            was_rendering: false,
            started: Instant::now(),
            load_failed: false,
            pending_error: None,
            awaiting_photo: None,
            awaiting_scene_size: None,
            awaiting_photo_cap: None,
            ready_scene: None,
            stalled: false,
            diag_clear: None,
            hidden: false,
            overlay: None,
            overlay_text: None,
            preview_retry_pending: false,
            preview_insert_wait_since: None,
            photo_retry_at: None,
            photo_retry_attempt: 0,
            scene_retry_at: None,
            scene_retry_attempt: 0,
            pass_applied_properties: HashSet::new(),
        })
    }

    /// Detaches the GPU content (scene / photo textures are device-level, not surface-bound) and
    /// drops the surface, so the platform windows can be rebuilt without reloading the scene.
    fn into_carry(self) -> Carry {
        let Self {
            generation,
            synced_span_size,
            synced_photo_cap,
            installed_scene_size,
            content,
            from,
            to,
            transition_started,
            last_uniforms,
            started,
            awaiting_photo,
            awaiting_scene_size,
            awaiting_photo_cap,
            diag_clear,
            hidden,
            load_failed,
            preview_retry_pending,
            preview_insert_wait_since,
            photo_retry_at,
            photo_retry_attempt,
            scene_retry_at,
            scene_retry_attempt,
            ..
        } = self;
        Carry {
            generation,
            synced_span_size,
            synced_photo_cap,
            installed_scene_size,
            content,
            from,
            to,
            transition_started,
            last_uniforms,
            started,
            awaiting_photo,
            awaiting_scene_size,
            awaiting_photo_cap,
            diag_clear,
            hidden,
            load_failed,
            preview_retry_pending,
            preview_insert_wait_since,
            photo_retry_at,
            photo_retry_attempt,
            scene_retry_at,
            scene_retry_attempt,
        }
    }

    fn restore(&mut self, carry: Carry) {
        self.generation = carry.generation;
        self.synced_span_size = carry.synced_span_size;
        self.synced_photo_cap = carry.synced_photo_cap;
        self.installed_scene_size = carry.installed_scene_size;
        self.content = carry.content;
        self.from = carry.from;
        self.to = carry.to;
        self.transition_started = carry.transition_started;
        self.last_uniforms = carry.last_uniforms;
        self.started = carry.started;
        self.awaiting_photo = carry.awaiting_photo;
        self.awaiting_scene_size = carry.awaiting_scene_size;
        self.awaiting_photo_cap = carry.awaiting_photo_cap;
        self.diag_clear = carry.diag_clear;
        self.hidden = carry.hidden;
        self.load_failed = carry.load_failed;
        self.preview_retry_pending = carry.preview_retry_pending;
        self.preview_insert_wait_since = carry.preview_insert_wait_since;
        self.photo_retry_at = carry.photo_retry_at;
        self.photo_retry_attempt = carry.photo_retry_attempt;
        self.scene_retry_at = carry.scene_retry_at;
        self.scene_retry_attempt = carry.scene_retry_attempt;
        self.dirty = true;
    }

    /// Scene diagnostics to emit now: once after load and once after the first seconds of frames,
    /// each only when non-empty and changed (plus the empty clears below).
    /// Cross-monitor empty suppression is per [`DiagnosticsSuppression`]
    /// (the rule itself lives in [`suppress_empty_diagnostics`]): an empty
    /// payload is suppressed only while another copy runs the same
    /// wallpaper with non-empty *current* diagnostics; when no other copy
    /// has a live list, this copy emits the empty clear. The UI keys
    /// diagnostics by wallpaper alone, so an *empty* emission (a clear, or
    /// a stage-0 load with no messages) for a wallpaper another monitor
    /// still runs with a live list would wipe that list from the UI with
    /// no re-emit coming (its stage is unchanged). The suppressed clear is
    /// still consumed (below) at this monitor's next emission point so it
    /// cannot wedge the idle-skip gate. Non-empty payloads always emit —
    /// they replace the shared key with fresher messages. A clear is also
    /// suppressed when this monitor's own replacement scene carries the
    /// same wallpaper (its payload below is authoritative).
    ///
    /// A pending clear is emitted *together with* the replacement scene's
    /// first diagnostics (clear first), never ahead of them: returning the
    /// clear alone consumed it on the pass the new scene loaded, and the
    /// new scene's first emit then depended on a later pass that an idle
    /// loop could skip. While a scene is present but its emit is not ready
    /// this pass (pre-settle, or nothing new post-settle) the clear stays
    /// pending; with no scene installed it emits alone.
    fn take_diagnostics(
        &mut self,
        suppression: &DiagnosticsSuppression<'_>,
    ) -> Vec<WallpaperDiagnosticsPayload> {
        // Peek first, consume only when actually emitting: taking it up front
        // lost the clear when suppression applied, so no later pass ever
        // emitted it.
        let clear_id = self.diag_clear.clone().filter(|wallpaper_id| {
            !wallpaper_id.as_ref().is_some_and(|id| {
                let own_runs = matches!(&self.content, Content::Scene(scene) if scene.wallpaper_id.as_ref() == Some(id));
                own_runs || suppress_empty_diagnostics(suppression, id, 0)
            })
        });
        // A suppressed clear (this monitor's own replacement scene carries
        // the key's list) must not stay pending forever: it would wedge
        // the idle-skip gate (`diag_clear.is_some()` keeps every pass
        // awake). Consume it — silently — at the next emission point below
        // (this monitor's replacement scene payload, its no-scene clear,
        // or its settle), by which time this monitor's own payload has
        // superseded the cleared list.
        let clear_suppressed = self.diag_clear.is_some() && clear_id.is_none();
        // Settle reached this call (stage 0 emits immediately; stage 1
        // settles by engine elapsed *or* wall-clock since stage 1 began —
        // the engine clock freezes while paused, the wall clock does not).
        let mut settle_reached = false;
        let scene_payload = match &mut self.content {
            Content::Scene(scene) => {
                let current = scene.diagnostics();
                match scene.diag.stage {
                    0 => {
                        scene.diag.stage = 1;
                        scene.diag.stage_started = Some(Instant::now());
                        settle_reached = true;
                        // Every new load replaces the UI's list (an empty list
                        // clears the previous scene's messages) — unless the
                        // payload is empty AND another monitor still runs this
                        // wallpaper: the UI keys by wallpaper alone, so the
                        // empty replace would wipe that monitor's live list
                        // with no re-emit coming. Stage/last_sent still
                        // advance so later diffs stay correct.
                        scene.diag.last_sent = current.clone();
                        let suppress_empty_payload = scene
                            .wallpaper_id
                            .as_ref()
                            .is_some_and(|id| suppress_empty_diagnostics(suppression, id, 1));
                        if current.is_empty() && suppress_empty_payload {
                            None
                        } else {
                            Some(WallpaperDiagnosticsPayload {
                                monitor_id: self.monitor_id.clone(),
                                wallpaper_id: scene.wallpaper_id.clone(),
                                messages: current,
                            })
                        }
                    }
                    1 if scene.runtime.elapsed() >= DIAGNOSTICS_SETTLE_SECS
                        || scene.diag.stage_started.is_some_and(|at| {
                            at.elapsed().as_secs_f32() >= DIAGNOSTICS_SETTLE_SECS
                        }) =>
                    {
                        scene.diag.stage = 2;
                        settle_reached = true;
                        // The settle snapshot only adds when something new showed up.
                        // An empty payload is suppressed cross-monitor like
                        // stage 0 (the UI keys by wallpaper alone, so an
                        // empty replace would wipe another monitor's live
                        // list); `last_sent` still advances.
                        let suppress_empty_payload = scene
                            .wallpaper_id
                            .as_ref()
                            .is_some_and(|id| suppress_empty_diagnostics(suppression, id, 1));
                        diagnostics_to_emit(&current, &scene.diag.last_sent).and_then(|messages| {
                            scene.diag.last_sent = messages.clone();
                            if messages.is_empty() && suppress_empty_payload {
                                None
                            } else {
                                Some(WallpaperDiagnosticsPayload {
                                    monitor_id: self.monitor_id.clone(),
                                    wallpaper_id: scene.wallpaper_id.clone(),
                                    messages,
                                })
                            }
                        })
                    }
                    1 => {
                        // Arm the wall-clock settle timer for scenes that
                        // entered stage 1 before it existed (carried state).
                        scene.diag.stage_started.get_or_insert_with(Instant::now);
                        None
                    }
                    // Post-settle: a later property reload (`flush_pending_reload`)
                    // replaces the load warnings, and new runtime diagnostics can
                    // appear — emit when something new showed up instead of stranding
                    // the reload warnings (returning nothing forever after stage 2
                    // kept them from ever reaching the UI).
                    _ => {
                        settle_reached = true;
                        // Empty payloads suppressed cross-monitor like stage
                        // 0/stage 1 (see above); `last_sent` still advances.
                        let suppress_empty_payload = scene
                            .wallpaper_id
                            .as_ref()
                            .is_some_and(|id| suppress_empty_diagnostics(suppression, id, 1));
                        diagnostics_to_emit(&current, &scene.diag.last_sent).and_then(|messages| {
                            scene.diag.last_sent = messages.clone();
                            if messages.is_empty() && suppress_empty_payload {
                                None
                            } else {
                                Some(WallpaperDiagnosticsPayload {
                                    monitor_id: self.monitor_id.clone(),
                                    wallpaper_id: scene.wallpaper_id.clone(),
                                    messages,
                                })
                            }
                        })
                    }
                }
            }
            _ => None,
        };
        let mut out = Vec::new();
        if let Some(payload) = scene_payload {
            if let Some(wallpaper_id) = clear_id {
                self.diag_clear.take();
                out.push(WallpaperDiagnosticsPayload {
                    monitor_id: self.monitor_id.clone(),
                    wallpaper_id,
                    messages: Vec::new(),
                });
            } else if clear_suppressed {
                self.diag_clear.take();
            }
            out.push(payload);
        } else if !matches!(self.content, Content::Scene(_)) {
            // No scene installed: the clear emits alone and is consumed.
            if let Some(wallpaper_id) = clear_id {
                self.diag_clear.take();
                out.push(WallpaperDiagnosticsPayload {
                    monitor_id: self.monitor_id.clone(),
                    wallpaper_id,
                    messages: Vec::new(),
                });
            } else if clear_suppressed {
                self.diag_clear.take();
            }
        } else if settle_reached {
            // The replacement settled unchanged (no new messages to emit):
            // consume the deferred clear with this emission anyway —
            // waiting for a *changed* payload stranded the previous
            // scene's diagnostics in the UI forever.
            if let Some(wallpaper_id) = clear_id {
                self.diag_clear.take();
                out.push(WallpaperDiagnosticsPayload {
                    monitor_id: self.monitor_id.clone(),
                    wallpaper_id,
                    messages: Vec::new(),
                });
            } else if clear_suppressed {
                self.diag_clear.take();
            }
        }
        out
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
        // Refresh the panic-path snapshot for this monitor (see
        // `RENDERER_DIAG_SNAPSHOT`): pending clear + live scene wallpaper.
        let live_scene = match &self.content {
            Content::Scene(scene) => scene.wallpaper_id.clone(),
            _ => None,
        };
        let pending_clear = self.diag_clear.clone();
        let mut snapshot = RENDERER_DIAG_SNAPSHOT.lock();
        snapshot.retain(|(id, _, _)| id != &self.monitor_id);
        snapshot.push((self.monitor_id.clone(), pending_clear, live_scene));
    }

    /// Drops the scene and shows the failure state (black surface plus the error card), as for
    /// a scene that failed to load. The scene is not restored again.
    fn fail_scene(&mut self, device: &wgpu::Device, rt: Option<&MonitorRuntime>, message: String) {
        let had_scene = matches!(self.content, Content::Scene(_));
        if let Content::Scene(old) = &self.content {
            // Dropping the scene strands its UI diagnostics unless cleared.
            self.diag_clear = Some(old.wallpaper_id.clone());
        }
        self.content = Content::None;
        self.installed_scene_size = None;
        // Drop the previous frame's transition layers with the scene (and
        // their cached bind groups): keeping them let the next photo
        // install resurrect the stale `to` texture as its transition
        // `from`, and left compositor caches referencing dropped views.
        // The failure surface itself is the black clear `frame` presents
        // for `Content::None` + `load_failed`.
        self.from = None;
        self.to = None;
        self.transition_started = None;
        self.compositor.invalidate_caches();
        self.load_failed = true;
        // A blocked scene reloads when its fault block expires (render
        // loop), not on the paced load retry: clear any retry a previous
        // load failure armed so the two recovery paths cannot race (the
        // retry forgetting the generation would re-emit this failure
        // every backoff while the block stands).
        self.scene_retry_at = None;
        self.scene_retry_attempt = 0;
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
        max_display: (u32, u32),
        rt: Option<&MonitorRuntime>,
        span_size: Option<[f32; 2]>,
        // This pass's paused / sound-owner state, synced into a kept scene
        // *before* its property flush below (the flush replans sounds with
        // that fresh state, not last frame's).
        scene_paused: bool,
        scene_sound_owner: bool,
    ) {
        let (worker, scene_worker) = workers;
        let generation = rt.map_or(0, |r| r.generation);
        // The generation alone is not the keep key: a span toggle/hotplug
        // changes the union canvas (`span_size`) and grows the photo-display
        // cap (`max_display`) with no host generation change. Keeping on the
        // generation alone left spanned scene copies laid out on the old
        // union canvas and a span-source photo decoded at the pre-span cap
        // (blurry), so both keys must match the last sync to keep. Captured
        // before the preview-deferral return below (which must not record
        // them: the retry then re-derives the change) and recorded with the
        // generation assignment after that gate.
        let span_size_changed = self.synced_span_size != span_size;
        let cap_changed = self.synced_photo_cap != Some(max_display);
        // The size a scene load for this pass must run against (the span
        // canvas, else this display's own size), and whether the installed
        // scene is stale against it. The installed size — not the synced
        // record above, which is written at submit time — is the authority:
        // a pass that recorded a new span size and then kept the old scene
        // left `synced_span_size` already matching while the running copy
        // still sits on the old canvas, so the plain keep check below
        // would strand it forever.
        let desired_scene_size = match rt.map(|r| &r.active) {
            Some(ActiveRuntime::Scene(_)) => Some(span_size.unwrap_or_else(|| {
                scene_monitor_size(self.config.width, self.config.height, self.scale_factor)
            })),
            _ => None,
        };
        let installed_scene_stale = desired_scene_size.is_some_and(|desired| {
            matches!(&self.content, Content::Scene(scene)
                if rt.is_some_and(|r| matches!(&r.active, ActiveRuntime::Scene(desc) if same_scene(&scene.desc, desc))))
                && installed_scene_is_stale(self.installed_scene_size, desired)
        });
        if self.generation == Some(generation) && !span_size_changed && !cap_changed {
            // Keeping the synced content supersedes any deferred preview
            // retry from an earlier pass: clear it here like the post-gate
            // clear below does, or the idle term stays set and spins the
            // loop retrying a preview this generation no longer needs.
            self.preview_retry_pending = false;
            if !installed_scene_stale {
                return;
            }
            // Installed scene is on the wrong canvas: returning here would
            // strand it, but a correct in-flight/ready resubmit must be
            // preserved for `finish_scene` (same pass) to install — only
            // fall through (to resubmit) when none exists.
            let ready_info = self
                .ready_scene
                .as_ref()
                .map(|done| (done.generation, done.monitor_size));
            if desired_scene_size.is_some_and(|desired| {
                scene_load_preservable(
                    self.awaiting_photo,
                    self.awaiting_scene_size,
                    ready_info,
                    generation,
                    desired,
                )
            }) {
                return;
            }
        }
        if let Some(ActiveRuntime::Webview {
            label,
            preview_path: Some(_),
            ..
        }) = rt.map(|runtime| &runtime.active)
        {
            // One snapshot under one lock: reading can-show / reveal-pending /
            // registered as three separate lookups let a build's `WINDOWS`
            // insert land between them, pairing a pre-insert "not pending"
            // with a post-insert "registered" (or vice versa) and taking the
            // vanished return for a window that had just appeared.
            let preview_state = crate::wallpaper_webview::preview_label_state(label);
            if !preview_state.can_show {
                // Deferred until the reveal window opens: flag it so the loop
                // retries in a retry wait instead of idle-skipping (the reveal
                // expiry posts no host change, so an idle skip here would
                // strand the preview until some unrelated change). Only while
                // the reveal is actually pending — a vanished label can never
                // become ready, and retrying for it would spin the loop.
                self.preview_retry_pending = preview_state.reveal_pending;
                if self.preview_retry_pending {
                    self.preview_insert_wait_since = None;
                    // Flag any in-flight scene load for the superseded
                    // generation stale before deferring (the post-gate
                    // `note_generation` below is unreachable on this return).
                    scene_worker.note_generation(&self.monitor_id, generation);
                    return;
                }
                // No registered window carries the label at all (a registered
                // one would be reveal-pending or showable). Between
                // `set_runtime` and the build's `WINDOWS` insert — which
                // happens only after the load gate and does not itself
                // reopen this pass — that is "not yet inserted", not
                // "vanished", while the generation was just set (not yet
                // recorded here): defer without recording the generation or
                // clearing the failure/retry state, explicitly re-queued via
                // `preview_retry_pending` so the loop retries next pass
                // instead of idle-skipping past the insert. Bounded by
                // `PREVIEW_INSERT_GRACE`: a build that never inserts falls
                // through to the vanished clears below instead of retrying
                // at `RETRY_WAIT` forever.
                let now = Instant::now();
                let wait_since = match self.preview_insert_wait_since {
                    Some((seen_generation, since)) if seen_generation == generation => {
                        (generation, since)
                    }
                    _ => (generation, now),
                };
                self.preview_insert_wait_since = Some(wait_since);
                if !preview_state.registered
                    && preview_unregistered_deferrable(
                        self.generation,
                        generation,
                        Some(wait_since),
                        now,
                    )
                {
                    self.preview_retry_pending = true;
                    scene_worker.note_generation(&self.monitor_id, generation);
                    return;
                }
                // Re-read before the vanished return: the build's insert may
                // have landed after the snapshot above (between that snapshot
                // and this return). A now-registered, now-showable window
                // must submit below instead of being recorded as
                // synced-but-vanished (which would strand it: the next pass
                // early-returns on the recorded generation); a registered
                // but not-yet-showable one defers like the reveal-pending
                // path above (registered + not showable is reveal-pending
                // by construction).
                let preview_now = crate::wallpaper_webview::preview_label_state(label);
                if preview_now.registered && !preview_now.can_show {
                    self.preview_retry_pending = true;
                    self.preview_insert_wait_since = None;
                    scene_worker.note_generation(&self.monitor_id, generation);
                    return;
                }
                if !preview_now.registered {
                    // Past-grace fallthrough and the vanished path converge
                    // here (no registered window, so neither deferral above
                    // applies): record this generation as synced *before*
                    // clearing the wait, so a later pass that re-arms
                    // `preview_insert_wait_since` for the same generation
                    // reads `preview_unregistered_deferrable` as false
                    // (recorded == generation) instead of deferring for
                    // another grace window — forever, one 20 s grace at a
                    // time.
                    self.generation = Some(generation);
                    // Record the span/cap this generation synced against
                    // too, like the post-gate assignment below: without
                    // them the next pass reads a span/cap change against
                    // this recorded generation and re-enters the preview
                    // gate (re-arming the insert wait) instead of keeping
                    // the vanished terminal state.
                    self.synced_span_size = span_size;
                    self.synced_photo_cap = Some(max_display);
                    self.preview_insert_wait_since = None;
                    self.preview_retry_pending = false;
                    {
                        // The reveal window is gone for good (the label can
                        // never become ready): clear the failure/retry state
                        // here too. The clears below this early return are
                        // unreachable on this path, and a stale
                        // `photo_retry_at` would keep the `photo_retry_due`
                        // idle term true on every 250 ms pass forever —
                        // spinning the loop the pending flag exists to avoid.
                        self.load_failed = false;
                        self.photo_retry_at = None;
                        self.photo_retry_attempt = 0;
                    }
                    // Mirror the webview-preview reset in the match below
                    // (`Content::None` + transition layers dropped) and the
                    // scene-diagnostics clear above it: returning here
                    // without them left the previous content (possibly a
                    // running scene with its transition layers and installed
                    // size) on screen for a generation that will never
                    // submit a preview, and stranded its diagnostics in the
                    // UI list.
                    if matches!(self.content, Content::Scene(_)) {
                        if let Content::Scene(old) = &self.content {
                            self.diag_clear = Some(old.wallpaper_id.clone());
                        }
                    }
                    self.content = Content::None;
                    self.installed_scene_size = None;
                    self.from = None;
                    self.to = None;
                    self.transition_started = None;
                    self.compositor.invalidate_caches();
                    // The dropped content must leave the surface this
                    // pass: `dirty` (consumed by `present_clear`'s
                    // `dirty = false`) is the only signal that repaints a
                    // `Content::None` monitor, and nothing above set it —
                    // the previous scene/photo frame stayed on screen for
                    // a generation that will never submit a preview. Drop
                    // the stale in-flight markers with it: a late
                    // `finish_photo`/`finish_scene` for the replaced
                    // load must not install (or keep the loop awake) for
                    // this generation, and a preserved `ready_scene`
                    // would strand the monitor presenting nothing. With
                    // `awaiting_photo` cleared, the cleared surface also
                    // engages `present_clear` in `frame` even though
                    // `load_failed` was just reset above and the host
                    // still names a (now nonexistent) preview.
                    self.dirty = true;
                    self.awaiting_photo = None;
                    self.awaiting_scene_size = None;
                    self.awaiting_photo_cap = None;
                    if let Some(stale) = self.ready_scene.take() {
                        discard(stale);
                    }
                    // Flag any in-flight scene load for the superseded
                    // generation stale (see the deferral returns above).
                    scene_worker.note_generation(&self.monitor_id, generation);
                    return;
                }
                // Registered and showable on the re-read: fall through to
                // the submit paths below.
            }
        }
        self.preview_retry_pending = false;
        self.preview_insert_wait_since = None;
        // A genuinely new generation (a previous synced generation is being
        // replaced) starts a fresh decode chain: reset the failure counter.
        // A same-generation resync (span/cap change, stale-canvas
        // fall-through) must not: it reaches here with the synced generation
        // still recorded, and resetting would restart the backoff (and
        // re-emit the error card) mid-chain. A backoff retry forgets the
        // generation as `None`, so it must keep the counter escalating too.
        // The scene-load chain (`scene_retry_attempt`) follows the same
        // rule: a genuinely new generation restarts its backoff, a paced
        // scene retry (generation forgotten as `None`) keeps escalating.
        if photo_retry_reset_for_sync(self.generation, generation) {
            self.photo_retry_attempt = 0;
            self.scene_retry_attempt = 0;
        }
        self.generation = Some(generation);
        self.synced_span_size = span_size;
        self.synced_photo_cap = Some(max_display);
        self.dirty = true;
        self.load_failed = false;
        // A fresh submission supersedes any paced decode retry armed by the
        // previous attempt's failure (and any paced scene-load retry).
        self.photo_retry_at = None;
        self.scene_retry_at = None;
        let active = rt.map(|r| r.active.clone()).unwrap_or_default();
        // Decide the keep/resubmit and in-flight preservation *before*
        // clearing the await markers: this entry used to clear
        // `awaiting_*`/`ready_scene` unconditionally, so a pass triggered
        // by a cap (or generation) change discarded the resubmit already
        // in flight for the new canvas, and the same-scene keep path then
        // kept the old-canvas scene with `synced_span_size` already
        // recorded — stranding it permanently. A keep is only a keep when
        // the installed scene's canvas still matches; a correct
        // in-flight/ready resubmit (this generation, this size) is
        // preserved through either a keep or a stale-canvas reload.
        // Preservation is decided first: the keep below keys on it (see
        // `keep_installed_scene`), so a span toggle away-and-back whose
        // canvas matches again keeps the installed scene only when no
        // correct-size resubmit is in flight to preserve.
        let saved_awaiting_photo = self.awaiting_photo;
        let saved_awaiting_scene_size = self.awaiting_scene_size;
        let saved_awaiting_photo_cap = self.awaiting_photo_cap;
        let saved_ready_scene = self.ready_scene.take();
        let saved_ready_info = saved_ready_scene
            .as_ref()
            .map(|done| (done.generation, done.monitor_size));
        let preserve_inflight_scene_load = matches!(active, ActiveRuntime::Scene(_))
            && desired_scene_size.is_some_and(|desired| {
                scene_load_preservable(
                    saved_awaiting_photo,
                    saved_awaiting_scene_size,
                    saved_ready_info,
                    generation,
                    desired,
                )
            });
        let keep_scene = matches!(&active, ActiveRuntime::Scene(desc)
        if matches!(&self.content, Content::Scene(scene) if same_scene(&scene.desc, desc))
            && desired_scene_size.is_some_and(|desired| {
                keep_installed_scene(
                    span_size_changed,
                    preserve_inflight_scene_load,
                    !installed_scene_is_stale(self.installed_scene_size, desired),
                )
            }));
        if preserve_inflight_scene_load {
            self.awaiting_photo = saved_awaiting_photo;
            self.awaiting_scene_size = saved_awaiting_scene_size;
            self.awaiting_photo_cap = saved_awaiting_photo_cap;
            self.ready_scene = saved_ready_scene;
        } else {
            self.awaiting_photo = None;
            self.awaiting_scene_size = None;
            self.awaiting_photo_cap = None;
            if let Some(stale) = saved_ready_scene {
                discard(stale);
            }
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
                self.installed_scene_size = None;
                if !was_photo {
                    self.from = None;
                    if !was_preview {
                        self.to = None;
                    }
                    self.compositor.invalidate_caches();
                    release_gpu_and_heap(device);
                }
                let pending = host.take_pending_photo(&self.monitor_id, generation);
                let input = match (pending, path) {
                    (Some(img), _) => Some(PhotoInput::Image(img)),
                    (None, Some(path)) => Some(PhotoInput::Path(path)),
                    (None, None) => None,
                };
                let Some(input) = input else {
                    return;
                };
                // The previous frame stays on screen until the worker delivers this one.
                self.awaiting_photo = Some(generation);
                self.awaiting_photo_cap = Some(max_display);
                self.awaiting_scene_size = None;
                worker.submit(PhotoJob {
                    monitor_id: self.monitor_id.clone(),
                    generation,
                    wallpaper_id: rt.and_then(|r| r.wallpaper_id.clone()),
                    input,
                    max_display,
                    preview: false,
                });
            }
            ActiveRuntime::Scene(desc) => {
                // Deliberately do NOT clear `from`/`to`/`transition_started`
                // here: they hold the previous photo/preview frame (and any
                // photo transition still running into it), which must keep
                // repainting while this scene loads — the installed scene
                // renders directly, so its transition starts at install in
                // `finish_scene`, which clears the layers there instead.
                // Clearing at submit dropped the previous texture, so a
                // repaint-needed pass (resume/resize/uniforms change) in the
                // load window had nothing to draw but a cleared surface.
                // Re-applying / restoring the scene already on screen keeps it running; only
                // changed user properties are pushed to it. A changed span size
                // is not a keep when the running copy sits on the old canvas:
                // it must reload at the new one below (a cap-only change does
                // not affect a scene and still keeps). The one span-change
                // keep is the toggle away-and-back: the installed canvas
                // matches the desired one again and no correct-size resubmit
                // is in flight to preserve (see `keep_installed_scene`).
                // `keep_scene` (computed before the entry clear) also
                // requires the installed canvas to match, so a stale-canvas
                // scene reloads even when the synced span record already
                // reads current; its correct in-flight/ready resubmit, if
                // any, was preserved above and is installed by
                // `finish_scene` — never discard it here.
                if let Content::Scene(scene) = &mut self.content {
                    if keep_scene {
                        if scene.desc.user_properties_json != desc.user_properties_json {
                            // Fresh paused/owner first (the render loop
                            // re-syncs idempotently later in the pass): the
                            // property flush replans sounds, and it must see
                            // this pass's paused/owner, not the previous
                            // frame's. Adjustments come *after* the property
                            // flush: applied first (first-volume path) it
                            // would start the pre-property sound plans and
                            // the flush would immediately restart them replanned;
                            // after, it only retunes the master volume live
                            // (or starts the post-property plans on a fresh
                            // player, whose flush replan is skipped for want
                            // of a stored volume).
                            scene.set_paused(scene_paused);
                            scene.set_sound_owner(scene_sound_owner);
                            scene.apply_properties(device, queue, &desc.user_properties_json);
                            // Record this pass's full apply: the flush loop
                            // below must not re-apply a drained delta repeating
                            // any of these (key, value) pairs a second time
                            // this pass.
                            self.pass_applied_properties
                                .extend(property_pairs(&desc.user_properties_json));
                            scene.apply_adjustments(
                                &rt.map(MonitorRuntime::effective_adjustments)
                                    .unwrap_or_default(),
                            );
                        }
                        scene.wallpaper_id = rt.and_then(|r| r.wallpaper_id.clone());
                        scene.desc = desc;
                        return;
                    }
                }
                if preserve_inflight_scene_load {
                    // A resubmit for this generation at this canvas is
                    // already in flight (or ready): its await markers and
                    // ready result were preserved at entry above, and
                    // `finish_scene` installs it this pass or when the
                    // worker delivers. Submitting again would duplicate
                    // the load; clearing would strand the installed scene.
                    return;
                }
                if scene_blocked(&desc) {
                    self.fail_scene(device, rt, SCENE_BLOCKED_MESSAGE.into());
                    return;
                }
                // The CPU stage runs on the worker; the old scene keeps rendering until the
                // new one is ready (`finish_scene` swaps them).
                let monitor_size = span_size.unwrap_or_else(|| {
                    scene_monitor_size(self.config.width, self.config.height, self.scale_factor)
                });
                self.awaiting_photo = Some(generation);
                self.awaiting_scene_size = Some(monitor_size);
                self.awaiting_photo_cap = None;
                scene_worker.submit(SceneJob {
                    monitor_id: self.monitor_id.clone(),
                    generation,
                    monitor_size,
                    desc,
                });
            }
            ActiveRuntime::Webview {
                preview_path: Some(path),
                ..
            } => {
                self.content = Content::None;
                self.installed_scene_size = None;
                self.from = None;
                self.to = None;
                self.transition_started = None;
                self.compositor.invalidate_caches();
                self.awaiting_photo = Some(generation);
                self.awaiting_photo_cap = Some(max_display);
                self.awaiting_scene_size = None;
                worker.submit(PhotoJob {
                    monitor_id: self.monitor_id.clone(),
                    generation,
                    wallpaper_id: rt.and_then(|r| r.wallpaper_id.clone()),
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
                self.installed_scene_size = None;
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
        host: &WallpaperHost,
    ) {
        let Some(done) = self.ready_scene.take() else {
            return;
        };
        let stage_started = std::time::Instant::now();
        // Host-side currency first (see `finish_photo`): a load superseded
        // by a newer host generation — which landed after this pass's
        // runtime snapshot was taken, so the renderer's own synced
        // generation check below still passes — must not install. The
        // await stays standing for the superseding sync pass to clear.
        // Queried live from `host` (again after the GPU stage below): a
        // generation snapshot taken at pass start goes stale while the
        // load runs.
        if !photo_done_is_current(
            host.photo_done_host_generation(&self.monitor_id),
            done.generation,
        ) {
            discard(done);
            // No previous scene installed: nothing else drops/trims for
            // this discard (a previous scene's later swap/failure would),
            // so hand the freed pages back here (the reaper trims again
            // after its actual drop; a sync-drop fallback already freed).
            if !matches!(self.content, Content::Scene(_)) {
                release_free_memory();
            }
            return;
        }
        if self.generation != Some(done.generation) || self.awaiting_photo != Some(done.generation)
        {
            discard(done);
            if !matches!(self.content, Content::Scene(_)) {
                // No previous scene: trim for this discard (see above).
                release_free_memory();
            }
            return;
        }
        // Size-keyed acceptance: a resize rebuild resubmits this same host
        // generation at the new size (the fresh renderer has no synced
        // generation, so `sync_content` submits again), and the pre-resize
        // load then finishes against the resubmit's generation/await
        // markers. Installing it would swap in a graph laid out for the old
        // screen (stale screenResolution/camera/cursor) and clear the await,
        // discarding the correctly-sized resubmit when it lands. Discard
        // the stale result and keep the await for the resubmit.
        if self
            .awaiting_scene_size
            .is_some_and(|size| size != done.monitor_size)
        {
            discard(done);
            if !matches!(self.content, Content::Scene(_)) {
                // No previous scene: trim for this discard (see the
                // entry discards above).
                release_free_memory();
            }
            return;
        }
        self.awaiting_photo = None;
        self.awaiting_scene_size = None;
        self.dirty = true;
        if scene_blocked(&done.desc) {
            discard(done);
            // Pre-GPU blocked arm: `fail_scene` below trims only when a
            // previous scene was installed (its drop polls + trims). With
            // no previous scene, this discard is the only heap drop on
            // the path, so trim for it explicitly like the post-GPU
            // blocked arm does after its sync drop.
            if !matches!(self.content, Content::Scene(_)) {
                release_free_memory();
            }
            self.fail_scene(device, rt, SCENE_BLOCKED_MESSAGE.into());
            return;
        }
        // The old scene stays installed (and rendering) through the GPU
        // stage below: `Content` is swapped only in the success arm once
        // the post-stage currency/blocked rechecks pass. Clearing it here
        // (the old memory-saving order) left a black surface when the
        // replacement was superseded or blocked during its GPU stage —
        // the discard path below must be able to keep the previous scene
        // on screen untouched. Both scenes are therefore briefly resident
        // during the stage; the swap drops the old one at install.
        let mut dropped_wallpaper_id: Option<Option<String>> = None;
        if let Content::Scene(old) = &self.content {
            dropped_wallpaper_id = Some(old.wallpaper_id.clone());
        }
        let installed_size = done.monitor_size;
        let done_generation = done.generation;
        let desc = done.desc;
        with_faults(|l| l.set_current(Some(&scene_key(&desc))));
        let loaded = done.result.and_then(|cpu| {
            finish_scene_gpu(device, queue, cpu, &desc, rt).map_err(|err| err.to_string())
        });
        // Recheck currency *after* the GPU stage, before installing (or
        // emitting `loaded` for) the fresh scene: the stage runs long
        // enough for a newer apply to supersede this generation on
        // another thread, and for this scene's own load faults to block
        // it under the `set_current` above. Installing either would show
        // a superseded/blocked scene and announce it loaded; discard the
        // built state instead (the superseding sync pass owns this
        // monitor now; a blocked scene fails like the pre-stage check).
        if !photo_done_is_current(
            host.photo_done_host_generation(&self.monitor_id),
            done_generation,
        ) {
            // Superseded during the GPU stage: discard only the built
            // replacement. The previous scene is still installed in
            // `self.content` (never cleared above), keeps rendering, and
            // keeps its diagnostics — no `diag_clear` for it.
            if let Ok(state) = loaded {
                // Not `discard(state)` (which frees on the reaper thread):
                // a built `SceneState` is not `Send` (its embedded-video
                // source is a trait object), so it drops here.
                drop(state);
                // Hand the dropped replacement's freed heap pages back:
                // the superseded return below keeps the previous scene
                // installed, so no other arm polls/trims for this drop.
                release_free_memory();
            }
            return;
        }
        if scene_blocked(&desc) {
            if let Ok(state) = loaded {
                drop(state);
                // Hand the dropped replacement's freed heap pages back
                // explicitly: with no previous scene installed,
                // `fail_scene` below performs no trim for this drop.
                release_free_memory();
            }
            // Clear the dropped scene's UI diagnostics like the
            // load-failure arm below — including a same-wallpaper
            // replacement (`dropped == new`): the blocked scene is
            // dropped by `fail_scene` and no new scene will replace its
            // list, so gating on a different wallpaper stranded the
            // stale diagnostics forever.
            if let Some(dropped_id) = dropped_wallpaper_id.clone() {
                self.diag_clear = Some(dropped_id);
            }
            self.fail_scene(device, rt, SCENE_BLOCKED_MESSAGE.into());
            return;
        }
        match loaded {
            Ok(mut state) => {
                // Property changes that arrived while this scene was loading were not
                // delivered to it (the render-event pass only reaches loaded scenes), and
                // the worker loaded the descriptor snapshot from submit time. The host
                // descriptor carries every merged change, so replay it onto the fresh scene
                // when it moved on since submit.
                if let Some(ActiveRuntime::Scene(fresh)) = rt.map(|r| &r.active) {
                    if fresh.user_properties_json != desc.user_properties_json {
                        state.apply_properties(device, queue, &fresh.user_properties_json);
                        // Recheck currency/blocked after the replay,
                        // before recording it or swapping the scene in:
                        // the replay runs scripts and GPU reloads long
                        // enough for a newer apply to supersede this
                        // generation, and for its own faults to block
                        // this scene. Installing either would show a
                        // superseded/blocked scene and announce it
                        // loaded (mirrors the post-GPU rechecks above).
                        // On supersede the previous scene stays
                        // installed; on blocked it fails like the
                        // post-GPU blocked arm.
                        if !photo_done_is_current(
                            host.photo_done_host_generation(&self.monitor_id),
                            done_generation,
                        ) {
                            drop(state);
                            release_free_memory();
                            return;
                        }
                        if scene_blocked(&desc) {
                            drop(state);
                            release_free_memory();
                            if let Some(dropped_id) = dropped_wallpaper_id.clone() {
                                self.diag_clear = Some(dropped_id);
                            }
                            self.fail_scene(device, rt, SCENE_BLOCKED_MESSAGE.into());
                            return;
                        }
                        // Record this pass's replay (like the keep-path
                        // full apply in `sync_content`): the flush loop
                        // must not re-apply a drained delta repeating any of
                        // these (key, value) pairs a second time this pass.
                        self.pass_applied_properties
                            .extend(property_pairs(&fresh.user_properties_json));
                        // Keep the installed descriptor in sync with what
                        // was just replayed (mirror the keep path's
                        // `scene.desc = desc`): a stale copy would make the
                        // next sync re-apply the full merged properties
                        // (duplicate application + GPU reload).
                        state.desc.user_properties_json = fresh.user_properties_json.clone();
                    }
                }
                // Success path clears the dropped scene's diagnostics too
                // (previously only the failure arm did): when the dropped
                // wallpaper differs from the new scene's, its UI list would
                // otherwise stay stale forever — the new scene's own first
                // emission only replaces its own wallpaper's list.
                if let Some(dropped_id) = dropped_wallpaper_id.clone() {
                    if dropped_id != state.wallpaper_id {
                        self.diag_clear = Some(dropped_id);
                    }
                }
                // Swap `Content` only now, after the post-stage currency
                // and blocked rechecks above passed: this drops the
                // previous scene that stayed installed through the GPU
                // stage.
                self.content = Content::Scene(Box::new(state));
                // The scene renders directly (no photo transition into it):
                // drop the previous frame's layers and any transition into
                // them now that the install supersedes them (kept through
                // the load window for repaint, see the Scene arm in
                // `sync_content`).
                self.from = None;
                self.to = None;
                self.transition_started = None;
                // Record the canvas this scene was laid out at: the keep
                // decision in `sync_content` keys on it, separately from
                // the submit-time synced span record.
                self.installed_scene_size = Some(installed_size);
                // A successful install for the current generation (checked
                // above) clears an earlier failure flag — e.g. the outgoing
                // scene fault-blocked via `fail_scene` after this load was
                // submitted: the keep path in `sync_content` never clears
                // it, and the `!load_failed` loaded gate would otherwise
                // strand this healthy wallpaper forever. The same-pass
                // `fail_scene` error is superseded too: its `pending_error`
                // (queued earlier this pass, before `sync_content`/
                // `finish_scene`) would otherwise drain after this
                // install's `loaded` emission and show the error card for
                // the healthy scene just installed, so clear it here.
                self.load_failed = false;
                self.pending_error = None;
                // Installed: any paced scene-load retry chain is done
                // (mirrors `finish_photo`'s reset on successful install).
                self.scene_retry_at = None;
                self.scene_retry_attempt = 0;
                // The swap above dropped the previous scene: poll so wgpu
                // destroys its textures before the heap trim (the poll the
                // pre-stage clear used to do, now at install).
                if dropped_wallpaper_id.is_some() {
                    release_gpu_and_heap(device);
                } else {
                    release_free_memory();
                }
                tracing::debug!(
                    "scene {}: render thread busy {:?} for this switch",
                    desc.scene_file,
                    stage_started.elapsed()
                );
            }
            Err(err) => {
                tracing::warn!("scene {} failed to load: {err}", desc.scene_file);
                // A black surface instead of a stale frame. The dropped old
                // scene's diagnostics must clear (no new scene will replace
                // them on this monitor).
                if let Some(wallpaper_id) = dropped_wallpaper_id.clone() {
                    self.diag_clear = Some(wallpaper_id);
                }
                self.content = Content::None;
                self.installed_scene_size = None;
                // Drop the pre-load frame's transition layers too (the
                // kept-through-load `from`/`to`, cleared on the success
                // install above): on failure they must not resurrect as
                // the next photo's transition source, and their cached
                // bind groups must not outlive the dropped textures.
                self.from = None;
                self.to = None;
                self.transition_started = None;
                self.compositor.invalidate_caches();
                // The dropped old scene's GPU textures (and heap) need the
                // same poll+trim the success install performs (`fail_scene`
                // does this too): without it the freed pages stay counted
                // against the process until some later switch.
                if dropped_wallpaper_id.is_some() {
                    release_gpu_and_heap(device);
                } else {
                    release_free_memory();
                }
                self.load_failed = true;
                // Only the first failure of a load chain emits: the paced
                // retries below re-attempt the same generation, and
                // re-emitting the error card on every backoff retry would
                // spam `wallpaper://error` for a failure already shown
                // (same rule as `finish_photo`). The counter resets on
                // success above and on a genuinely new generation (see
                // `sync_content`), so each generation's first failure
                // emits exactly once.
                if self.scene_retry_attempt == 0 {
                    self.pending_error = Some(WallpaperErrorPayload {
                        monitor_id: self.monitor_id.clone(),
                        wallpaper_id: rt.and_then(|r| r.wallpaper_id.clone()),
                        message: format!("Scene failed to load: {err}"),
                    });
                }
                // Arm the paced reload retry with exponential backoff (2 s
                // doubling to the 30 s cap, like the photo retry): the
                // render loop forgets the synced generation when it comes
                // due so `sync_content` re-submits this load, so a
                // transient failure (unreadable file moment, worker panic
                // turned `Err` above) recovers without a manual reapply
                // instead of stranding the generation failed forever,
                // while a permanently broken scene backs off instead of
                // reloading every 2 s. Generation currency was rechecked
                // above (host generation at entry and again after the GPU
                // stage, synced generation, await), so this arms only for the load the
                // host still wants; the due-time forget in the render
                // loop rechecks again before resubmitting.
                let delay = photo_retry_delay(self.scene_retry_attempt);
                self.scene_retry_attempt = self.scene_retry_attempt.saturating_add(1);
                self.scene_retry_at = Some(Instant::now() + delay);
            }
        }
    }

    /// Uploads a decoded photo delivered by the worker. A result for a generation that has been
    /// replaced since is dropped.
    fn finish_photo(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        done: PhotoDone,
        host_generation: Option<u64>,
    ) {
        // Host-side currency first (see `photo_done_is_current`): a decode
        // superseded by a newer host generation — which the renderer has
        // not synced yet, so its own generation check below still passes —
        // must neither install nor, on failure, arm the paced retry /
        // emit the error card for a generation that no longer exists. The
        // await stays standing for the superseding sync pass to clear.
        if !photo_done_is_current(host_generation, done.generation) {
            return;
        }
        if self.generation != Some(done.generation) || self.awaiting_photo != Some(done.generation)
        {
            return;
        }
        // Cap-keyed acceptance, like `finish_scene`'s size check: a decode
        // in flight across a resize rebuild finishes against the
        // correctly-sized resubmit's generation/await markers. Installing
        // it would clear the await at the pre-resize cap (blurry after a
        // grow, oversized after a shrink) and discard the resubmit.
        // Discard it and keep the await for the resubmit.
        if self
            .awaiting_photo_cap
            .is_some_and(|cap| cap != done.max_display)
        {
            return;
        }
        self.awaiting_photo = None;
        self.awaiting_photo_cap = None;
        let image = match done.result {
            Ok(image) => image,
            Err(err) => {
                tracing::warn!("{err}");
                // Lets the outgoing Web/Video window go instead of covering the desktop.
                self.load_failed = true;
                // Surface the failure like a scene failure (see
                // `fail_scene`): the generation check at the top of this
                // function already proved this decode belongs to the
                // current generation, so the payload is keyed to it.
                // Only the first failure of a decode chain emits: the
                // paced retries below re-attempt the same generation, and
                // re-emitting the error card on every backoff retry would
                // spam `wallpaper://error` for a failure already shown.
                // The counter resets on success and on a genuinely new
                // generation (see `sync_content`), so each generation's
                // first failure emits exactly once.
                if self.photo_retry_attempt == 0 {
                    self.pending_error = Some(WallpaperErrorPayload {
                        monitor_id: self.monitor_id.clone(),
                        wallpaper_id: done.wallpaper_id.clone(),
                        message: format!(
                            "{} failed to load: {err}",
                            if done.preview {
                                "Webview preview"
                            } else {
                                "Photo"
                            }
                        ),
                    });
                }
                // Arm the paced decode retry with exponential backoff (2 s
                // doubling to the 30 s cap, like the partial-rebuild and
                // supervisor schedules): the sync pass forgets the synced
                // generation when it comes due so `sync_content` re-submits
                // this decode (a transient read/decode failure must not
                // strand the generation failed forever), while a permanently
                // corrupt photo backs off instead of re-decoding and warning
                // every 2 s forever. The counter resets on success below.
                let delay = photo_retry_delay(self.photo_retry_attempt);
                self.photo_retry_attempt = self.photo_retry_attempt.saturating_add(1);
                self.photo_retry_at = Some(Instant::now() + delay);
                return;
            }
        };
        // The decode succeeded, but the retry counter must NOT reset yet: an
        // upload rejection below is a failure of this same decode chain and
        // escalates from the current attempt (see the `None` arm). The reset
        // happens only once the texture is actually uploaded.
        let label = if done.preview {
            "webview_preview"
        } else {
            "photo"
        };
        let texture = match upload_rgba_texture(device, queue, &image, label) {
            Some(texture) => texture,
            None => {
                // Extent/pixel mismatch rejected by the uploader: treat like
                // a decode failure (paced retry) instead of panicking —
                // escalate from the *current* attempt (the counter was not
                // reset on decode success above) and emit the error card on
                // the chain's first failure, exactly like the decode-error
                // path above.
                tracing::warn!("photo texture upload rejected: extent/pixel mismatch");
                self.load_failed = true;
                if self.photo_retry_attempt == 0 {
                    self.pending_error = Some(WallpaperErrorPayload {
                        monitor_id: self.monitor_id.clone(),
                        wallpaper_id: done.wallpaper_id.clone(),
                        message: format!(
                            "{} failed to load: texture upload rejected (extent/pixel mismatch)",
                            if done.preview {
                                "Webview preview"
                            } else {
                                "Photo"
                            }
                        ),
                    });
                }
                let delay = photo_retry_delay(self.photo_retry_attempt);
                self.photo_retry_attempt = self.photo_retry_attempt.saturating_add(1);
                self.photo_retry_at = Some(Instant::now() + delay);
                return;
            }
        };
        // Texture uploaded: this decode chain succeeded, so the failure
        // counter and any armed retry clear (see the decode-error path's
        // reset-on-success contract).
        self.photo_retry_at = None;
        self.photo_retry_attempt = 0;
        let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
        let layer = LayerTexture {
            _texture: texture,
            view,
            aspect: image.aspect(),
            id: next_view_id(),
        };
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
        // Successful install for the current generation (checked above):
        // clear an earlier failure flag (see `finish_scene`).
        self.load_failed = false;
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
        should_render: bool,
        sound_owner: bool,
        transition_secs: f32,
        geoms: &[MonitorGeometry],
        span: Option<SpanTransform>,
        cursor: &mut CursorPoller,
        overlay: Option<&truongpaper_renderer::OverlayText>,
    ) -> bool {
        // WindowServer can discard a drawable while hidden/asleep. Static photos must
        // repaint once on resume even though their compositor settings did not change.
        if should_render && !self.was_rendering {
            self.dirty = true;
        }
        self.was_rendering = should_render;
        // Recompute `stalled` every pass: it is only rewritten by `acquire`, and a monitor
        // that skips acquire while hidden/paused would otherwise keep a stale `true` and
        // hold the loop in its fast retry wait (50 ms full passes) indefinitely.
        self.stalled = false;
        let mut base = rt.map(|r| r.uniforms).unwrap_or_default();
        if let Some(span) = span {
            base.span_offset_x = span.offset[0];
            base.span_offset_y = span.offset[1];
            base.span_scale_x = span.scale[0];
            base.span_scale_y = span.scale[1];
        }
        let adjustments = rt
            .map(MonitorRuntime::effective_adjustments)
            .unwrap_or_default();
        if let Content::Scene(scene) = &mut self.content {
            scene.set_paused(!should_render);
            scene.set_sound_owner(sound_owner);
            scene.apply_adjustments(&adjustments);
            self.dirty |= self
                .last_uniforms
                .as_ref()
                .is_none_or(|u| !same_uniforms(u, &base));
        }
        // The caption (its clock above all) keeps up while paused: a change redraws the still.
        if matches!(self.content, Content::Photo) && self.overlay_text.as_ref() != overlay {
            self.overlay_text = overlay.cloned();
            self.dirty = true;
        } else if !matches!(self.content, Content::Photo) && self.overlay_text.is_some() {
            // Content switched away from Photo: drop the stale caption so returning to a
            // photo with the same text still refreshes (and scenes never draw it).
            self.overlay_text = None;
            self.dirty = true;
        }
        // Paused photo/preview: the same uniforms-change dirty the scene branch
        // above sets, but on the frame uniforms this pass would draw. The
        // paused early return below precedes the photo branch's own check, so
        // without this a brightness/fit/zoom edit on a paused still (or a
        // paused webview preview) would never repaint until resume.
        if matches!(self.content, Content::Photo | Content::WebviewPreview) {
            if let Some(to) = &self.to {
                let progress = match (should_render, self.transition_started) {
                    (true, Some(t)) => transition_progress(
                        t.elapsed().as_secs_f32(),
                        clamp_transition_duration(transition_secs),
                    ),
                    _ => 1.0,
                };
                let monitor_aspect = span.map_or_else(|| self.monitor_aspect(), |s| s.aspect);
                let from_aspect = self.from.as_ref().map_or(to.aspect, |f| f.aspect);
                let uniforms = frame_uniforms(
                    &base,
                    progress,
                    monitor_aspect,
                    from_aspect,
                    to.aspect,
                    self.started.elapsed().as_secs_f32(),
                );
                self.dirty |= self
                    .last_uniforms
                    .as_ref()
                    .is_none_or(|u| !same_uniforms(u, &uniforms));
            }
        }
        let needs_still = self.dirty
            && !matches!(self.content, Content::None)
            && !crate::power::rendering_suspended();
        if !should_render && !needs_still {
            // A new source or a revealed desktop still needs a frame while paused.
            return false;
        }
        let time = self.started.elapsed().as_secs_f32();
        let monitor_aspect = span.map_or_else(|| self.monitor_aspect(), |s| s.aspect);
        if matches!(self.content, Content::Scene(_)) {
            self.render_scene(device, queue, &base, monitor_aspect, geoms, cursor);
            return should_render;
        }
        if matches!(self.content, Content::None) {
            // Clear when nothing is in flight either (`awaiting_photo`
            // none): a load in flight (preview/scene decode submitted)
            // keeps the previous frame on screen until it lands, but a
            // synced-empty generation — no host runtime, a failed load,
            // or a vanished preview label whose awaits were dropped in
            // `sync_content` — has no coming frame to preserve for, so
            // its cleared surface must present even though the host
            // still names the vanished preview and `load_failed` was
            // reset. (`present_clear` consumes `dirty`, so this fires
            // once per drop, not every pass.)
            if self.dirty
                && (self.load_failed
                    || self.awaiting_photo.is_none()
                    || rt.is_none_or(|r| r.active == ActiveRuntime::None))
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
        // Blur-Dissolve samples the blurred textures in any fit mode, not just FitBlur.
        let blur = truongpaper_renderer::uniforms_need_blur(uniforms);
        // The backdrop is blurred once per source texture; without a transition source
        // (`from` is `to`) one blur serves both slots.
        let shared_blur = self.from.is_none();
        if blur {
            self.compositor.precompute_kawase_blur_keyed(
                device,
                &mut encoder,
                &to.view,
                true,
                to.id,
            );
            if !shared_blur {
                self.compositor.precompute_kawase_blur_keyed(
                    device,
                    &mut encoder,
                    from_view,
                    false,
                    from_id,
                );
            }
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

    fn render_scene(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        base: &CompositorUniforms,
        monitor_aspect: f32,
        geoms: &[MonitorGeometry],
        cursor: &mut CursorPoller,
    ) {
        let time = self.started.elapsed().as_secs_f32();
        let Some(frame) = self.acquire(device) else {
            return;
        };
        let Content::Scene(scene) = &mut self.content else {
            return;
        };
        let view = frame
            .texture
            .create_view(&wgpu::TextureViewDescriptor::default());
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
            let sample = cursor
                .poll(geoms, &self.monitor_id)
                .and_then(|sample| scene_cursor_sample(sample, &uniforms));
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
            // Advance sound layers (loop/random/single sequencing between files) once per
            // stepped frame; paused scenes skip this block, matching their frozen runtime.
            if let Some(sounds) = &mut scene.sounds {
                sounds.tick();
            }
            for v in &mut scene.videos {
                if let Some(frame) = v.source.latest_frame() {
                    scene.renderer.upload_video_frame(queue, &v.path, &frame);
                    // Hand the uploaded buffer back so the source's pool
                    // rotation engages instead of allocating a fresh buffer
                    // every frame (both platform sources reuse it).
                    v.source.recycle_frame(frame);
                }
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
                    // None: the renderer falls back to the system local
                    // timezone for g_Daytime (chrono::Local).
                    local_offset_secs: None,
                },
            );
            scene.has_frame = true;
            scene.content_serial = next_view_id();
        }
        // `from` and `to` are the same scene texture: blur it once, and only when the scene
        // actually drew new pixels this frame. Blur-Dissolve needs the blur in any fit mode.
        if truongpaper_renderer::uniforms_need_blur(&uniforms) {
            self.compositor.precompute_kawase_blur_keyed(
                device,
                &mut encoder,
                &scene.sample_view,
                true,
                scene.content_serial,
            );
        }
        self.compositor.render_frame_keyed(
            device,
            queue,
            &mut encoder,
            (&scene.sample_view, scene.view_id),
            (&scene.sample_view, scene.view_id),
            true,
            &view,
            &uniforms,
        );
        queue.submit(Some(encoder.finish()));
        frame.present();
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

/// GPU stage of a scene load on the render thread: SceneRenderer resources, an offscreen
/// target, scene sounds and embedded videos. The CPU stage ran on the scene load worker.
fn finish_scene_gpu(
    device: &wgpu::Device,
    queue: &wgpu::Queue,
    cpu: SceneCpu,
    desc: &SceneDescriptor,
    rt: Option<&MonitorRuntime>,
) -> anyhow::Result<SceneState> {
    let stage_started = std::time::Instant::now();
    let SceneCpu {
        vfs,
        mut runtime,
        textures,
    } = cpu;
    let scene_size = runtime.graph().scene_size;
    // Device limit + pixel budget (see `scene_target_extent`): a per-side
    // clamp alone could exceed a low-limit device or the target budget.
    let (w, h) = scene_target_extent(
        scene_size.x,
        scene_size.y,
        device.limits().max_texture_dimension_2d,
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
    // Hand the renderer the already-clamped extent (not the raw scene
    // size): `SceneRenderer::new` clamps again internally, which is
    // idempotent on a fitted size, and the host target above and the
    // renderer's own targets then agree exactly.
    let mut clamped_size = scene_size;
    clamped_size.x = w as f32;
    clamped_size.y = h as f32;
    let mut renderer =
        SceneRenderer::new(device, queue, wgpu::TextureFormat::Rgba8Unorm, clamped_size);
    let load_started = std::time::Instant::now();
    let load_warnings = renderer.load_with_decoded(device, queue, &vfs, runtime.graph(), textures);
    let load_time = load_started.elapsed();
    // Skipped effect passes and shader fallbacks join the scene report.
    runtime.add_diagnostics(renderer.diagnostics());
    for warning in &load_warnings {
        tracing::debug!("scene {}: {warning}", desc.scene_file);
    }
    let adjustments = rt
        .map(MonitorRuntime::effective_adjustments)
        .unwrap_or_default();
    let videos_started = std::time::Instant::now();
    let videos = open_embedded_videos(&renderer, &vfs, desc, &adjustments);
    tracing::debug!(
        "scene {}: render-thread stage {:?} (renderer load {:?}, videos {:?})",
        desc.scene_file,
        stage_started.elapsed(),
        load_time,
        videos_started.elapsed()
    );
    let loaded_epoch = runtime.graph().render_epoch();
    let loaded_effect_epoch = runtime.effect_render_epoch();
    let mut state = SceneState {
        loaded_epoch,
        loaded_effect_epoch,
        last_reload: None,
        reload_pending: false,
        wallpaper_id: rt.and_then(|r| r.wallpaper_id.clone()),
        desc: desc.clone(),
        runtime,
        renderer,
        vfs,
        _target: target,
        render_view,
        sample_view,
        view_id: next_view_id(),
        content_serial: next_view_id(),
        aspect: w as f32 / h as f32,
        sounds: None,
        sound_owner: false,
        sound_unavailable: false,
        sound_unavailable_at: None,
        sound_volume: None,
        sound_plans: Vec::new(),
        sound_dirty: false,
        sound_vis_snapshot: Vec::new(),
        videos,
        video_settings: None,
        video_settings_unapplied: false,
        video_paused: None,
        video_dispatch_deferred: false,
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
        .stack_size(SCRIPT_STACK_SIZE)
        .spawn(move || render_main(app, host, settings));
    if let Err(err) = spawned {
        tracing::error!("failed to start the desktop render thread: {err}");
    }
}

struct Gpu {
    adapter: wgpu::Adapter,
    /// `Arc` so [`PollOnDrop`] can hold its own handle and poll during unwinding
    /// (this wgpu version's `Device` is not `Clone`).
    device: Arc<wgpu::Device>,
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
    match pollster::block_on(adapter.request_device(
        &wgpu::DeviceDescriptor {
            label: Some("truongpaper-desktop"),
            required_features: wgpu::Features::empty(),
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
                device: Arc::new(device),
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
    /// The wgpu device was lost; everything must be recreated.
    DeviceLost,
    /// The GPU setting changed; rebuild at once on the newly chosen adapter.
    GpuChanged,
}

/// Polls the device on drop. Declared in `run_renderer` after `monitors` (so reverse
/// drop order polls *before* the monitors/surfaces drop): a panic unwinding through the
/// renderer then still waits for queued work and presents before its surfaces and device
/// are dropped — and before the supervisor tears the platform windows down — instead of
/// destroying swapchains with work in flight (the NVIDIA Vulkan shutdown crash).
struct PollOnDrop(Arc<wgpu::Device>);

impl Drop for PollOnDrop {
    fn drop(&mut self) {
        let _ = self.0.poll(wgpu::Maintain::Wait);
    }
}

/// Sleeps `total` in short slices, returning early on shutdown, on a
/// platform display change, or on a renderer-restart request (a GPU-setting
/// change must rebuild promptly, not wait out the rest of a ≤30 s backoff).
/// The display-change poll is the same signal the render loop consumes each
/// iteration (`DesktopSurfaces::take_changed`): the supervisor owns the
/// surfaces handle between runs, and a change consumed here is honored by
/// the fresh `run_renderer` the wake leads straight into — while sleeping
/// through a display attach for the rest of a 30 s backoff (zero-display
/// launch) left the desktop blank long after a display appeared. Polling
/// also drives the Windows watcher supervision inside `take_changed` during
/// the backoff. The restart poll consumes the flag the same way the display
/// poll consumes its change: the fresh `run_renderer` it wakes straight
/// into already builds on the newly chosen adapter (and discards any
/// request still pending at its setup).
///
/// Consuming the change here must also invalidate the shared monitor-list
/// cache: the fresh `run_renderer` re-queries geometries through
/// `live_monitors_cached`, whose 5 s TTL would otherwise serve the
/// pre-change list (up to a blank retry cycle past the wake) — the cache
/// is only invalidated by the render loop's own `take_changed`, and this
/// consume bypasses that path.
///
/// Returns `true` when a display change was consumed during the sleep. The
/// caller must not gate its announcement on this alone, though: it announces
/// the post-sleep geometries against the *last announced* set regardless of
/// who consumed the flag, because a dying run may already have consumed (or
/// deferred) the change before the sleep started, and a fresh pre-sleep
/// query may already observe a change this sleep then consumes — both read
/// as "nothing new" against any fresh baseline, while the last-announced
/// set (updated only on emit) still differs. The fresh `run_renderer`
/// baselines on the *new* geometries either way, so its own change
/// detection would never emit for such a change.
fn sleep_unless_shutdown(
    host: &WallpaperHost,
    desktop: &mut platform::DesktopSurfaces,
    total: Duration,
) -> bool {
    let end = Instant::now() + total;
    while !host.is_shutting_down() {
        if desktop.take_changed() {
            invalidate_live_monitors();
            return true;
        }
        if host.take_renderer_restart() {
            return false;
        }
        let Some(left) = end.checked_duration_since(Instant::now()) else {
            return false;
        };
        std::thread::sleep(left.min(Duration::from_millis(100)));
    }
    false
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
    while !host.is_shutting_down() {
        let started = Instant::now();
        // A fresh instance per run: reusing a Vulkan instance after its device on another GPU
        // was destroyed crashed in the NVIDIA driver when switching GPUs.
        // `WGPU_BACKEND=dx12|vulkan|metal` forces a backend for testing.
        let instance = Arc::new(wgpu::Instance::new(wgpu::InstanceDescriptor {
            backends: wgpu::util::backend_bits_from_env().unwrap_or_default(),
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
            Ok(RunEnd::SetupFailed) => tracing::warn!("desktop renderer setup failed"),
            Ok(RunEnd::DeviceLost) => tracing::warn!("wgpu device lost; recreating the renderer"),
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
                // The unwind dropped every monitor without the teardown
                // clears above: emit them from the host snapshot (live
                // scenes by wallpaper id) so the UI does not keep the dead
                // scenes' messages until the restarted renderer reloads.
                // The renderer-live snapshot adds what the host snapshot
                // cannot see: the previous scene still drawn by the
                // renderer (host active already moved on) and each
                // monitor's pending diag_clear queue. Deduped per
                // (monitor, wallpaper) — both sources can name the same
                // live scene.
                let mut clears: Vec<(String, Option<String>)> = Vec::new();
                let mut push_clear = |monitor_id: String, wallpaper_id: Option<String>| {
                    if !clears.contains(&(monitor_id.clone(), wallpaper_id.clone())) {
                        clears.push((monitor_id, wallpaper_id));
                    }
                };
                for (monitor_id, rt) in host.monitors_snapshot() {
                    if rt.active.is_scene() {
                        if let Some(wallpaper_id) = &rt.wallpaper_id {
                            push_clear(monitor_id, Some(wallpaper_id.clone()));
                        }
                    }
                }
                for (monitor_id, pending_clear, live_scene) in
                    std::mem::take(&mut *RENDERER_DIAG_SNAPSHOT.lock())
                {
                    if let Some(wallpaper_id) = pending_clear {
                        push_clear(monitor_id.clone(), wallpaper_id);
                    }
                    if let Some(wallpaper_id) = live_scene {
                        push_clear(monitor_id, Some(wallpaper_id));
                    }
                }
                for (monitor_id, wallpaper_id) in clears {
                    emit_json(
                        &app,
                        EVENT_WALLPAPER_DIAGNOSTICS,
                        WallpaperDiagnosticsPayload {
                            monitor_id,
                            wallpaper_id,
                            messages: Vec::new(),
                        },
                    );
                }
            }
        }
        if started.elapsed() >= MAX_BACKOFF {
            backoff = INITIAL_BACKOFF;
        }
        tracing::info!("retrying the desktop renderer in {backoff:?}");
        // Whether the sleep itself consumed a fresh flag must not gate the
        // announcement: a dying run may already have consumed (or, on a
        // refresh-only pass, deferred) the change before the sleep started,
        // so the sleep sees nothing new — and a fresh pre-sleep query may
        // already observe a change the sleep then consumes. Either way the
        // fresh `run_renderer` baselines on the new geometries and its own
        // detection would never emit `EVENT_MONITORS_CHANGED` (nor
        // re-restore appeared/vanished displays). Diffing the post-sleep
        // geometries against the last *announced* set instead (updated only
        // on emit) announces both cases, and a consumed notification that
        // changed no geometry still emits nothing. The sleep/the dying run
        // already invalidated the shared monitor cache on consuming a
        // change, so this query is the new set when one was consumed.
        let _display_changed = sleep_unless_shutdown(&host, &mut desktop, backoff);
        if !host.is_shutting_down() {
            let next_geoms = monitor_geometries(&app);
            announce_monitors_changed(&app, &next_geoms);
        }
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
    // Clear the fault ledger's current scene at entry, not only at the loop
    // top: a panic during setup below (before the first iteration) must not
    // be blamed on the previous run's last scene by the supervisor's
    // `note_panic`, blocking an innocent scene for the block window.
    with_faults(|l| l.set_current(None));
    // Pin the photos cache root for EXIF-caption confinement from the state's
    // real app-data dir (first pin wins; the preview server pins the same root).
    {
        use tauri::Manager as _;
        if let Some(state) = app.try_state::<crate::state::AppState>() {
            crate::photo_caption::pin_photos_root(&crate::data_dir::photos_root(
                &state.app_data_dir,
            ));
        }
    }
    let mut geoms = monitor_geometries(app);
    // Announce any geometry change a previous run consumed/deferred but died
    // before announcing, diffed against the last *announced* set (seeded
    // silently on the very first run): this run baselines on `geoms`, so its
    // own detection would never emit for a pre-entry change. This also
    // covers supervisor restarts that skip the backoff sleep entirely
    // (GPU change), where the post-sleep announcement never runs.
    announce_monitors_changed(app, &geoms);
    let mut geoms_at = Instant::now();
    // Actual primary-display refresh rate for the `display_native` fps cap (refreshed with the
    // geometry; `None` falls back to `DEFAULT_FPS`).
    let mut refresh_hz = platform::DesktopSurfaces::primary_refresh_hz(app, &geoms);
    // Only geometries whose surface was *successfully* created are recorded here (set from
    // the monitors that came up below): preset from `geoms`, a display whose first creation
    // failed looked identical to the target set and was never retried.
    let mut surface_geoms: Vec<MonitorGeometry>;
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
        return RunEnd::SetupFailed;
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
                flag.store(true, Ordering::Release);
            }
        });
    }
    // Present-mode class follows the TARGET display count, not the subset
    // that came up: a 1-of-2 partial survivor must carry the class its
    // target set implies, or a later partial-retry keep would retain a
    // surface in the wrong class (see the keep decision in the loop below).
    let multi_display = geoms.len() > 1;
    let mut monitors: Vec<MonitorRenderer> = Vec::new();
    for target in targets.drain(..) {
        let monitor_id = target.monitor_id.clone();
        match MonitorRenderer::new(&gpu.adapter, &gpu.device, target, multi_display) {
            Some(renderer) => monitors.push(renderer),
            // The surface is already dropped; take its desktop window with it.
            None => desktop.teardown_monitor(app, &monitor_id),
        }
    }
    if monitors.is_empty() {
        drop(monitors);
        return RunEnd::SetupFailed;
    }
    // Polls the device when this scope is left by unwinding. Declared *after* `monitors`
    // so reverse-declaration drop order runs the poll while the surfaces are still alive:
    // surfaces never die with work still in flight, and the supervisor's window teardown
    // only runs after the poll.
    let _poll_on_drop = PollOnDrop(gpu.device.clone());
    // Record only the geometries that actually came up; a display missing here differs
    // from the next refresh's target set and is retried by the rebuild below.
    surface_geoms = geoms
        .iter()
        .filter(|g| monitors.iter().any(|m| m.monitor_id == g.id))
        .cloned()
        .collect();
    // Partial initial setup: `geoms_at` still marks `run_renderer` entry (before the
    // potentially slow first creation); reset it at the subset record so the periodic
    // refresh does not fire every iteration until the partial-retry schedule (below)
    // brings the missing displays up.
    if surface_geoms.len() < geoms.len() {
        geoms_at = Instant::now();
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
        // Poll explicitly before clearing: dropping the surfaces first would
        // run `_poll_on_drop` only afterwards, with the surfaces already dead.
        let _ = gpu.device.poll(wgpu::Maintain::Wait);
        monitors.clear();
        return RunEnd::SetupFailed;
    };
    let Some(scene_worker) = SceneLoadWorker::spawn(Arc::clone(host)) else {
        tracing::error!("could not start the scene load worker");
        let _ = gpu.device.poll(wgpu::Maintain::Wait);
        monitors.clear();
        return RunEnd::SetupFailed;
    };
    // Prime the connected-monitor set for *every* target monitor before the
    // first frame/apply: `retain_monitors` otherwise runs only on a later
    // hotplug rebuild, so until then `connected_monitors` is empty and
    // span routing, stash materialization and aggregate queries
    // (`audio_demand`) pair installed entries with a set that excludes
    // entry-less displays — and a missing span source is indistinguishable
    // from a connected-but-entry-less one. The full target set (not the
    // `surface_geoms` subset that came up) is the connected set: a display
    // whose surface failed is still connected.
    if !geoms.is_empty() {
        let ids: Vec<String> = geoms.iter().map(|g| g.id.clone()).collect();
        host.retain_monitors(&ids);
        scene_worker.retain_monitors(&ids);
    }
    let mut last_epoch = u64::MAX;
    let mut was_idle = false;
    let mut last_suspended = false;
    let mut last_span = false;
    let mut last_clock_minute: Option<i64> = None;
    let mut next_frame_at = Instant::now();
    let mut span_notified: HashSet<(String, u64)> = HashSet::new();
    // Last generation each display itself presented (for `wallpaper://loaded`): the host
    // dedupes by the *span source's* generation, so spanned displays need their own record
    // or only the first of them would ever emit.
    let mut presented_per_display: HashMap<String, u64> = HashMap::new();
    // Partial initial setup (some displays' surfaces failed to come up) retries on the
    // same backoff schedule as a partial rebuild below, instead of waiting out a full
    // geometry-refresh interval from launch.
    let mut partial_retry_at: Option<Instant> = (!geoms.is_empty()
        && surface_geoms.len() < geoms.len())
    .then(|| Instant::now() + PARTIAL_RETRY_INITIAL);
    let mut partial_retry_delay = PARTIAL_RETRY_INITIAL;

    let end = loop {
        with_faults(|l| l.set_current(None));
        if host.is_shutting_down() {
            break RunEnd::Shutdown;
        }
        // wgpu delivers device loss only during poll/submit/acquire: an
        // idle/clean loop that never polls starves the lost callback and
        // never recreates the device. A non-blocking Poll each pass (the
        // idle waits already bound the frequency) lets it fire here.
        let _ = gpu.device.poll(wgpu::Maintain::Poll);
        if device_lost.load(Ordering::Acquire) {
            break RunEnd::DeviceLost;
        }
        if host.take_renderer_restart() {
            break RunEnd::GpuChanged;
        }
        desktop.pump();
        let mut platform_event = false;
        // Geometry to consider rebuilding for: a platform display event, or the periodic
        // safety-net refresh finding a change the event path missed. Both go through the
        // same rebuild below; a refresh that only swaps rects under live surfaces (the old
        // behavior) left added displays black and removed ones drawing to dead surfaces.
        let mut pending_geoms: Option<Vec<MonitorGeometry>> = None;
        // A periodic refresh landing while a partial retry is still backing
        // off only *records* the queried geoms: it must not preempt the
        // backoff by recreating the missing displays early (the subset
        // comparison would otherwise always differ and rebuild now).
        let mut refresh_only = false;
        if desktop.take_changed() {
            platform_event = true;
            invalidate_live_monitors();
            pending_geoms = Some(monitor_geometries(app));
        } else if geoms_at.elapsed() >= GEOMETRY_REFRESH
            || partial_retry_at.is_some_and(|at| Instant::now() >= at)
        {
            refresh_only = partial_retry_at.is_some_and(|at| Instant::now() < at);
            invalidate_live_monitors();
            pending_geoms = Some(monitor_geometries(app));
        }
        if let Some(next) = pending_geoms {
            // Windows must rebuild on Explorer restart (or lost windows) even when geometry is
            // unchanged. Other notifications (a fullscreen game changing display mode on
            // Alt+Tab, work area updates) must not tear down live windows: that showed the
            // system wallpaper for a moment.
            // Short-circuits on a refresh-only pass: the rebuild-required
            // flag must not be consumed by a pass that only records geoms.
            let rebuild_all = !refresh_only && desktop.take_rebuild_required();
            // Present-mode class change between the previous *target* set and the
            // new one (e.g. shrinking 2 -> 1 where the sole survivor's surface
            // already equals the target because the removed display never came
            // up): the target-only branch below would clear the partial retry and
            // keep the survivor's multi-display present mode (`Mailbox` /
            // `Immediate`) forever on a single display — force the rebuild path,
            // which recreates it in the correct (`Fifo`) mode.
            // Shrinking to empty is also a class change (1 -> 0 stays in the
            // not->1 class above): force the rebuild path so the last display's
            // renderer/window are torn down below instead of the else-branch
            // recording the empty target over a stale live surface.
            let present_class_changed = !surface_geoms.is_empty()
                && ((geoms.len() > 1) != (next.len() > 1)
                    || (next.is_empty() && !geoms.is_empty()));
            if !refresh_only
                && (rebuild_all
                    || present_class_changed
                    || (next.is_empty() && !monitors.is_empty())
                    || surface_geometry_changed(&surface_geoms, &next))
            {
                platform_event = true;
                let diff = GeometryDiff::between(&surface_geoms, &next);
                // Did the *target* geometry change (vs the last target set), or is this a
                // retry of displays whose surface creation failed last time at unchanged
                // geometry? Only the former is a real hotplug: it emits `monitors://changed`
                // and re-restores appeared/vanished displays below. A partial retry keeps
                // the windows that did come up (per-monitor rebuild of just the missing
                // displays) instead of tearing everything down on every attempt.
                let geometry_differs = surface_geometry_changed(&geoms, &next)
                    || (next.is_empty() && !geoms.is_empty());
                let partial_retry =
                    !rebuild_all && !geometry_differs && surface_geoms.len() < next.len();
                // A partial retry keeps the displays that came up only on platforms
                // whose windows can actually survive (`KEEPS_UNCHANGED_WINDOWS`):
                // elsewhere keeping their renderers would point their surfaces at
                // windows the recreation just tore down. The keep must also not
                // bypass the added/removed full rebuild when the present mode
                // class changes with the display count (single-display `Fifo` vs
                // multi-display `Mailbox`/`Immediate`): a kept surface would keep
                // the old mode. The class is judged between the previous TARGET
                // set (`geoms`) and the new target set (`next`), never against
                // the surface subset (`surface_geoms`): a 1-of-2 partial
                // survivor is not single-vs-multi — it was created for the
                // target class (see the `multi_display` derivations at setup) —
                // and judging by the subset made every retry recreate the
                // working display, flashing the system wallpaper each time
                // instead of retrying only the missing one.
                let present_mode_class_unchanged =
                    !present_class_changed && (geoms.len() > 1) == (next.len() > 1);
                // The keep decision diffs the previous *target* set against
                // the new target set, not the surface subset (`diff`): a
                // display whose surface never came up is absent from
                // `surface_geoms`, so the subset diff misclassifies it as
                // newly added on any geometry change and `windows_to_keep`
                // tears down every window (full flash) despite the same
                // target count/class. In the target diff it is simply
                // changed/unchanged, and an unchanged survivor keeps its
                // window; the never-up display has no live renderer below
                // either way and is filtered out of `kept`.
                let target_diff = GeometryDiff::between(&geoms, &next);
                let keep = if present_class_changed {
                    // Recreate every surface in the new present-mode class (the
                    // survivor's content still carries over below when unchanged).
                    Vec::new()
                } else if partial_retry
                    && present_mode_class_unchanged
                    && platform::DesktopSurfaces::KEEPS_UNCHANGED_WINDOWS
                {
                    diff.unchanged.clone()
                } else {
                    windows_to_keep(
                        platform::DesktopSurfaces::KEEPS_UNCHANGED_WINDOWS,
                        rebuild_all,
                        &target_diff,
                    )
                };
                tracing::info!(
                    "display geometry changed (added {:?}, removed {:?}, changed {:?}, kept {:?}, full rebuild {rebuild_all}); recreating desktop surfaces",
                    diff.added,
                    diff.removed,
                    diff.changed,
                    keep
                );
                // Unchanged displays keep their loaded scene / photo; only their surface is new.
                // The announcement below diffs against the last *announced* set
                // (which tracks the last target set: entry seeding and every
                // emit update it together), not the success subset
                // (`surface_geoms`): a perpetually failing display is in both
                // announced and new sets, so it is not re-restored (scheduler
                // re-apply churn) on every retry.
                // Monitors known before this rebuild (target set, surface
                // subset, or live surfaces): an empty new geometry (the last
                // display removed) must still retain with the empty set
                // below, or the removed display's host runtime / worker
                // generation / connected set are never pruned.
                let monitors_previously_known =
                    !geoms.is_empty() || !surface_geoms.is_empty() || !monitors.is_empty();
                // Let queued work finish before any surface is dropped, as at shutdown:
                // destroying a swapchain with a present in flight is what the shutdown
                // poll protects against, and the drain/`into_carry` below drops surfaces.
                // (Polling after the drain, as before, waited on an already-destroyed
                // swapchain.)
                let _ = gpu.device.poll(wgpu::Maintain::Wait);
                let mut carried: HashMap<String, Carry> = HashMap::new();
                let mut kept: Vec<MonitorRenderer> = Vec::new();
                // Diagnostics clears for renderers this rebuild drops: they
                // never reach `take_diagnostics` again, so without queueing
                // them here their scene's UI list stays stale forever.
                let mut removed_diag_clears: Vec<(String, Option<String>)> = Vec::new();
                // Monitors whose queued clears are not emitted yet: their
                // panic-snapshot entries stay until the clears below
                // actually emit (pruning here dropped the pending clear
                // from the panic path before emission, so a panic between
                // the prune and the emit lost it for good).
                let mut removed_with_clears: Vec<String> = Vec::new();
                for m in monitors.drain(..) {
                    if keep.contains(&m.monitor_id) {
                        kept.push(m);
                    } else if diff.unchanged.contains(&m.monitor_id) {
                        carried.insert(m.monitor_id.clone(), m.into_carry());
                    } else {
                        // Both, independently: a monitor can hold a pending
                        // clear for the *previous* scene and a live scene
                        // whose own diagnostics are showing — dropping it
                        // must queue clears for both, not just the first an
                        // else-if chain sees.
                        let queued_before = removed_diag_clears.len();
                        if let Some(wallpaper_id) = m.diag_clear.clone() {
                            removed_diag_clears.push((m.monitor_id.clone(), wallpaper_id));
                        }
                        if let Content::Scene(scene) = &m.content {
                            removed_diag_clears
                                .push((m.monitor_id.clone(), scene.wallpaper_id.clone()));
                        }
                        if removed_diag_clears.len() > queued_before {
                            removed_with_clears.push(m.monitor_id.clone());
                        } else {
                            prune_renderer_diag_snapshot(&m.monitor_id);
                        }
                    }
                }
                // Only displays that still had a renderer keep their window.
                let keep: Vec<String> = kept.iter().map(|m| m.monitor_id.clone()).collect();
                geoms = next;
                // `geoms_at` (last *successful* geometry refresh) is only reset after the
                // recreation below covers every display: resetting it before creating made
                // a transient/partial failure look just-refreshed, delaying the retry by a
                // full refresh interval. `surface_geoms` likewise only records per-monitor
                // successes below, so a partial rebuild — even at unchanged geometry —
                // differs from the target set and is retried (on the backoff schedule).
                let targets = if keep.is_empty() {
                    desktop.teardown(app);
                    desktop.create(app, instance, &geoms)
                } else {
                    desktop.recreate_except(app, instance, &geoms, &keep)
                };
                // Target count (`geoms` is already `next` here), not the
                // recreated-plus-kept subset: same class rule as at setup.
                let multi_display = geoms.len() > 1;
                monitors = kept;
                for target in targets {
                    let monitor_id = target.monitor_id.clone();
                    match MonitorRenderer::new(&gpu.adapter, &gpu.device, target, multi_display) {
                        Some(mut m) => {
                            if let Some(carry) = carried.remove(&monitor_id) {
                                m.restore(carry);
                            }
                            monitors.push(m);
                        }
                        // The surface is already dropped; take its desktop window with it.
                        None => desktop.teardown_monitor(app, &monitor_id),
                    }
                }
                // Carried content whose surface recreation failed is dropped
                // with its Carry: queue its diagnostics clear the same way.
                for (monitor_id, carry) in carried {
                    let queued_before = removed_diag_clears.len();
                    if let Some(wallpaper_id) = carry.diag_clear.clone() {
                        removed_diag_clears.push((monitor_id.clone(), wallpaper_id));
                    }
                    if let Content::Scene(scene) = &carry.content {
                        removed_diag_clears.push((monitor_id.clone(), scene.wallpaper_id.clone()));
                    }
                    if removed_diag_clears.len() > queued_before {
                        removed_with_clears.push(monitor_id.clone());
                    } else {
                        prune_renderer_diag_snapshot(&monitor_id);
                    }
                }
                // Emit the rebuild-drain clears, suppressed only for a wallpaper
                // a surviving monitor still runs with non-empty *current*
                // diagnostics (its own list is authoritative, mirroring
                // `take_diagnostics`). A surviving copy whose current list is
                // empty owns no UI list: suppressing on mere survival
                // stranded the dropped scene's messages whenever that copy's
                // own stage had already passed its empty emission.
                if !removed_diag_clears.is_empty() {
                    let running_nonempty: std::collections::HashSet<String> = monitors
                        .iter()
                        .filter_map(|m| match &m.content {
                            Content::Scene(scene) if !scene.diagnostics_is_empty() => {
                                scene.wallpaper_id.clone()
                            }
                            _ => None,
                        })
                        .collect();
                    let mut emitted_monitors: std::collections::HashSet<String> =
                        std::collections::HashSet::new();
                    for (monitor_id, wallpaper_id) in removed_diag_clears {
                        let still_running_nonempty = wallpaper_id
                            .as_ref()
                            .is_some_and(|id| running_nonempty.contains(id));
                        if !still_running_nonempty {
                            emit_json(
                                app,
                                EVENT_WALLPAPER_DIAGNOSTICS,
                                WallpaperDiagnosticsPayload {
                                    monitor_id: monitor_id.clone(),
                                    wallpaper_id,
                                    messages: Vec::new(),
                                },
                            );
                            emitted_monitors.insert(monitor_id);
                        }
                    }
                    // Only now — the clears actually emitted — may the
                    // panic-snapshot entries go. Suppressed monitors keep
                    // theirs: the panic path is then the remaining emitter
                    // for their still-pending clear (and a surviving
                    // monitor's own snapshot supersedes it by key).
                    for monitor_id in &removed_with_clears {
                        if emitted_monitors.contains(monitor_id) {
                            prune_renderer_diag_snapshot(monitor_id);
                        }
                    }
                }
                refresh_hz = platform::DesktopSurfaces::primary_refresh_hz(app, &geoms);
                // The order the system lists displays in (kept windows would come first).
                monitors.sort_by_key(|m| {
                    geoms
                        .iter()
                        .position(|g| g.id == m.monitor_id)
                        .unwrap_or(usize::MAX)
                });
                let rebuilt_all = geoms
                    .iter()
                    .all(|g| monitors.iter().any(|m| m.monitor_id == g.id));
                // Record exactly the geometries that came up this time. On a partial
                // rebuild at unchanged geometry this *subset* (not the previous full set)
                // is what makes the next refresh see a difference and retry the missing
                // displays, even though `geoms` itself did not change.
                surface_geoms = geoms
                    .iter()
                    .filter(|g| monitors.iter().any(|m| m.monitor_id == g.id))
                    .cloned()
                    .collect();
                // New surfaces start visible: re-hide the ones carried over as hidden, or
                // they would paint over the system wallpaper until the visibility pass
                // (which only fires on a change) noticed.
                for m in &monitors {
                    if m.hidden {
                        desktop.set_visible(app, &m.monitor_id, false);
                    }
                }
                if rebuilt_all {
                    geoms_at = Instant::now();
                    partial_retry_at = None;
                    partial_retry_delay = PARTIAL_RETRY_INITIAL;
                } else {
                    // Reset the refresh clock at the subset record above: otherwise
                    // the periodic-refresh condition stays true forever after the
                    // first 15 s and every loop iteration retries immediately,
                    // ignoring the partial-retry backoff that owns the cadence here.
                    geoms_at = Instant::now();
                    tracing::warn!(
                        "desktop surfaces cover only {}/{} displays after recreation; \
                         retrying the missing displays in {partial_retry_delay:?}",
                        monitors.len(),
                        geoms.len()
                    );
                    // Retry the missing displays on a backoff (2 s doubling to 30 s),
                    // not a fixed fast loop against a display that may never come up.
                    partial_retry_at = Some(Instant::now() + partial_retry_delay);
                    partial_retry_delay = next_partial_retry_delay(partial_retry_delay);
                }
                if !geoms.is_empty() || monitors_previously_known {
                    let ids: Vec<String> = geoms.iter().map(|g| g.id.clone()).collect();
                    host.retain_monitors(&ids);
                    scene_worker.retain_monitors(&ids);
                }
                // Only a real geometry change is a monitors change for the frontend: a
                // partial-retry recreation at unchanged geometry must not flicker it.
                // The announcer notes the hotplug restores (displays that came
                // back or are new lost their runtime, so the scheduler must
                // re-apply their persisted source) and records the new set as
                // last-announced only on emit.
                if geometry_differs {
                    announce_monitors_changed(app, &geoms);
                }
                host.set_live_renderer_attached(!monitors.is_empty());
                crate::wallpaper_webview::reattach_all();
                #[cfg(target_os = "windows")]
                host.reattach_applications(&live_monitors_cached(app));
                // Explorer can still be starting after `TaskbarCreated`, so no desktop layer was
                // found. Let the supervisor retry with backoff instead of staying blank.
                if monitors.is_empty() && !geoms.is_empty() {
                    tracing::warn!("no desktop surfaces after a display change; retrying");
                    break RunEnd::SetupFailed;
                }
            } else {
                tracing::debug!("ignored display notification with unchanged geometry");
                // The live surfaces already match `next`, but the *target* set may
                // still have changed (a display that never came up was removed, or a
                // geometry-only change the surface subset already reflected): the
                // frontend, the scheduler and the host must still learn of it, or a
                // vanished display is never announced and never restored on replug.
                let target_restore_ids = hotplug_restore_ids(
                    &geoms.iter().map(|g| g.id.clone()).collect::<Vec<_>>(),
                    &next.iter().map(|g| g.id.clone()).collect::<Vec<_>>(),
                );
                let target_changed =
                    !target_restore_ids.is_empty() || surface_geometry_changed(&geoms, &next);
                // Known before `geoms` is overwritten with `next`: an empty
                // new target (the last display removed, its surface never
                // came up this session) must still retain with the empty
                // set below so its host runtime is pruned.
                let monitors_previously_known = !geoms.is_empty();
                // Refresh-only pass (partial retry still backing off): do
                // NOT overwrite the target geoms. Recording `next` here
                // without emitting its diff stranded the change — the
                // retry-due pass then compared against the already-updated
                // target set and the vanished/appeared display was never
                // announced or restored. Preserving the old target set lets
                // the retry-due pass re-query, recompute this diff, and emit
                // it then; the backoff due time stays intact below. The
                // last-announced set likewise stays at the old set here, so
                // if this run dies before the retry-due pass, the
                // supervisor/entry announcement still diffs against it.
                if !refresh_only {
                    geoms = next;
                }
                // The refresh clock still resets: the retry-due query is
                // driven by `partial_retry_at`, not this timer.
                geoms_at = Instant::now();
                if target_changed && !refresh_only {
                    // A target-only change (a display that never came up vanished,
                    // or appeared displays the surface subset already reflected)
                    // is still a platform event: without it the idle-pass skip
                    // below can step over the new target set entirely.
                    platform_event = true;
                    if !geoms.is_empty() || monitors_previously_known {
                        let ids: Vec<String> = geoms.iter().map(|g| g.id.clone()).collect();
                        host.retain_monitors(&ids);
                        scene_worker.retain_monitors(&ids);
                    }
                    // Notes the hotplug restores and records the new set as
                    // last-announced only on emit. Refresh-only passes never
                    // reach here, so a deferred change stays unannounced
                    // (and the old target set above stays preserved) until
                    // the retry-due pass announces it.
                    announce_monitors_changed(app, &geoms);
                }
                if !geoms.is_empty() && !refresh_only {
                    // Surfaces cover the target set: no partial retry pending.
                    partial_retry_at = None;
                    partial_retry_delay = PARTIAL_RETRY_INITIAL;
                } else if partial_retry_at.is_some() && !refresh_only {
                    // Empty target with a partial retry pending: the due time
                    // that triggered this query stays in the past, so leaving
                    // it re-queries on every pass. Respect the backoff instead:
                    // push the next retry out and advance the delay.
                    partial_retry_at = Some(Instant::now() + partial_retry_delay);
                    partial_retry_delay = next_partial_retry_delay(partial_retry_delay);
                }
                refresh_hz = platform::DesktopSurfaces::primary_refresh_hz(app, &geoms);
            }
        }
        #[cfg(target_os = "macos")]
        if platform::take_space_changed() {
            platform_event = true;
            for monitor in &mut monitors {
                monitor.dirty = true;
            }
        }

        // Decoded photos delivered by the worker.
        let finished = worker.drain();
        let photo_ready = !finished.is_empty();
        for done in finished {
            // The host generation at drain time, not this renderer's synced
            // one: a newer apply landing while the decode ran superseded it
            // (see `photo_done_is_current`), and `finish_photo` must skip
            // arming its retry/emission in that case. A spanned job carries
            // the target display's id but was stamped with the span source's
            // generation at submit (`sync_content` reads the spanned
            // runtime), so span-routed jobs resolve through the span source
            // (`photo_done_host_generation`), not the target's own generation.
            let host_generation = host.photo_done_host_generation(&done.monitor_id);
            if let Some(m) = monitors
                .iter_mut()
                .find(|m| m.monitor_id == done.monitor_id)
            {
                m.finish_photo(&gpu.device, &gpu.queue, done, host_generation);
            }
        }

        let scenes = scene_worker.drain();
        let photo_ready = photo_ready || !scenes.is_empty();
        for done in scenes {
            // Host currency at drain time, like the photo drain above: a
            // load superseded while it ran must not even occupy the ready
            // slot (`finish_scene` re-checks against the live host
            // generation later this pass, for applies landing between this
            // pass's snapshot and the install). Span-routed jobs resolve
            // through the span source, as for photos.
            let host_generation = host.photo_done_host_generation(&done.monitor_id);
            if !photo_done_is_current(host_generation, done.generation) {
                discard(done);
                continue;
            }
            match monitors
                .iter_mut()
                .find(|m| m.monitor_id == done.monitor_id)
            {
                Some(m) => {
                    if let Some(old) = m.ready_scene.replace(done) {
                        discard(old);
                    }
                }
                // No surface for this display (removed / never came up): freeing the
                // decoded scene on the render thread stalls it — reaper thread instead.
                None => discard(done),
            }
        }

        let epoch = host.epoch();
        let (interval, transition_secs, span_mode) = {
            let s = settings.lock();
            (
                frame_interval_with_rate(&s.fps_cap, refresh_hz),
                s.transition_duration_seconds,
                is_span_mode(&s.multi_monitor_mode),
            )
        };
        let suspended = crate::power::rendering_suspended();
        let clock_minute =
            caption_clock_minute(host.overlay_prefs().time_anywhere(), chrono::Local::now());
        // Taken before the idle gate: a scene newly blocked since the last
        // pass must fail_scene this pass, not be skipped until some
        // unrelated host change (the gate opens on `fault_blocked` below,
        // so the taken list is always consumed here).
        let newly_blocked = with_faults(FaultLedger::take_newly_blocked);
        // Blocks expiring this pass likewise open the gate: a monitor
        // showing a blocked scene's failure card reloads it below now
        // that the block has lapsed, instead of waiting for an unrelated
        // generation change (the 250 ms idle timeout alone would only
        // re-check on a skipped pass).
        let newly_unblocked = with_faults(FaultLedger::take_expired_blocks);
        if can_skip_idle_pass(IdleState {
            was_idle,
            host_changed: epoch != last_epoch,
            suspended_changed: suspended != last_suspended,
            span_changed: span_mode != last_span,
            platform_event,
            photo_ready,
            clock_ticked: clock_minute != last_clock_minute,
            // A deferred diagnostics clear or an un-emitted scene settle must
            // not be stranded by the idle skip (see `take_diagnostics`):
            // the settle releases on wall-clock time there (`stage_started`),
            // not the paused-frozen engine elapsed, so a paused scene's
            // pending stage still completes and this gate opens.
            diagnostics_pending: monitors.iter().any(|m| {
                m.diag_clear.is_some()
                    || matches!(&m.content, Content::Scene(scene) if scene.diag.stage < 2)
            }),
            fault_blocked: !newly_blocked.is_empty() || !newly_unblocked.is_empty(),
            // A deferred webview preview (reveal window still closed when
            // `sync_content` last ran) retries here: its expiry is wall-clock
            // only, so nothing else would ever reopen the gate for it.
            preview_retry_pending: monitors.iter().any(|m| m.preview_retry_pending),
            // A failed photo decode's (or scene load's) paced retry coming
            // due likewise only ever becomes actionable with wall-clock
            // time passing.
            photo_retry_due: monitors.iter().any(|m| {
                m.load_failed
                    && (m.photo_retry_at.is_some_and(|at| Instant::now() >= at)
                        || m.scene_retry_at.is_some_and(|at| Instant::now() >= at))
            }),
            // A timed-out embedded-video pause/settings dispatch retries on
            // the next pass: its due-ness is wall-clock/dispatch state only,
            // so nothing else reopens the gate for a paused (idle) scene.
            // Hidden monitors (system wallpaper showing) skip the sync
            // loops entirely, so they never hold the gate open.
            video_sync_pending: monitors.iter().any(|m| {
                matches!(&m.content, Content::Scene(scene) if !m.hidden && scene.video_sync_pending())
            }),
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
        // New pass: a video dispatch that timed out last pass retries in
        // this pass's syncs now (see `video_dispatch_deferred`).
        for m in monitors.iter_mut() {
            if let Content::Scene(scene) = &mut m.content {
                scene.video_dispatch_deferred = false;
            }
        }
        // Drain render events *before* the snapshot: a property change
        // merges into the host descriptor before its event is queued
        // (`merge_scene_properties`, then `push_render_event`), so every
        // drained delta's merge is already in the snapshot taken here and
        // this pass's keep-path/replay full applies deliver it — the flush
        // loop then dedupes by exact (key, value) pair. Snapshot-first
        // (the old order) drained merges that landed after the snapshot:
        // the full apply used the pre-merge descriptor and the key-only
        // dedupe dropped the newer delta for the same key.
        let events = host.drain_render_events();
        let snapshot = host.monitors_snapshot();
        // New pass: no scene has applied properties yet this pass (the
        // sync/finish full applies below record theirs; see
        // `MonitorRenderer::pass_applied_properties`).
        for m in monitors.iter_mut() {
            m.pass_applied_properties.clear();
        }

        let mut animating = false;
        // Span mode: every display shows the source of the span source monitor.
        let span_on = span_mode && geoms.len() > 1;
        let span_epoch_before = host.span_epoch();
        host.set_span_source(
            span_on
                .then(|| span_source_monitor(&geoms).map(str::to_string))
                .flatten(),
        );
        if host.span_epoch() != span_epoch_before {
            crate::accent::span_source_changed(app);
        }
        crate::accent::topology_changed(app);
        if span_on {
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
            // Prune only stale entries (monitors/generations no longer in
            // the current snapshot): clearing all dropped the
            // per-generation dedupe for still-current monitors too, so a
            // still-unsupported span wallpaper re-emitted roughly every
            // 64 generations instead of once per generation.
            let current: std::collections::HashSet<(String, u64)> = snapshot
                .iter()
                .map(|(id, rt)| (id.clone(), rt.generation))
                .collect();
            span_notified.retain(|entry| current.contains(entry));
        }
        let max_display = photo_display_cap(&geoms, span_on);
        host.set_photo_decode_cap(max_display);
        let span_rt = span_on
            .then(|| span_source_monitor(&geoms))
            .flatten()
            .and_then(|id| snapshot.iter().find(|(m, _)| m == id).map(|(_, rt)| rt));
        // Per display: Web / Video / Application runtimes (and a span source that cannot span)
        // stay on their own display; eligible displays draw the span source's runtime.
        let rt_of = |id: &str| {
            spanned_runtime(
                span_on,
                snapshot.iter().find(|(m, _)| m == id).map(|(_, rt)| rt),
                span_rt,
            )
        };
        // Scene jobs load against the union canvas (in logical points off
        // Windows) only on displays that actually draw spanned: scripts
        // sizing from the screen resolution must see the whole spanned scene
        // whose slice each such display draws, while a display drawn
        // unspanned must lay out against its own size (see
        // `display_span_size`, computed per display below).
        let playing = |id: &str| !suspended && host.monitor_should_render(id);
        // `newly_blocked` was taken before the idle gate above.
        // One monitor per scene plays its sounds. Computed before the per-monitor
        // pass so paused/owner/volume can be synced into each scene *before* its
        // property flush below (the flush replans sounds with that fresh state,
        // not last frame's), and so ownership transitions run two-phase: every
        // old owner stops in the pre-pass before any new owner starts, whatever
        // the monitor iteration order — starting the new owner first left two
        // copies of the same scene audible until the old owner's monitor came
        // up in the same pass.
        let owners = sound_owners(
            &monitors
                .iter()
                .map(|m| match &m.content {
                    Content::Scene(scene) => Some((scene_key(&scene.desc), playing(&m.monitor_id))),
                    _ => None,
                })
                .collect::<Vec<_>>(),
        );
        for (m, owner) in monitors.iter_mut().zip(&owners) {
            let loses_owner =
                matches!(&m.content, Content::Scene(scene) if scene.sound_owner && !*owner);
            if loses_owner {
                // Attribute any fault in the stop to this monitor's scene:
                // without marking, the guard still points at the previous
                // monitor's scene from the last marked pass.
                m.mark_current();
                if let Content::Scene(scene) = &mut m.content {
                    scene.set_sound_owner(false);
                }
            }
        }
        for (index, m) in monitors.iter_mut().enumerate() {
            let rt = rt_of(&m.monitor_id);
            // Attribute this monitor's scene *before* `fail_scene`'s GPU
            // poll below: a panic in that poll must blame this scene in
            // the crash-loop guard and find its panic-snapshot entry,
            // not the previous monitor's (the post-fail `mark_current`
            // further down still refreshes the snapshot to the failed
            // state afterwards).
            m.mark_current();
            if let Content::Scene(scene) = &m.content {
                if newly_blocked.contains(&scene_key(&scene.desc)) {
                    m.fail_scene(&gpu.device, rt, SCENE_BLOCKED_MESSAGE.into());
                }
            }
            // A block that expired this pass retriggers the load: forget
            // the synced generation for a monitor still showing that
            // scene's failure, so `sync_content` below reloads it instead
            // of early-returning on the unchanged generation forever.
            // (Guarded on `load_failed`: other load failures are not
            // block expiries and must not reload-loop. Only forget when
            // the recorded synced generation still equals the host's
            // current one — like the paced-retry forgets below: if the
            // host has moved on, the pending sync is a genuinely new
            // generation and nulling the record here would read as a
            // backoff retry (`None`) in `sync_content`, keeping the old
            // failure chain escalating into the new generation instead
            // of resetting it.)
            if m.load_failed && rt.is_some_and(|runtime| m.generation == Some(runtime.generation)) {
                if let Some(ActiveRuntime::Scene(desc)) = rt.map(|runtime| &runtime.active) {
                    if newly_unblocked.contains(&scene_key(desc)) {
                        m.generation = None;
                    }
                }
            }
            // A paced photo-decode retry coming due retriggers the decode
            // the same way: forget the synced generation so `sync_content`
            // below re-submits instead of early-returning on it forever.
            // (Photo and webview-preview decodes share `finish_photo`.)
            if m.load_failed
                && m.photo_retry_at.is_some_and(|at| Instant::now() >= at)
                // Only forget the synced generation when it is still the
                // host's current one: if the host has moved on, the pending
                // sync is a genuinely new generation and `sync_content`
                // must see the predecessor recorded (so
                // `photo_retry_reset_for_sync` resets the failure chain);
                // nulling it here would read as a backoff retry (`None`)
                // and keep escalating the old chain into the new generation.
                && rt.is_some_and(|runtime| m.generation == Some(runtime.generation))
                && matches!(
                    rt.map(|runtime| &runtime.active),
                    Some(ActiveRuntime::Photo { .. })
                        | Some(ActiveRuntime::Webview {
                            preview_path: Some(_),
                            ..
                        })
                )
            {
                m.generation = None;
            }
            // A paced scene-load retry coming due retriggers the load the
            // same way: forget the synced generation so `sync_content`
            // below re-submits instead of early-returning on it forever.
            // Same generation recheck as the photo retry above: only forget
            // when the synced generation is still the host's current one,
            // so a genuinely new generation still resets the failure chain
            // in `sync_content` instead of inheriting the backoff.
            if m.load_failed
                && m.scene_retry_at.is_some_and(|at| Instant::now() >= at)
                && rt.is_some_and(|runtime| m.generation == Some(runtime.generation))
                && matches!(
                    rt.map(|runtime| &runtime.active),
                    Some(ActiveRuntime::Scene(_))
                )
            {
                m.generation = None;
            }
            m.mark_current();
            let own_rt = snapshot
                .iter()
                .find(|(id, _)| id == &m.monitor_id)
                .map(|(_, rt)| rt);
            let span_size = display_span_size(span_on, own_rt, span_rt, &geoms);
            m.sync_content(
                &gpu.device,
                &gpu.queue,
                host,
                (&worker, &scene_worker),
                max_display,
                rt,
                span_size,
                !playing(&m.monitor_id),
                owners[index],
            );
            // `finish_scene` queries the live host generation itself (at
            // entry and again after its GPU stage): an apply landing
            // between the snapshot above and the install — or during the
            // GPU stage — superseded the ready load even though `rt`
            // still names it.
            m.finish_scene(&gpu.device, &gpu.queue, rt, host);
        }
        // Recompute sound owners AFTER the `finish_scene` installs above and
        // BEFORE the property-flush loop below: the pre-pass snapshot predates
        // those installs, so flushing with it gave a newly installed scene
        // the previous content's ownership (or none) for a whole pass.
        // Two-phase again: every loser stops before any gainer starts, then
        // the fresh owner/volume is synced into each scene before the flush
        // and the frame pass.
        let owners = sound_owners(
            &monitors
                .iter()
                .map(|m| match &m.content {
                    Content::Scene(scene) => Some((scene_key(&scene.desc), playing(&m.monitor_id))),
                    _ => None,
                })
                .collect::<Vec<_>>(),
        );
        for (m, owner) in monitors.iter_mut().zip(&owners) {
            let loses_owner =
                matches!(&m.content, Content::Scene(scene) if scene.sound_owner && !*owner);
            if loses_owner {
                // Attribute any fault in the stop to this monitor's scene:
                // without marking, the guard still points at the previous
                // monitor's scene from the last marked pass.
                m.mark_current();
                if let Content::Scene(scene) = &mut m.content {
                    scene.set_sound_owner(false);
                }
            }
        }
        // Flush loop, under the recomputed owners: paused/owner sync from
        // this pass's runtime first (so a property-triggered sound replan
        // starts/stops for the right owner), then the property events,
        // then adjustments — mirroring `sync_content`'s load order, where
        // properties land before adjustments first-build/retune sounds:
        // applying adjustments first built/retuned the plans from the
        // pre-property visibility/volume, then the flush replanned and
        // restarted every layer. Hidden monitors skip `frame()` and its
        // sync too, so they are skipped here as well; ownership loss was
        // already applied in the pre-passes above regardless. `frame()`
        // re-syncs idempotently later.
        for (index, m) in monitors.iter_mut().enumerate() {
            // Attribute any fault this monitor's property flush/reload
            // attributes to the crash-loop guard to *this* monitor's scene:
            // the earlier `mark_current` pass left the guard pointing at
            // the last monitor synced in that pass.
            m.mark_current();
            let rt = rt_of(&m.monitor_id);
            if let Content::Scene(scene) = &mut m.content {
                if !shows_system_wallpaper(rt) {
                    scene.set_paused(!playing(&m.monitor_id));
                    scene.set_sound_owner(owners[index]);
                }
                // This scene's drained deltas, collapsed last-wins per
                // key before any pair filtering: an intermediate batch
                // value must neither apply nor record its pair (it would
                // flap the scene backwards and leave a stale pair in the
                // recorded set for a later delta in this batch to match).
                let batch: Vec<String> = events
                    .iter()
                    .filter_map(|event| match event {
                        RenderEvent::SceneProperties {
                            wallpaper_id,
                            changed_json,
                        } if scene.wallpaper_id.as_deref() == Some(wallpaper_id.as_str()) => {
                            Some(changed_json.clone())
                        }
                        _ => None,
                    })
                    .collect();
                for changed_json in collapse_property_deltas(&batch) {
                    // Skip delta (key, value) pairs this pass's full
                    // apply already delivered (the keep-path apply in
                    // `sync_content` or the replay in `finish_scene`):
                    // re-applying them here would double-apply the same
                    // change. A pair with a newer value is kept.
                    let Some(changed_json) =
                        delta_properties_excluding(&changed_json, &m.pass_applied_properties)
                    else {
                        continue;
                    };
                    let applied_pairs = property_pairs(&changed_json);
                    scene.apply_properties(&gpu.device, &gpu.queue, &changed_json);
                    // Record only the final applied pairs: the batch
                    // was collapsed above, so these are the last value
                    // per key this pass actually delivered.
                    m.pass_applied_properties.extend(applied_pairs);
                    // Keep the descriptor in sync with the live-applied
                    // delta (merged, like `merge_scene_properties` on
                    // the host): the next generation-bump reapply in
                    // `sync_content` compares `desc.user_properties_json`
                    // against the host's merged descriptor, and a stale
                    // copy would re-apply the full merged properties
                    // (duplicate application + GPU reload).
                    if let Ok(changed) = serde_json::from_str::<
                        serde_json::Map<String, serde_json::Value>,
                    >(&changed_json)
                    {
                        let mut props: serde_json::Map<String, serde_json::Value> =
                            serde_json::from_str(&scene.desc.user_properties_json)
                                .unwrap_or_default();
                        for (k, v) in changed {
                            props.insert(k, v);
                        }
                        scene.desc.user_properties_json =
                            serde_json::Value::Object(props).to_string();
                    }
                }
                if !shows_system_wallpaper(rt) {
                    scene.apply_adjustments(
                        &rt.map(MonitorRuntime::effective_adjustments)
                            .unwrap_or_default(),
                    );
                }
                // A debounced property reload still waiting: keep ticking until it ran.
                animating |= scene.flush_pending_reload(&gpu.device, &gpu.queue);
            }
        }
        for (index, m) in monitors.iter_mut().enumerate() {
            // Attribute any fault in this post-flush owner/adjustments sync
            // to *this* monitor's scene, like the flush loop above: without
            // it the guard still points at the last monitor the flush pass
            // synced (or a later loop's), misattributing a panic here.
            m.mark_current();
            if let Content::Scene(scene) = &mut m.content {
                if !shows_system_wallpaper(rt_of(&m.monitor_id)) {
                    scene.set_sound_owner(owners[index]);
                    // A video dispatch that timed out in the flush loop
                    // defers its retry to the next sync pass
                    // (`video_dispatch_deferred`, enforced in
                    // `apply_adjustments`) instead of re-dispatching here.
                    scene.apply_adjustments(
                        &rt_of(&m.monitor_id)
                            .map(MonitorRuntime::effective_adjustments)
                            .unwrap_or_default(),
                    );
                }
            }
        }
        let overlay_prefs = host.overlay_prefs();
        let span_source_id = span_on
            .then(|| span_source_monitor(&geoms).map(str::to_string))
            .flatten();
        let overlay_now = chrono::Local::now();
        // A display absent from the live surfaces left (or failed to come up): forget its
        // presented generation so a return re-announces `wallpaper://loaded` even when the
        // generation is unchanged, instead of matching the stale record forever.
        presented_per_display.retain(|id, _| monitors.iter().any(|m| &m.monitor_id == id));
        // Diagnostics are drained after the mutable frame pass below, with
        // the suppression snapshot computed from post-step state there: a
        // script adding diagnostics during its step must be visible to a
        // later copy's empty-payload suppression in this same pass, or the
        // empty payload emits unsuppressed, wipes the earlier copy's list,
        // and that copy's stage/last-sent have already advanced so it never
        // re-emits. (See the post-pass emission after the loop.)
        for (m, sound_owner) in monitors.iter_mut().zip(owners) {
            let rt = rt_of(&m.monitor_id);
            let hide = shows_system_wallpaper(rt);
            if hide != m.hidden {
                desktop.set_visible(app, &m.monitor_id, !hide);
                m.hidden = hide;
                m.dirty = true;
            }
            if hide {
                // Hidden monitors skip `frame` (which recomputes `stalled`): clear it here
                // too, or a stall from before hiding holds the loop in its fast retry wait
                // and blocks idling for every other display.
                m.stalled = false;
                // Drain queued errors before skipping: hidden for a long
                // stretch must not strand them. Diagnostics drain in the
                // post-pass emission below (hidden monitors included: a
                // pending diag-clear would otherwise keep the old scene's
                // messages in the UI indefinitely).
                if let Some(err) = m.pending_error.take() {
                    emit_json(app, EVENT_WALLPAPER_ERROR, err);
                }
                continue;
            }
            let should_render = playing(&m.monitor_id);
            let own_rt = snapshot
                .iter()
                .find(|(id, _)| id == &m.monitor_id)
                .map(|(_, rt)| rt);
            let spanned = display_is_spanned(span_on, own_rt, span_rt);
            let span = spanned
                .then(|| span_transform(&geoms, &m.monitor_id))
                .flatten();
            m.mark_current();
            // A spanned photo gets one caption, on the display the span is drawn from.
            let caption_here = !spanned || span_source_id.as_deref() == Some(m.monitor_id.as_str());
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
                should_render,
                sound_owner,
                rt.and_then(|r| r.transition_secs)
                    .unwrap_or(transition_secs),
                &geoms,
                span,
                &mut cursor,
                overlay.as_ref(),
            );
            if let Some(rt) = rt {
                // A spanned display presents the span source's generation, which the host
                // only ever records (and accepts) under the span source's own identity:
                // presenting under this display's id matched no runtime generation there.
                let presented_id = if spanned {
                    span_source_id.as_deref().unwrap_or(&m.monitor_id)
                } else {
                    &m.monitor_id
                };
                // `!load_failed` gates this: a failed photo decode clears
                // `awaiting_photo` and retains the previous photo, so
                // without it this branch emitted `loaded` (clearing the
                // error card) for a generation that never decoded — and
                // nothing retried it. Failed generations take the
                // release-only branch below.
                if m.generation == Some(rt.generation)
                    && !m.load_failed
                    && !m.dirty
                    && m.awaiting_photo.is_none()
                    && (matches!(m.content, Content::Scene(_))
                        || matches!(m.content, Content::Photo) && m.to.is_some())
                {
                    // Record with the host (deduped by the source generation, wakes the
                    // webview bridge), then emit per display: every spanned display
                    // presents the same source generation, and each must announce its own
                    // load exactly once — the host-deduped boolean alone let only the
                    // first spanned display through.
                    host.note_presented(presented_id, rt.generation);
                    if presented_per_display.get(&m.monitor_id) != Some(&rt.generation) {
                        presented_per_display.insert(m.monitor_id.clone(), rt.generation);
                        emit_loaded(app, &m.monitor_id, rt.wallpaper_id.clone());
                    }
                } else if m.load_failed && m.generation == Some(rt.generation) {
                    // Nothing will be presented; release the outgoing Web/Video window so the
                    // error card is not hidden behind the old wallpaper.
                    host.note_presented(presented_id, rt.generation);
                }
            }
            if let Some(err) = m.pending_error.take() {
                emit_json(app, EVENT_WALLPAPER_ERROR, err);
            }
        }
        // Post-frame-pass diagnostics emission (hidden monitors included):
        // the suppression snapshot is computed now, from current
        // diagnostics after every copy stepped this pass. A copy counts
        // only when its *current* diagnostics are non-empty (see
        // `DiagnosticsSuppression`: keying on last-sent suppressed every
        // copy's pending clear in turn and stranded the UI list). No
        // last-copy marking: with no other copy holding a live list, this
        // copy's own empty payload is the clear, wherever it sits in
        // iteration order.
        let running_wallpapers: HashMap<String, usize> = monitors
            .iter()
            .filter_map(|m| match &m.content {
                Content::Scene(scene) => scene.wallpaper_id.clone(),
                _ => None,
            })
            .fold(HashMap::new(), |mut counts, id| {
                *counts.entry(id).or_insert(0) += 1;
                counts
            });
        let mut any_nonempty_current: HashMap<String, bool> = HashMap::new();
        for m in monitors.iter() {
            let Content::Scene(scene) = &m.content else {
                continue;
            };
            let Some(id) = &scene.wallpaper_id else {
                continue;
            };
            let nonempty = !scene.diagnostics_is_empty();
            *any_nonempty_current.entry(id.clone()).or_insert(false) |= nonempty;
        }
        for m in monitors.iter_mut() {
            for diagnostics in m.take_diagnostics(&DiagnosticsSuppression {
                counts: &running_wallpapers,
                any_nonempty_current: &any_nonempty_current,
            }) {
                emit_json(app, EVENT_WALLPAPER_DIAGNOSTICS, diagnostics);
            }
        }

        let stalled = monitors.iter().any(|m| m.stalled);
        // A deferred webview preview retries soon like a stall: neither idle
        // (its gate term above would reopen anyway, but the long idle wait
        // would delay the submit past the reveal window) nor frame-paced.
        let preview_pending = monitors.iter().any(|m| m.preview_retry_pending);
        // A failed tracked video dispatch (see `TrackedVideoSource`) likewise
        // retries soon like a stall: neither idle (the pass-end accounting
        // must not mark the loop idle over unconfirmed pause/settings) nor
        // frame-paced.
        let video_pending = monitors.iter().any(|m| {
            matches!(&m.content, Content::Scene(scene) if !m.hidden && scene.video_sync_pending())
        });
        let retry = stalled || preview_pending || video_pending;
        was_idle = !animating && !retry;
        // Pass-end, not `loop_start`: a hitch inside the pass must re-anchor
        // against when the pass actually finished, or the grid deadline is
        // already past and the loop bursts catch-up frames to reach it.
        let pass_end = Instant::now();
        match loop_wait(animating, retry) {
            LoopWait::Frame => {
                // Monotonic frame grid: no drift, and no display's vsync paces the others.
                next_frame_at = next_frame_deadline(next_frame_at, pass_end, interval);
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
    if matches!(
        end,
        RunEnd::DeviceLost | RunEnd::GpuChanged | RunEnd::SetupFailed
    ) {
        // Every non-shutdown drop path (device lost, GPU rebuilt, setup
        // failure with live monitors): the monitors are dropped without a
        // carry (a rebuilt device starts from fresh renderers), so queue
        // diagnostics clears for every dropped monitor first, or the UI
        // keeps the dead scenes' messages forever. Both a pending clear
        // and a live scene's list are cleared. (Shutdown is excluded:
        // the UI is going away with the process.)
        let mut clears: Vec<(String, Option<String>)> = Vec::new();
        for m in &monitors {
            if let Some(wallpaper_id) = &m.diag_clear {
                clears.push((m.monitor_id.clone(), wallpaper_id.clone()));
            }
            if let Content::Scene(scene) = &m.content {
                clears.push((m.monitor_id.clone(), scene.wallpaper_id.clone()));
            }
        }
        for (monitor_id, wallpaper_id) in &clears {
            emit_json(
                app,
                EVENT_WALLPAPER_DIAGNOSTICS,
                WallpaperDiagnosticsPayload {
                    monitor_id: monitor_id.clone(),
                    wallpaper_id: wallpaper_id.clone(),
                    messages: Vec::new(),
                },
            );
        }
        // Prune the panic-snapshot entries only after their clears were
        // actually emitted above (a prune-first order lost the pending
        // clear from the panic path if anything panicked in between).
        for (monitor_id, _) in &clears {
            prune_renderer_diag_snapshot(monitor_id);
        }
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
    fn scene_monitor_size_is_logical() {
        assert_eq!(super::scene_monitor_size(3456, 2234, 2.0), [1728.0, 1117.0]);
        assert_eq!(super::scene_monitor_size(1920, 1080, 1.0), [1920.0, 1080.0]);
        assert_eq!(super::scene_monitor_size(1920, 1080, 0.0), [1920.0, 1080.0]);
    }

    #[test]
    fn installed_scene_staleness_keys_on_the_installed_canvas() {
        // No scene installed, or installed at another canvas: stale, even
        // if the synced span record already matches the desired size.
        assert!(super::installed_scene_is_stale(None, [1920.0, 1080.0]));
        assert!(super::installed_scene_is_stale(
            Some([3840.0, 1080.0]),
            [1920.0, 1080.0]
        ));
        assert!(!super::installed_scene_is_stale(
            Some([1920.0, 1080.0]),
            [1920.0, 1080.0]
        ));
    }

    #[test]
    fn keep_installed_scene_allows_span_toggle_away_and_back() {
        // No span change, canvas matches: keep (preservable or not — the
        // keep path wins when nothing about the canvas moved).
        assert!(super::keep_installed_scene(false, false, true));
        assert!(super::keep_installed_scene(false, true, true));
        // Span toggle away-and-back: the span record changed but the
        // installed canvas matches the desired one again, and no
        // correct-size resubmit is in flight — the span change alone
        // must not force a reload.
        assert!(super::keep_installed_scene(true, false, true));
        // Same canvas match, but a correct-size resubmit is in flight:
        // refuse the keep on a span change so `finish_scene` installs
        // the resubmit instead of stranding it behind the kept copy.
        assert!(!super::keep_installed_scene(true, true, true));
        // Installed canvas stale: never a keep, whatever the span did.
        assert!(!super::keep_installed_scene(false, false, false));
        assert!(!super::keep_installed_scene(true, false, false));
        assert!(!super::keep_installed_scene(true, true, false));
    }

    #[test]
    fn scene_load_preservable_requires_generation_and_size_match() {
        let desired = [3840.0, 1080.0];
        // In flight at this generation/size, nothing ready yet: preserve.
        assert!(super::scene_load_preservable(
            Some(7),
            Some(desired),
            None,
            7,
            desired
        ));
        // Ready at this generation/size: preserve.
        assert!(super::scene_load_preservable(
            Some(7),
            Some(desired),
            Some((7, desired)),
            7,
            desired
        ));
        // Wrong awaiting generation or size: do not preserve (resubmit
        // instead).
        assert!(!super::scene_load_preservable(
            Some(6),
            Some(desired),
            None,
            7,
            desired
        ));
        assert!(!super::scene_load_preservable(
            Some(7),
            Some([1920.0, 1080.0]),
            None,
            7,
            desired
        ));
        // A stale ready result (wrong size or generation) sitting in the
        // slot does NOT veto a correct in-flight load: the in-flight
        // generation+size wins, and `finish_scene` discards the stale
        // ready result while keeping the await.
        assert!(super::scene_load_preservable(
            Some(7),
            Some(desired),
            Some((7, [1920.0, 1080.0])),
            7,
            desired
        ));
        assert!(super::scene_load_preservable(
            Some(7),
            Some(desired),
            Some((6, [1920.0, 1080.0])),
            7,
            desired
        ));
        assert!(!super::scene_load_preservable(None, None, None, 7, desired));
        // A correct ready result without the await markers does not count.
        assert!(!super::scene_load_preservable(
            None,
            None,
            Some((7, desired)),
            7,
            desired
        ));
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
            surface_geometry_changed(&displays, &[]),
            "losing every display is a change: the live surfaces must be torn down"
        );
        assert!(!surface_geometry_changed(&[], &[]));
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
        let i60 = frame_interval(&json!(60));
        assert!((i60.as_secs_f64() - 1.0 / 60.0).abs() < 1e-9);
        assert!(frame_interval(&json!(120)) < frame_interval(&json!(30)));
        assert!(IDLE_WAIT >= RETRY_WAIT);
    }

    #[test]
    fn display_native_fps_follows_the_measured_refresh_rate() {
        let native = json!("display_native");
        assert_eq!(fps_for_cap_with_rate(&native, Some(144.0)), 144);
        assert_eq!(fps_for_cap_with_rate(&native, Some(59.94)), 60);
        assert_eq!(fps_for_cap_with_rate(&native, Some(240.4)), 240);
        // Clamped to the sane native range; unknown/invalid rates fall back to 60.
        assert_eq!(fps_for_cap_with_rate(&native, Some(1000.0)), MAX_NATIVE_FPS);
        assert_eq!(fps_for_cap_with_rate(&native, Some(10.0)), MIN_NATIVE_FPS);
        assert_eq!(fps_for_cap_with_rate(&native, None), DEFAULT_FPS);
        assert_eq!(fps_for_cap_with_rate(&native, Some(f64::NAN)), DEFAULT_FPS);
        assert_eq!(fps_for_cap_with_rate(&native, Some(0.0)), DEFAULT_FPS);
        assert_eq!(fps_for_cap_with_rate(&native, Some(-75.0)), DEFAULT_FPS);
        // Explicit caps and invalid values ignore the measured rate.
        assert_eq!(fps_for_cap_with_rate(&json!(30), Some(144.0)), 30);
        assert_eq!(
            fps_for_cap_with_rate(&json!("bogus"), Some(144.0)),
            DEFAULT_FPS
        );
        assert_eq!(native_fps(Some(165.0)), 165);
        let i120 = frame_interval_with_rate(&native, Some(120.0));
        assert!((i120.as_secs_f64() - 1.0 / 120.0).abs() < 1e-9);
        assert!(frame_interval_with_rate(&native, Some(144.0)) < frame_interval(&native));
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
            MAX_SCENE_TARGET_RAW_DIMENSION as u32
        );
    }

    #[test]
    fn scene_target_extent_honours_the_device_limit_and_pixel_budget() {
        // Under both caps: unchanged.
        assert_eq!(scene_target_extent(1920.0, 1080.0, 8192), (1920, 1080));
        // Device limit alone: aspect kept, both sides within the limit.
        assert_eq!(scene_target_extent(8000.0, 2000.0, 4096), (4096, 1024));
        // No per-side 8192 pre-clamp: mirroring the renderer's fit exactly,
        // a 20000x1000 scene on a 16384-limited device scales aspect-kept
        // to the device limit (the old pre-clamp distorted it to 8192x1000).
        assert_eq!(scene_target_extent(20000.0, 1000.0, 16384), (16384, 819));
        // Above the device limit with a huge raw side: still aspect-kept.
        assert_eq!(scene_target_extent(1.0e6, 500.0, 8192), (8192, 4));
        // Pixel budget alone: 8192x8192 would be ~67 MP, scaled to fit 40 MP.
        let (w, h) = scene_target_extent(8192.0, 8192.0, 16384);
        assert_eq!(w, h, "square stays square");
        assert!(u64::from(w) * u64::from(h) <= MAX_SCENE_TARGET_PIXELS);
        assert!(w > 6000, "budget scaling should not over-shrink: {w}");
        // NaN sides and a zero device limit never produce a zero extent.
        assert_eq!(scene_target_extent(f32::NAN, 100.0, 8192), (1, 100));
        assert_eq!(scene_target_extent(100.0, 100.0, 0), (1, 1));
    }

    #[test]
    fn delta_properties_excluding_skips_keys_applied_this_pass() {
        let applied = property_pairs(r#"{"a":1,"b":2}"#);
        assert_eq!(
            applied,
            HashSet::from([
                ("a".to_string(), "1".to_string()),
                ("b".to_string(), "2".to_string())
            ])
        );
        assert_eq!(
            property_keys(r#"{"a":1,"b":2}"#),
            HashSet::from(["a".to_string(), "b".to_string()])
        );
        // Every delta pair already applied by this pass's full apply: skip.
        assert_eq!(delta_properties_excluding(r#"{"a":1}"#, &applied), None);
        assert_eq!(
            delta_properties_excluding(r#"{"a":1,"b":2}"#, &applied),
            None
        );
        // Same key with a newer value was not applied: it stays.
        assert_eq!(
            delta_properties_excluding(r#"{"a":9}"#, &applied).as_deref(),
            Some(r#"{"a":9}"#)
        );
        // Object key order inside a value does not defeat the dedupe.
        let nested = property_pairs(r#"{"a":{"y":2,"x":1}}"#);
        assert_eq!(
            delta_properties_excluding(r#"{"a":{"x":1,"y":2}}"#, &nested),
            None
        );
        // A partially applied delta keeps only the unapplied pairs.
        let filtered = delta_properties_excluding(r#"{"a":1,"c":3}"#, &applied).expect("c remains");
        let map: serde_json::Map<String, serde_json::Value> =
            serde_json::from_str(&filtered).unwrap();
        assert_eq!(map.keys().collect::<Vec<_>>(), vec!["c"]);
        assert_eq!(map["c"], serde_json::json!(3));
        // Nothing applied yet: the delta passes through whole.
        let all = delta_properties_excluding(r#"{"a":9}"#, &HashSet::new())
            .expect("unapplied delta remains");
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&all).unwrap(),
            serde_json::json!({"a": 9})
        );
        // An unparseable delta passes through unchanged (apply no-ops on it,
        // as before filtering existed); unparseable full JSON has no keys.
        assert_eq!(
            delta_properties_excluding("{corrupt", &applied).as_deref(),
            Some("{corrupt")
        );
        assert!(property_keys("{corrupt").is_empty());
        assert!(property_keys("123").is_empty());
    }

    #[test]
    fn collapse_property_deltas_keeps_only_the_last_value_per_key() {
        let parse = |delta: &str| -> serde_json::Value { serde_json::from_str(delta).unwrap() };
        // A repeated key across the batch flaps back to its first value
        // without the collapse; only the last value per key survives, and
        // disjoint keys merge.
        let collapsed = collapse_property_deltas(&[
            r#"{"a":1,"b":1}"#.to_string(),
            r#"{"a":2}"#.to_string(),
            r#"{"b":3,"c":4}"#.to_string(),
        ]);
        assert_eq!(collapsed.len(), 1, "the whole batch is one delta");
        assert_eq!(
            parse(&collapsed[0]),
            serde_json::json!({"a": 2, "b": 3, "c": 4}),
            "last value per key wins"
        );
        // Pair filtering sees only the final pairs: a full apply that
        // already delivered the final `a` filters it out of the collapsed
        // batch (the intermediate `a:1` pair is never recorded/applied).
        let applied = property_pairs(r#"{"a":2}"#);
        let filtered = delta_properties_excluding(&collapsed[0], &applied).expect("b/c remain");
        assert_eq!(parse(&filtered), serde_json::json!({"b": 3, "c": 4}));
        // The full-apply record sites (`property_pairs` on a merged
        // descriptor) likewise hold only the final pair per key even if
        // the JSON text repeated a key.
        assert_eq!(
            property_pairs(r#"{"a":1,"a":2}"#),
            HashSet::from([("a".to_string(), "2".to_string())])
        );
        // Empty batch (and all-empty deltas) collapse to nothing.
        assert!(collapse_property_deltas(&[]).is_empty());
        assert!(collapse_property_deltas(&["{}".to_string()]).is_empty());
        // An unparseable delta leaves the batch on the legacy per-delta
        // path, order intact.
        let legacy = vec![r#"{"a":1}"#.to_string(), "{corrupt".to_string()];
        assert_eq!(collapse_property_deltas(&legacy), legacy);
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
    fn expired_blocks_are_reported_once_and_pruned() {
        let mut l = FaultLedger::default();
        l.set_current(Some("bad"));
        let t0 = Instant::now();
        for _ in 0..FAULT_ERROR_LIMIT {
            l.note_error(t0);
        }
        assert!(l.is_blocked("bad"));
        assert!(
            l.take_expired_blocks().is_empty(),
            "fresh block has not expired"
        );
        // Backdate the block past the expiry: reported once, then pruned.
        l.blocked
            .insert("bad".to_string(), Instant::now() - FAULT_BLOCK_FOR);
        assert_eq!(l.take_expired_blocks(), ["bad"]);
        assert!(!l.is_blocked("bad"));
        assert!(l.take_expired_blocks().is_empty());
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
    fn clearing_current_at_run_entry_keeps_a_setup_panic_from_blaming_the_previous_scene() {
        // `run_renderer` clears `current` at entry (not only at its loop
        // top): a panic during setup, before the first iteration sets a new
        // current scene, must blame nobody instead of the previous run's
        // last scene.
        let mut l = FaultLedger::default();
        l.set_current(Some("previous"));
        l.set_current(None);
        assert_eq!(l.note_panic(), None);
        assert!(!l.is_blocked("previous"));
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
    fn photo_retry_delay_escalates_and_caps_like_the_partial_schedule() {
        let seen: Vec<u64> = (0..7).map(|a| photo_retry_delay(a).as_secs()).collect();
        assert_eq!(seen, vec![2, 4, 8, 16, 30, 30, 30]);
        assert_eq!(
            photo_retry_delay(u32::MAX),
            PARTIAL_RETRY_MAX,
            "huge attempt counts stay capped without iterating"
        );
    }

    #[test]
    fn photo_retry_reset_only_on_a_genuinely_new_generation() {
        // A different previously-synced generation: fresh chain.
        assert!(photo_retry_reset_for_sync(Some(3), 4));
        // Same-generation resync (span/cap/stale-canvas): keep escalating.
        assert!(!photo_retry_reset_for_sync(Some(4), 4));
        // Backoff retry (generation forgotten as `None`): keep escalating.
        assert!(!photo_retry_reset_for_sync(None, 4));
        // First sync ever: nothing to reset, counter already zero.
        assert!(!photo_retry_reset_for_sync(None, 0));
    }

    #[test]
    fn preview_unregistered_defers_only_just_set_generation_within_grace() {
        let now = Instant::now();
        let just_set = (7, now);
        // First sync (recorded None): the insert is still pending.
        assert!(preview_unregistered_deferrable(
            None,
            7,
            Some(just_set),
            now
        ));
        // Previous generation recorded, this one just set: defer.
        assert!(preview_unregistered_deferrable(
            Some(6),
            7,
            Some(just_set),
            now
        ));
        // This generation already synced and the window vanished: no defer.
        assert!(!preview_unregistered_deferrable(
            Some(7),
            7,
            Some(just_set),
            now
        ));
        // Wait started for a different generation: not this one's insert.
        assert!(!preview_unregistered_deferrable(
            None,
            7,
            Some((6, now)),
            now
        ));
        // No wait recorded yet: caller records it first, so no defer here.
        assert!(!preview_unregistered_deferrable(None, 7, None, now));
        // Past the grace a never-inserted label reads as vanished.
        let later = now + PREVIEW_INSERT_GRACE;
        assert!(!preview_unregistered_deferrable(
            None,
            7,
            Some(just_set),
            later
        ));
        let within = now + PREVIEW_INSERT_GRACE - Duration::from_secs(1);
        assert!(preview_unregistered_deferrable(
            None,
            7,
            Some(just_set),
            within
        ));
        // The fallthrough records the generation before clearing the wait:
        // a later pass re-arming the wait for the same generation (fresh
        // `since`, still within grace) must not defer again — that re-arm
        // loop is what stranded the pass retrying every grace window.
        let rearmed = (7, later);
        assert!(!preview_unregistered_deferrable(
            Some(7),
            7,
            Some(rearmed),
            later
        ));
    }

    #[test]
    fn photo_done_must_match_the_hosts_current_generation() {
        // Still the host's generation: install / fail-arm as before.
        assert!(photo_done_is_current(Some(5), 5));
        // Superseded by a newer host generation the renderer has not synced
        // yet: neither install nor arm a retry/emission for the stale decode.
        assert!(!photo_done_is_current(Some(6), 5));
        // No host entry: the renderer-side checks stay authoritative.
        assert!(photo_done_is_current(None, 5));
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
    fn empty_diagnostics_suppressed_only_for_another_nonempty_copy() {
        let counts: HashMap<String, usize> = [("w".to_string(), 2)].into_iter().collect();
        let nonempty: HashMap<String, bool> = [("w".to_string(), true)].into_iter().collect();
        let suppression = DiagnosticsSuppression {
            counts: &counts,
            any_nonempty_current: &nonempty,
        };
        // Another copy runs "w" with a live list: suppress (payload site,
        // own_copies = 1, and clear site, own_copies = 0).
        assert!(suppress_empty_diagnostics(&suppression, "w", 1));
        assert!(suppress_empty_diagnostics(&suppression, "w", 0));
        // No copy has current diagnostics: nobody suppresses, so the
        // empty clear emits instead of stranding the previous list.
        let empty: HashMap<String, bool> = [("w".to_string(), false)].into_iter().collect();
        let suppression = DiagnosticsSuppression {
            counts: &counts,
            any_nonempty_current: &empty,
        };
        assert!(!suppress_empty_diagnostics(&suppression, "w", 1));
        assert!(!suppress_empty_diagnostics(&suppression, "w", 0));
        // Sole/last copy: elsewhere == 0, so its empty payload always
        // emits even when its own (stale) entry says non-empty.
        let one: HashMap<String, usize> = [("w".to_string(), 1)].into_iter().collect();
        let suppression = DiagnosticsSuppression {
            counts: &one,
            any_nonempty_current: &nonempty,
        };
        assert!(!suppress_empty_diagnostics(&suppression, "w", 1));
        // Unknown wallpaper: nothing running elsewhere.
        assert!(!suppress_empty_diagnostics(&suppression, "other", 0));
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
            wallpaper_id: Some("w1".into()),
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
        }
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
        assert_eq!(
            done.monitor_size,
            [1920.0, 1080.0],
            "the submit size travels to the done result for size-keyed acceptance"
        );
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
            wallpaper_id: Some("w7".into()),
            input: PhotoInput::Image(big),
            max_display: (100, 50),
            preview: false,
        });
        assert_eq!(
            done.max_display,
            (100, 50),
            "the submit cap travels to the done result for cap-keyed acceptance"
        );
        assert_eq!(
            done.wallpaper_id.as_deref(),
            Some("w7"),
            "the submit wallpaper travels to the done result for error attribution"
        );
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
        // Windows unions physical pixels; elsewhere the logical union (3840 wide)
        // scaled by the sharpest display (2x) is the decode cap.
        let span_cap = if cfg!(target_os = "windows") {
            (5760, 2160)
        } else {
            (7680, 2160)
        };
        assert_eq!(photo_display_cap(&geoms, true), span_cap);
        assert_eq!(photo_display_cap(&[], false), (1920, 1080));
    }

    #[test]
    fn span_canvas_is_one_logical_space_on_mixed_scale_displays() {
        // macOS mixed scale as `geom` builds it: each physical rect is its logical
        // rect times its *own* scale (Retina 2x beside a 1x panel).
        let geoms = [
            geom("A", 0.0, 0.0, 1716.0, 982.0, 2.0),
            geom("B", 1716.0, 0.0, 1716.0, 1080.0, 1.0),
        ];
        if cfg!(target_os = "windows") {
            // Windows keeps the physical-union canvas divided by the source scale.
            assert_eq!(span_canvas_size(&geoms), Some([1716.0, 982.0]));
        } else {
            // Logical union is 3432x1080 (not the 1716x982 the mixed physical
            // union divided by the source scale produced), and the photo decode
            // cap covers it at the sharpest (2x) display's resolution.
            assert_eq!(span_canvas_size(&geoms), Some([3432.0, 1080.0]));
            assert_eq!(photo_display_cap(&geoms, true), (6864, 2160));
        }
        // Single-monitor paths are unchanged on every platform.
        assert_eq!(photo_display_cap(&geoms[..1], true), (3432, 1964));
        assert_eq!(span_canvas_size(&geoms[..1]), None);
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
            diagnostics_pending: false,
            fault_blocked: false,
            preview_retry_pending: false,
            photo_retry_due: false,
            video_sync_pending: false,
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
            IdleState {
                diagnostics_pending: true,
                ..idle
            },
            IdleState {
                fault_blocked: true,
                ..idle
            },
            IdleState {
                preview_retry_pending: true,
                ..idle
            },
            IdleState {
                photo_retry_due: true,
                ..idle
            },
            IdleState {
                video_sync_pending: true,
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
    fn target_diff_keeps_survivor_when_a_never_up_display_changes() {
        // Target set [A, B], but only A's surface ever came up. B's geometry
        // then changes: the surface-subset diff misclassifies B as newly
        // added (forcing a full teardown of A's window), while the
        // target-to-target diff sees B merely changed at the same
        // count/class and A unchanged, so A keeps its window.
        let target = [
            geom("A", 0.0, 0.0, 1920.0, 1080.0, 1.0),
            geom("B", 1920.0, 0.0, 1920.0, 1080.0, 1.0),
        ];
        let surface_subset = [target[0].clone()];
        let next = [
            target[0].clone(),
            geom("B", 1920.0, 100.0, 1920.0, 1080.0, 1.0),
        ];
        let surface_diff = GeometryDiff::between(&surface_subset, &next);
        assert_eq!(surface_diff.added, vec!["B"]);
        assert!(windows_to_keep(true, false, &surface_diff).is_empty());
        let target_diff = GeometryDiff::between(&target, &next);
        assert_eq!(target_diff.changed, vec!["B"]);
        assert_eq!(windows_to_keep(true, false, &target_diff), vec!["A"]);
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
    fn monitors_announcement_diffs_against_last_announced_not_a_fresh_query() {
        // `last_announced` is updated only on emit, so it still differs from
        // `current` in both stranded cases, regardless of who consumed the
        // display-change flag or when `current` was queried: a dying run
        // consumed/deferred the change before the backoff sleep (the sleep
        // sees nothing new), or a fresh pre-sleep query already observed the
        // change the sleep then consumed. Diffing `current` against a fresh
        // query baseline instead would read "unchanged" in both.
        let announced = [
            geom("A", 0.0, 0.0, 1920.0, 1080.0, 1.0),
            geom("B", 1920.0, 0.0, 1920.0, 1080.0, 1.0),
        ];
        let appeared = [
            geom("A", 0.0, 0.0, 1920.0, 1080.0, 1.0),
            geom("C", 1920.0, 0.0, 1920.0, 1080.0, 1.0),
        ];
        assert_eq!(
            monitors_change_announcement(Some(&announced), &appeared),
            Some(vec!["C".to_string(), "B".to_string()])
        );
        // A consumed notification that changed no geometry announces nothing.
        assert_eq!(
            monitors_change_announcement(Some(&announced), &announced),
            None
        );
        // No baseline yet: the first set seeds silently, faking no hotplug.
        assert_eq!(monitors_change_announcement(None, &appeared), None);
        // A pure geometry change announces with no restore ids.
        let resized = [
            geom("A", 0.0, 0.0, 1280.0, 720.0, 1.0),
            geom("B", 1920.0, 0.0, 1920.0, 1080.0, 1.0),
        ];
        assert_eq!(
            monitors_change_announcement(Some(&announced), &resized),
            Some(Vec::<String>::new())
        );
    }

    #[test]
    fn only_web_video_and_application_wallpapers_cannot_span() {
        assert!(!span_unsupported(&ActiveRuntime::Photo { path: None }));
        assert!(!span_unsupported(&ActiveRuntime::None));
        assert!(span_unsupported(&ActiveRuntime::Webview {
            kind: crate::host::WebviewKind::Web,
            label: "wallpaper-A".into(),
            preview_path: None,
        }));
        assert!(span_unsupported(&ActiveRuntime::Webview {
            kind: crate::host::WebviewKind::Video,
            label: "wallpaper-A".into(),
            preview_path: None,
        }));
        assert!(span_unsupported(&ActiveRuntime::Application {
            exe_path: PathBuf::from("a.exe")
        }));
    }

    #[test]
    fn span_resolution_keeps_native_wallpapers_per_display() {
        use crate::host::{MonitorRuntime, WebviewKind};
        let rt = |active: ActiveRuntime| MonitorRuntime {
            active,
            ..MonitorRuntime::default()
        };
        let web = rt(ActiveRuntime::Webview {
            kind: WebviewKind::Video,
            label: "wallpaper-B".into(),
            preview_path: None,
        });
        let span_photo = rt(ActiveRuntime::Photo {
            path: Some("/p.jpg".into()),
        });
        let own_photo = rt(ActiveRuntime::Photo { path: None });
        // A Web/Video display draws its own runtime in span mode; others draw the source's.
        assert!(std::ptr::eq(
            spanned_runtime(true, Some(&web), Some(&span_photo)).unwrap(),
            &web
        ));
        assert!(!display_is_spanned(true, Some(&web), Some(&span_photo)));
        assert!(std::ptr::eq(
            spanned_runtime(true, Some(&own_photo), Some(&span_photo)).unwrap(),
            &span_photo
        ));
        assert!(display_is_spanned(
            true,
            Some(&own_photo),
            Some(&span_photo)
        ));
        // A runtime-less display follows the (eligible) span source.
        assert!(std::ptr::eq(
            spanned_runtime(true, None, Some(&span_photo)).unwrap(),
            &span_photo
        ));
        // Span off, or a span source that cannot span: every display keeps its own runtime.
        assert!(std::ptr::eq(
            spanned_runtime(false, Some(&own_photo), Some(&span_photo)).unwrap(),
            &own_photo
        ));
        assert!(std::ptr::eq(
            spanned_runtime(true, Some(&own_photo), Some(&web)).unwrap(),
            &own_photo
        ));
        assert!(spanned_runtime(true, Some(&own_photo), None)
            .is_some_and(|r| std::ptr::eq(r, &own_photo)));
    }

    #[test]
    fn span_size_is_gated_per_display_on_actual_spanned_draw() {
        use crate::host::{MonitorRuntime, WebviewKind};
        let geoms = [
            geom("L", 0.0, 0.0, 1920.0, 1080.0, 1.0),
            geom("R", 1920.0, 0.0, 1280.0, 1024.0, 1.0),
        ];
        let rt = |active: ActiveRuntime| MonitorRuntime {
            active,
            ..MonitorRuntime::default()
        };
        let span_photo = rt(ActiveRuntime::Photo {
            path: Some("/p.jpg".into()),
        });
        let web = rt(ActiveRuntime::Webview {
            kind: WebviewKind::Web,
            label: "wallpaper-B".into(),
            preview_path: None,
        });
        let own_photo = rt(ActiveRuntime::Photo { path: None });
        // A pinned own runtime draws unspanned: no union canvas for its job.
        assert_eq!(
            display_span_size(true, Some(&web), Some(&span_photo), &geoms),
            None
        );
        // No eligible span source: the display's own scene loads at its own size.
        assert_eq!(
            display_span_size(true, Some(&own_photo), None, &geoms),
            None
        );
        assert_eq!(
            display_span_size(true, Some(&own_photo), Some(&web), &geoms),
            None
        );
        // Span off: no union canvas either.
        assert_eq!(
            display_span_size(false, Some(&own_photo), Some(&span_photo), &geoms),
            None
        );
        // Actually spanned (and the span source itself): the union canvas.
        let union = span_canvas_size(&geoms);
        assert!(union.is_some());
        assert_eq!(
            display_span_size(true, Some(&own_photo), Some(&span_photo), &geoms),
            union
        );
        assert_eq!(
            display_span_size(true, Some(&span_photo), Some(&span_photo), &geoms),
            union
        );
        assert_eq!(
            display_span_size(true, None, Some(&span_photo), &geoms),
            union
        );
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
