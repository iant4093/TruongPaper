//! Desktop-level webview windows for Web and Video wallpapers and the
//! bridge thread that feeds them.
//!
//! Each monitor showing a Web or Video wallpaper gets one undecorated `WebviewWindow` labelled
//! `wallpaper-<monitor id>` that loads the `wpe://` URL built by
//! `truongpaper_renderer::web_runtime` and is moved behind the desktop icons
//! (`mac_desktop::attach_window_to_desktop` / `win_desktop::attach_hwnd_to_desktop`). These
//! windows are deliberately NOT listed in `capabilities/default.json`, and `build.rs` declares
//! an app ACL manifest, so Tauri rejects every app and plugin command they invoke; they only
//! receive `eval` calls from the backend. Each window streams from its own wallpaper's VFS
//! (`WallpaperHost::set_webview_vfs`) and follows its monitor's rect on display changes.
//!
//! The bridge thread (`truongpaper-webview-bridge`) closes windows whose monitor switched to
//! another runtime, starts / suspends the audio loopback worker, pushes 128-float spectrum
//! frames (60 Hz max), forwards desktop cursor events to Web pages and applies user pause /
//! Smart Pause.

use crate::commands::monitor::LiveMonitor;
use crate::desktop_host::{
    cursor_transitions, emit_loaded, hotplug_restore_ids, live_monitors_cached, monitor_geometries,
    CursorPoller, CursorSample,
};
use crate::host::{ActiveRuntime, MonitorRuntime, WallpaperHost, WebviewKind};
use parking_lot::Mutex;
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicU8, Ordering};
use std::sync::{Arc, LazyLock, OnceLock};
use std::time::{Duration, Instant};
use tauri::{AppHandle, Manager, WebviewUrl, WebviewWindowBuilder};
use truongpaper_platform::MonitorPlaybackPolicy;
use truongpaper_renderer::{
    audio_dispatch_js, cursor_event_js, pack_web_audio_frame, video_set_paused_js,
};
use truongpaper_we_formats::WeVirtualFileSystem;

const WEB_PLAYBACK_PRELOAD_JS: &str = include_str!("web-wallpaper-playback.js");

/// Minimum spacing of `__truongpaper_dispatch_audio` pushes (60 Hz).
pub const AUDIO_PUSH_INTERVAL: Duration = Duration::from_nanos(16_666_667);
/// Bridge tick while a webview wallpaper is playing / while idle.
const ACTIVE_TICK: Duration = Duration::from_millis(16);
const IDLE_TICK: Duration = Duration::from_millis(250);
/// Bridge tick while only Video windows (or paused pages) exist: keeps volume edits responsive.
/// Longest bridge sleep while windows exist but nothing is a live Web page: host changes wake
/// the bridge immediately, this only covers state without a signal (display sleep).
const WINDOW_TICK: Duration = Duration::from_secs(1);
const GEOMETRY_REFRESH: Duration = Duration::from_secs(5);
/// Grace period for a queued home navigation: a load that hangs or fails
/// without Finished past this is re-navigated (bridge 1b / reuse recovery).
/// Must stay >= `show`'s 12 s ready gate: re-navigating inside that window
/// would restart a load `show` is still legitimately waiting on (the load
/// handler's token/script retries run on the same clock), destroying a
/// load that would have finished inside its gate.
const HOME_LOAD_GRACE: Duration = Duration::from_secs(12);
/// Consecutive bridge `eval` failures on a *loaded* page that warrant a
/// crash probe (see the bridge's loaded-crash step): below this count a
/// failure is treated as transient (the existing dirty-retry re-dispatches
/// next pass); at it, one probe eval decides — a failed probe marks the
/// page not loaded so the home-retry path re-navigates it.
const LOADED_EVAL_CRASH_THRESHOLD: u32 = 3;
/// Harmless probe script for the loaded-crash check: no page state, no
/// token gate (wrapped like every bridge script), success only proves the
/// content process is alive and evaluating.
const CRASH_PROBE_JS: &str = "void 0;";
#[cfg(target_os = "macos")]
const REVEAL_DURATION: Duration = Duration::from_millis(210);
#[cfg(target_os = "macos")]
const STAGE_SCRIPT: &str = include_str!("wallpaper-stage.js");

// ---------------------------------------------------------------------------------------------
// Pure helpers (unit tested)
// ---------------------------------------------------------------------------------------------

/// `wallpaper-<monitor id>` with every character outside `[A-Za-z0-9_-]` replaced by `_`
/// (Tauri labels allow a restricted character set; monitor ids can be `\\.\DISPLAY1` or
/// `LG UltraFine #2`).
pub fn wallpaper_window_label(monitor_id: &str) -> String {
    let sanitized: String = monitor_id
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
                c
            } else {
                '_'
            }
        })
        .collect();
    format!("wallpaper-{sanitized}")
}

/// JS string literal for a host token (hex from `next_ready_token`, quoted for embedding).
fn token_js(token: &str) -> String {
    serde_json::to_string(token).unwrap_or_else(|_| "\"\"".into())
}

/// Script that pauses / resumes a webview wallpaper. The Web preload's host controls are
/// token-gated (`web-wallpaper-playback.js`), so the per-window token travels with the call;
/// Video host pages have no token gate.
pub fn pause_script(kind: WebviewKind, paused: bool, token: &str) -> String {
    match kind {
        WebviewKind::Video => video_set_paused_js(paused),
        WebviewKind::Web => {
            format!(
                "window.__truongpaper_set_paused?.({}, {paused});",
                token_js(token)
            )
        }
    }
}

/// `true` for the only pages a wallpaper window may navigate to: our own `wpe://localhost`
/// (`WKWebView`) and `http(s)://wpe.localhost` (`WebView2`) origins, plus `about:blank`.
///
/// `subframes_possible` widens this for engines whose navigation callback also fires for
/// iframes (`WKWebView`; `WebView2` only reports top-level navigations): ordinary web, `data:`
/// and `blob:` documents stay allowed there so embedded players keep working, while every other
/// scheme (`file:`, `tel:`, app-launching schemes) is refused.
/// `true` when `url` is on `host` at the *expected origin including port*:
/// the host must match and carry no non-default port. The JS guard
/// ([`WALLPAPER_ORIGIN_JS`]) compares `location.host`, which includes a
/// non-default port, so a host-only Rust check passed pages on
/// `wpe.localhost:<port>` that the in-page guard then no-opped — eval
/// still succeeded, and the foreign page was recorded loaded. `Url::port`
/// is `None` for an absent or scheme-default port (mirroring
/// `location.host`/`location.port` normalization), so this rejects
/// exactly the origins the JS guard rejects; the expected origins have
/// no port at all.
fn origin_host_allowed(url: &tauri::Url, host: &str) -> bool {
    url.host_str() == Some(host) && url.port().is_none()
}

fn wallpaper_navigation_allowed(url: &tauri::Url, subframes_possible: bool) -> bool {
    match url.scheme() {
        "wpe" => origin_host_allowed(url, "localhost"),
        "http" | "https" => subframes_possible || origin_host_allowed(url, "wpe.localhost"),
        "about" => url.as_str() == "about:blank",
        "data" | "blob" => subframes_possible,
        _ => false,
    }
}

/// `true` only for our own wallpaper origins — the strict form of
/// [`wallpaper_navigation_allowed`] with no subframe widening. This is the gate for running
/// backend scripts in a window: a top-level navigation to any other origin (possible on
/// WKWebView, whose navigation callback cannot tell embedded frames from the main frame)
/// must never receive property/audio dispatches meant for the wallpaper page.
fn wallpaper_origin_allowed(url: &tauri::Url) -> bool {
    match url.scheme() {
        "wpe" => origin_host_allowed(url, "localhost"),
        "http" | "https" => origin_host_allowed(url, "wpe.localhost"),
        _ => false,
    }
}

/// JS condition mirroring [`wallpaper_origin_allowed`] (including its port
/// check) at the page itself. Checked via `location.protocol`/`host`
/// rather than `location.origin`, which is opaque (`null`) for custom
/// schemes in some engines. `location.host` already carries a
/// non-default port where the engine exposes one; the explicit
/// `!location.port` keeps the expected-origin-including-port rule aligned
/// with the Rust side on engines whose custom-scheme `host` drops it.
const WALLPAPER_ORIGIN_JS: &str = "((location.protocol === 'wpe:' && location.host === 'localhost' && !location.port) || ((location.protocol === 'http:' || location.protocol === 'https:') && location.host === 'wpe.localhost' && !location.port))";

/// Wraps a backend script so it executes only on a wallpaper origin. This is the
/// enforcement point that travels with the script itself: even if a stale/foreign document
/// is current when the script arrives, it evaluates to a no-op there. All scripts sent to
/// wallpaper windows are plain statements, so block-wrapping is safe.
pub fn guarded_script(js: &str) -> String {
    format!("if ({WALLPAPER_ORIGIN_JS}) {{ {js} }}")
}

static NEXT_READY_TOKEN: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// A fresh, unguessable-enough token for one window's page-load handshake (hex only, so it
/// can be embedded in JS/URL text verbatim).
fn next_ready_token() -> String {
    let n = NEXT_READY_TOKEN.fetch_add(1, Ordering::Relaxed);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    format!(
        "{:x}{:x}{:x}",
        std::process::id(),
        nanos,
        n.wrapping_mul(0x9e37_79b9_7f4a_7c15)
    )
}

/// Initialization script (macOS) replacing the stage script's `__truongpaper_signal_ready`
/// with a token-carrying version of the same double-animation-frame signal. The token itself
/// is NOT embedded in this script's source: it lives in the closure and is handed over by
/// the backend (non-enumerable setter) once the page has loaded, so a page reading its own
/// init scripts learns nothing. A signal fired before the token arrives polls briefly for
/// it (the video host can signal before the load-finished callback runs). The signal stays
/// tied to this window's build, so a stale document's leftover signal cannot complete a
/// later load.
fn ready_token_script() -> String {
    // Mirrors the hardened stage-script twin (`wallpaper-stage.js`):
    // each scheduling leg (fallback timer / double-rAF) is attempted
    // independently under try/catch so one throwing leg cannot skip the
    // other, `scheduled` latches only after both legs were attempted and
    // at least one armed (neither armed throws for the host's retry), and
    // `sent` latches only AFTER the href assignment succeeds (a throwing
    // setter must not consume the one send behind the latch). Native
    // timers/frames are captured at script build (like the stage twin),
    // so the playback preload's later freeze-aware wraps of
    // `window.setTimeout`/`requestAnimationFrame` cannot strand this
    // handshake; and `scheduled` clears again once every armed attempt
    // has exhausted unsent (token poll exhausted, or the send threw), so
    // a host re-signal can re-arm instead of no-opping behind the latch.
    "(() => { let scheduled = false, sent = false, token = null, locked = false; \
     let nativeSetTimeout; \
     try { nativeSetTimeout = typeof setTimeout === 'function' ? setTimeout : undefined; } catch { nativeSetTimeout = undefined; } \
     let nativeRequestAnimationFrame; \
     try { nativeRequestAnimationFrame = typeof requestAnimationFrame === 'function' ? requestAnimationFrame : undefined; } catch { nativeRequestAnimationFrame = undefined; } \
     let tries = 0; let pendingAttempts = 0; \
     const noteAttemptExhausted = () => { \
       pendingAttempts = Math.max(0, pendingAttempts - 1); \
       if (!sent && pendingAttempts === 0) { scheduled = false; tries = 0; } \
     }; \
     const attemptSend = () => { \
       if (sent) { noteAttemptExhausted(); return; } \
       if (!token) { \
         if (++tries < 240) { \
           try { \
             if (typeof nativeSetTimeout !== 'function') throw new TypeError('setTimeout unavailable'); \
             nativeSetTimeout.call(window, attemptSend, 50); \
           } catch (err) { noteAttemptExhausted(); throw err; } \
           return; \
         } \
         noteAttemptExhausted(); \
         return; \
       } \
       try { \
         window.location.href = 'wpe://localhost/__truongpaper_ready__?t=' + token; \
       } catch (err) { noteAttemptExhausted(); throw err; } \
       sent = true; \
       noteAttemptExhausted(); \
     }; \
     const setToken = (t) => { if (!locked && typeof t === 'string' && t) { token = t; locked = true; } }; \
     try { Object.defineProperty(window, '__truongpaper_set_ready_token', \
       { configurable: false, writable: false, enumerable: false, value: setToken }); } \
     catch { window.__truongpaper_set_ready_token = setToken; } \
     window.__truongpaper_signal_ready = () => { \
       if (scheduled) return; \
       let firstError; let hasError = false; let armed = false; \
       pendingAttempts += 1; \
       try { \
         if (typeof nativeSetTimeout !== 'function') throw new TypeError('setTimeout unavailable'); \
         nativeSetTimeout.call(window, attemptSend, 200); armed = true; \
       } catch (err) { pendingAttempts = Math.max(0, pendingAttempts - 1); if (!hasError) { firstError = err; hasError = true; } } \
       pendingAttempts += 1; \
       try { \
         if (typeof nativeRequestAnimationFrame !== 'function') throw new TypeError('requestAnimationFrame unavailable'); \
         nativeRequestAnimationFrame.call(window, () => { \
           try { \
             if (typeof nativeRequestAnimationFrame !== 'function') throw new TypeError('requestAnimationFrame unavailable'); \
             nativeRequestAnimationFrame.call(window, attemptSend); \
           } catch (err) { noteAttemptExhausted(); throw err; } \
         }); \
         armed = true; \
       } catch (err) { pendingAttempts = Math.max(0, pendingAttempts - 1); if (!hasError) { firstError = err; hasError = true; } } \
       if (!armed) throw firstError; \
       scheduled = true; \
       if (!sent && pendingAttempts === 0) scheduled = false; \
     }; })();"
        .to_string()
}

/// Stable per-wallpaper key for webview storage isolation: FNV-1a over the wallpaper id,
/// expanded by a SplitMix64-style step into 16 bytes. All wallpaper windows share the
/// `wpe://localhost` / `wpe.localhost` origin, so a single shared data store would let one
/// wallpaper's persisted permission grants (which bypass the deny handler) apply to every
/// other wallpaper; keying the store (WebView2 data directory / WKWebView data-store
/// identifier) by wallpaper keeps grants inside the wallpaper that earned them.
fn wallpaper_data_key(wallpaper_id: &str) -> [u8; 16] {
    let mut hash =
        0xcbf2_9ce4_8422_2325u64 ^ (wallpaper_id.len() as u64).wrapping_mul(0x9e37_79b9_7f4a_7c15);
    for byte in wallpaper_id.bytes() {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    let mut out = [0u8; 16];
    let mut state = hash;
    for chunk in out.chunks_mut(8) {
        state = state.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = state;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^= z >> 31;
        chunk.copy_from_slice(&z.to_le_bytes()[..chunk.len()]);
    }
    out
}

#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
fn wallpaper_data_key_hex(wallpaper_id: &str) -> String {
    wallpaper_data_key(wallpaper_id)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// `true` for the ready-signal path on our origin, with or without a valid token. Such
/// navigations are always cancelled (they are a handshake, not a page); only
/// [`is_ready_signal`] additionally completes the handshake.
fn is_ready_path(url: &tauri::Url) -> bool {
    url.scheme() == "wpe"
        && origin_host_allowed(url, "localhost")
        && url.path() == "/__truongpaper_ready__"
}

/// `true` when `url` is this build's ready signal: our ready path carrying `token`.
fn is_ready_signal(url: &tauri::Url, token: &str) -> bool {
    url.scheme() == "wpe"
        && origin_host_allowed(url, "localhost")
        && url.path() == "/__truongpaper_ready__"
        && url.query_pairs().any(|(k, v)| k == "t" && v == token)
}

pub fn web_volume_script(volume: f32, muted: bool, token: &str) -> String {
    let level = if muted || !volume.is_finite() {
        0.0
    } else {
        volume.clamp(0.0, 1.0)
    };
    format!(
        "window.__truongpaper_set_volume?.({}, {level});",
        token_js(token)
    )
}

/// Pause state of one webview window as tracked by the bridge.
#[derive(Debug, Clone, PartialEq)]
pub struct WindowPauseState {
    pub monitor_id: String,
    pub label: String,
    pub kind: WebviewKind,
    /// The page finished loading (scripts can run).
    pub loaded: bool,
    /// Last pause state sent to the page (`None` = never sent since load).
    pub paused_sent: Option<bool>,
    /// Per-window host token gating the preload's controls (see `web-wallpaper-playback.js`).
    pub host_token: String,
    /// Page-load generation the snapshot was taken from (sent-state recording is
    /// gated on it still being current).
    pub load_generation: u64,
}

/// `(label, script, paused)` for every loaded window whose desired pause state differs from the
/// last one sent. `playing(monitor_id)` is the host's `monitor_should_render`.
pub fn plan_pause_updates(
    windows: &[WindowPauseState],
    playing: impl Fn(&str) -> bool,
) -> Vec<(String, String, bool)> {
    windows
        .iter()
        .filter(|w| w.loaded)
        .filter_map(|w| {
            let paused = !playing(&w.monitor_id);
            (w.paused_sent != Some(paused)).then(|| {
                (
                    w.label.clone(),
                    pause_script(w.kind, paused, &w.host_token),
                    paused,
                )
            })
        })
        .collect()
}

/// Volume state of one webview window as tracked by the bridge.
#[derive(Debug, Clone, PartialEq)]
pub struct WindowAudioState {
    pub monitor_id: String,
    pub label: String,
    pub kind: WebviewKind,
    pub loaded: bool,
    pub audio_sent: Option<String>,
    /// Per-window host token gating the preload's controls (see `web-wallpaper-playback.js`).
    pub host_token: String,
    /// Page-load generation the snapshot was taken from (see [`WindowPauseState`]).
    pub load_generation: u64,
}

/// Script that sets the sound of a webview wallpaper from its effective adjustments (volume
/// already scaled by the display volume, `muted` set for non-owners). `token` gates the Web
/// preload's controls; Video host pages ignore it.
pub fn audio_script(
    kind: WebviewKind,
    adjustments: &crate::models::UniversalAdjustments,
    token: &str,
) -> String {
    match kind {
        // Volume plus playback speed and picture controls; any change resends the script.
        WebviewKind::Web => {
            let picture = serde_json::json!({
                "playbackSpeed": adjustments.playback_speed,
                "zoom": adjustments.zoom,
                "offsetX": adjustments.offset_x,
                "offsetY": adjustments.offset_y,
                "brightness": adjustments.brightness,
                "contrast": adjustments.contrast,
                "saturation": adjustments.saturation,
                "hueShift": adjustments.hue_shift,
            });
            format!(
                "{}window.__truongpaper_apply_web_adjustments?.({}, {picture});",
                web_volume_script(adjustments.volume, adjustments.muted, token),
                token_js(token)
            )
        }
        WebviewKind::Video => serde_json::to_string(adjustments)
            .map_err(|e| e.to_string())
            .and_then(|json| truongpaper_renderer::video_adjustments_js(&json))
            .unwrap_or_else(|_| web_volume_script(0.0, true, token)),
    }
}

/// `(label, script)` for every loaded window whose desired sound differs from the last one sent.
pub fn plan_audio_updates(
    windows: &[WindowAudioState],
    adjustments: &HashMap<String, crate::models::UniversalAdjustments>,
) -> Vec<(String, String)> {
    windows
        .iter()
        .filter(|w| w.loaded)
        .filter_map(|w| {
            let script = audio_script(w.kind, adjustments.get(&w.monitor_id)?, &w.host_token);
            (w.audio_sent.as_deref() != Some(script.as_str())).then(|| (w.label.clone(), script))
        })
        .collect()
}

/// Rate limiter for the 60 Hz audio push.
#[derive(Debug, Clone, Default)]
pub struct AudioPushThrottle {
    last: Option<Instant>,
}

impl AudioPushThrottle {
    pub fn new() -> Self {
        Self::default()
    }

    /// `true` (and records `now`) when at least [`AUDIO_PUSH_INTERVAL`] passed since the last
    /// accepted push.
    pub fn ready(&mut self, now: Instant) -> bool {
        let ok = self
            .last
            .is_none_or(|t| now.saturating_duration_since(t) >= AUDIO_PUSH_INTERVAL);
        if ok {
            self.last = Some(now);
        }
        ok
    }
}

/// `true` when the host still wants `window` on its monitor.
fn window_matches_host(window: &WebWindow, rt: Option<&MonitorRuntime>) -> bool {
    rt.is_some_and(|rt| {
        rt.wallpaper_id.as_deref() == Some(window.wallpaper_id.as_str())
            && matches!(&rt.active, ActiveRuntime::Webview { kind, label, .. }
                if *kind == window.kind && *label == window.label)
    })
}

fn keep_outgoing_window(rt: Option<&MonitorRuntime>, has_renderer: bool) -> bool {
    rt.is_some_and(|rt| match &rt.active {
        // show() owns the handoff between desktop webviews on Mac.
        ActiveRuntime::Webview { .. } => cfg!(target_os = "macos"),
        ActiveRuntime::Photo { path: Some(_) } | ActiveRuntime::Scene(_) => {
            has_renderer && rt.generation != rt.presented_generation
        }
        _ => false,
    })
}

/// Logical rect `(x, y, width, height)` of a monitor.
pub type LogicalRect = (f64, f64, f64, f64);

/// What happens to one open wallpaper window after the display configuration changed.
#[derive(Debug, Clone, PartialEq)]
pub enum GeometryUpdate {
    /// Its monitor is gone: close the window (restored when the monitor comes back).
    /// Carries the planned incarnation's host token: a replacement window
    /// inserted under the same monitor id between planning and applying
    /// must not be closed by a stale plan.
    Close {
        monitor_id: String,
        host_token: String,
    },
    /// Move / resize it to the monitor's current rect and attach it to the desktop again.
    /// Carries the planned incarnation's host token like [`Self::Close`]: a
    /// replacement inserted under the same monitor id between planning and
    /// applying must not be moved/recorded by a stale plan.
    Place {
        monitor_id: String,
        host_token: String,
        logical: LogicalRect,
        physical: (i32, i32, u32, u32),
    },
}

/// Plans [`GeometryUpdate`]s for the open windows `(monitor id, current logical rect)`.
/// `force` places every window that still has a monitor (desktop surfaces were recreated);
/// otherwise only windows whose rect changed are placed. An empty `live` list (the monitor
/// query failed) changes nothing.
pub fn plan_geometry_updates(
    windows: &[(String, LogicalRect, String)],
    live: &[LiveMonitor],
    force: bool,
) -> Vec<GeometryUpdate> {
    if live.is_empty() {
        return Vec::new();
    }
    windows
        .iter()
        .filter_map(|(monitor_id, rect, host_token)| {
            let Some(m) = live.iter().find(|m| &m.id == monitor_id) else {
                return Some(GeometryUpdate::Close {
                    monitor_id: monitor_id.clone(),
                    host_token: host_token.clone(),
                });
            };
            let logical = m.logical_rect();
            (force || logical != *rect).then(|| GeometryUpdate::Place {
                monitor_id: monitor_id.clone(),
                host_token: host_token.clone(),
                logical,
                physical: (m.x, m.y, m.width, m.height),
            })
        })
        .collect()
}

/// `true` when the page should be suspended by the OS webview (WebView2 `TrySuspend`): the window
/// is covered by a fullscreen / maximized app or the display is asleep (`suspended`). A user
/// pause and Battery Saver keep the page alive: only the JS pause applies, so the frame stays
/// visible and resumes instantly.
pub fn os_suspend_wanted(policy: MonitorPlaybackPolicy, suspended: bool) -> bool {
    suspended
        || matches!(
            policy,
            MonitorPlaybackPolicy::PausedFullscreen
                | MonitorPlaybackPolicy::PausedMaximized
                | MonitorPlaybackPolicy::PausedDisplaySleep
        )
}

/// `(label, suspend)` for every loaded window whose OS-suspend state differs from the last one
/// applied. Input is `(label, loaded, wanted, applied)`.
pub fn plan_os_suspend(windows: &[(String, bool, bool, bool)]) -> Vec<(String, bool)> {
    windows
        .iter()
        .filter(|(_, loaded, wanted, applied)| *loaded && wanted != applied)
        .map(|(label, _, wanted, _)| (label.clone(), *wanted))
        .collect()
}

/// How often windows that should be awake get `Resume` + `SetIsVisible(true)` again (the safety
/// net for a suspend that raced with an uncover or failed half way).
const REASSERT_INTERVAL: Duration = Duration::from_secs(15);
/// A suspend that was not confirmed is not requested again for this long.
const SUSPEND_RETRY: Duration = Duration::from_secs(15);

/// Labels of loaded windows that must not be suspended or hidden. Input is
/// `(label, loaded, wanted)` where `wanted` is [`os_suspend_wanted`].
pub fn plan_reassert(windows: &[(String, bool, bool)]) -> Vec<String> {
    windows
        .iter()
        .filter(|(_, loaded, wanted)| *loaded && !*wanted)
        .map(|(label, _, _)| label.clone())
        .collect()
}

/// `true` when a suspend may be requested: none is pending or the retry delay has passed.
pub fn suspend_gate_open(not_before: Option<Instant>, now: Instant) -> bool {
    not_before.is_none_or(|t| now >= t)
}

/// Per-window outcome of the last queued suspend/resume closure: the closure runs
/// later on the main thread, so its result cannot be read synchronously after
/// dispatch — it records into this atomic and the bridge polls it each pass.
const SUSPEND_PENDING: u8 = 0;
const SUSPEND_OK: u8 = 1;
const SUSPEND_FAILED: u8 = 2;

/// Per window: sequence number of the last suspend / resume request (a late completion of an
/// older request is ignored), the earliest time the next suspend may be requested, the
/// queued closure's outcome atomic, whether that request was a suspend (`true`) or a
/// resume (`false`), and the earliest time the next resume may be requested (the
/// failed-resume backoff: a failed resume used to retry on every bridge pass).
type SuspendGate = (u64, Option<Instant>, Arc<AtomicU8>, bool, Option<Instant>);
static SUSPEND_GATE: LazyLock<Mutex<HashMap<String, SuspendGate>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

/// Whether a suspend request for `label` may go out now.
fn suspend_allowed(label: &str) -> bool {
    let gate = SUSPEND_GATE.lock();
    suspend_gate_open(gate.get(label).and_then(|g| g.1), Instant::now())
}

/// Whether a resume request for `label` may go out now (its failed-resume
/// backoff has elapsed).
fn resume_allowed(label: &str) -> bool {
    let gate = SUSPEND_GATE.lock();
    suspend_gate_open(gate.get(label).and_then(|g| g.4), Instant::now())
}

/// Resets the suspend gate for `label` at a fresh page load: clears both
/// backoffs (unconfirmed-suspend retry and failed-resume backoff) *and*
/// invalidates every pre-reload request — the sequence advances (so a late
/// `TrySuspend` completion for the old page fails `is_latest_suspend` and
/// cannot flip the new page's `os_suspended`) and the outcome atomic is
/// replaced with a fresh pending one (so a pre-reload failed-resume outcome
/// cannot be consumed by `sync_suspend_outcomes` and re-arm its backoff
/// against the fresh page, delaying its first resume).
fn clear_suspend_backoff(label: &str) {
    if let Some(entry) = SUSPEND_GATE.lock().get_mut(label) {
        entry.0 = entry.0.wrapping_add(1);
        entry.1 = None;
        entry.2 = Arc::new(AtomicU8::new(SUSPEND_PENDING));
        entry.3 = false;
        entry.4 = None;
    }
}

/// Registers a new request for `label` and returns its sequence number and outcome
/// atomic. A suspend closes the gate until its completion (or [`SUSPEND_RETRY`]); a
/// resume opens it.
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
fn next_suspend_request(label: &str, suspend: bool) -> (u64, Arc<AtomicU8>) {
    let mut gate = SUSPEND_GATE.lock();
    let outcome = Arc::new(AtomicU8::new(SUSPEND_PENDING));
    let entry = gate.entry(label.to_string()).or_insert_with(|| {
        (
            0,
            None,
            Arc::new(AtomicU8::new(SUSPEND_PENDING)),
            false,
            None,
        )
    });
    entry.0 += 1;
    entry.1 = suspend.then(|| Instant::now() + SUSPEND_RETRY);
    entry.2 = Arc::clone(&outcome);
    entry.3 = suspend;
    (entry.0, outcome)
}

/// Polls every window's queued suspend/resume outcome and applies confirmed
/// resumes to the recorded state (`os_suspended = false`): a resume closure only
/// *records* its result into the outcome atomic, and this sync is what turns it
/// into bridge state, one pass after the closure ran. A recorded failure leaves
/// the state untouched and reports `true` ("dirty") so the next pass replans the
/// retry (the gate still paces suspends). A started suspend (`OK` for a suspend
/// request) is not applied here — its `TrySuspend` completion callback confirms
/// the suspended state as before.
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
fn sync_suspend_outcomes() -> bool {
    let snapshot: Vec<(String, Arc<AtomicU8>, bool, u64)> = SUSPEND_GATE
        .lock()
        .iter()
        .map(|(label, (seq, _, outcome, suspend, _))| {
            (label.clone(), Arc::clone(outcome), *suspend, *seq)
        })
        .collect();
    let mut dirty = false;
    for (label, outcome, suspend, seq) in snapshot {
        let result = outcome.load(Ordering::Acquire);
        // Same currency check as the consume branch below: this snapshot may
        // predate a load-finish reset (or a newer request) that advanced the
        // sequence and replaced the outcome atomic. Applying its OK by label
        // alone would clear `os_suspended` on the fresh page after a newer
        // suspend already confirmed, delaying the re-suspend to the reassert
        // interval.
        let current = SUSPEND_GATE
            .lock()
            .get(&label)
            .is_some_and(|entry| entry.0 == seq && Arc::ptr_eq(&entry.2, &outcome));
        match result {
            SUSPEND_OK if !suspend && current => {
                if let Some(w) = WINDOWS.lock().values_mut().find(|w| w.label == label) {
                    w.os_suspended = false;
                }
            }
            SUSPEND_FAILED => dirty = true,
            _ => {}
        }
        // Clear every consumed outcome: a FAILED (or OK) left in the gate
        // re-dirtied every subsequent pass forever, and re-applied a stale
        // resume. A failed *resume* also arms its backoff timestamp, so the
        // retry is rate-limited instead of firing on every pass. Only the
        // still-latest request generation may do any of this: a load-finish
        // reset (or a newer request) advancing the sequence makes this
        // snapshot's outcome stale, and consuming it would re-arm the
        // failed-resume backoff against the fresh page.
        if result != SUSPEND_PENDING {
            let mut gate = SUSPEND_GATE.lock();
            if let Some(entry) = gate.get_mut(&label) {
                if entry.0 == seq && Arc::ptr_eq(&entry.2, &outcome) {
                    entry.2.store(SUSPEND_PENDING, Ordering::Release);
                    if result == SUSPEND_FAILED && !suspend {
                        entry.4 = Some(Instant::now() + SUSPEND_RETRY);
                    } else if result == SUSPEND_OK && !suspend {
                        entry.4 = None;
                    }
                }
            }
        }
    }
    dirty
}

/// Whether `seq` is still the newest request for `label`.
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
fn is_latest_suspend(label: &str, seq: u64) -> bool {
    SUSPEND_GATE.lock().get(label).is_some_and(|g| g.0 == seq)
}

/// Suspends (`true`) or resumes (`false`) the WebView2 of `label`. WebView2 only suspends a hidden
/// webview, so it is hidden first and shown again after the resume. Requests for one window go
/// through `with_webview` in order (main thread), each tagged with a sequence number so a late
/// `TrySuspend` completion cannot overwrite the state of a newer resume. The completion callback
/// records `os_suspended`. Other platforms: no-op (the JS pause is all that is applied there).
#[cfg(target_os = "windows")]
fn set_os_suspended(app: &AppHandle, label: &str, suspend: bool) {
    use webview2_com::Microsoft::Web::WebView2::Win32::ICoreWebView2_3;
    use webview2_com::TrySuspendCompletedHandler;
    use windows::core::Interface;

    // `with_webview` queues the closure on the main thread: its outcome cannot be
    // read back synchronously (the old `started_ok` read a flag the queued closure
    // had not set yet, so every call reported failure). The closure records its
    // result into the gate's outcome atomic instead, wakes the bridge, and the
    // bridge's per-pass sync (`sync_suspend_outcomes`) derives the recorded state
    // from it; this function therefore returns nothing.
    let Some(window) = app.get_webview_window(label) else {
        return;
    };
    let (seq, gate_outcome) = next_suspend_request(label, suspend);
    let outcome_flag = Arc::clone(&gate_outcome);
    let name = label.to_string();
    let result = window.with_webview(move |webview| unsafe {
        // Currency recheck at execution time, before touching the
        // controller: this closure sat in the main-thread queue while a
        // load-finish `clear_suspend_backoff` (or a newer request)
        // superseded its sequence. Executing anyway would hide/suspend
        // (or resume/show) the *fresh* page while the stale completion
        // checks below refuse to record it — `os_suspended` stays false
        // for a page that is actually suspended until the reassert
        // safety net replans it. A superseded request does nothing.
        if !is_latest_suspend(&name, seq) {
            return;
        }
        let record = |ok: bool| {
            if is_latest_suspend(&name, seq) {
                gate_outcome.store(
                    if ok { SUSPEND_OK } else { SUSPEND_FAILED },
                    Ordering::Release,
                );
            }
        };
        let controller = webview.controller();
        let Ok(core) = controller.CoreWebView2() else {
            tracing::debug!("webview {name}: CoreWebView2 unavailable (suspend={suspend})");
            record(false);
            wake_bridge();
            return;
        };
        let Ok(core3) = core.cast::<ICoreWebView2_3>() else {
            tracing::debug!("webview {name}: ICoreWebView2_3 unavailable (suspend={suspend})");
            record(false);
            wake_bridge();
            return;
        };
        if suspend {
            let hidden = controller.SetIsVisible(false);
            let done_name = name.clone();
            let handler = TrySuspendCompletedHandler::create(Box::new(move |result, suspended| {
                let ok = result.is_ok() && suspended;
                tracing::debug!(
                    "webview {done_name}: TrySuspend completed (ok={ok}, result={result:?})"
                );
                if is_latest_suspend(&done_name, seq) {
                    if let Some(w) = WINDOWS.lock().values_mut().find(|w| w.label == done_name) {
                        w.os_suspended = ok;
                    }
                    if !ok {
                        // Wake the bridge so the failed suspend is re-planned (and the
                        // reassert safety net runs) instead of waiting for an unrelated
                        // host change; the gate still paces the actual retry.
                        wake_bridge();
                    }
                }
                Ok(())
            }));
            let started = core3.TrySuspend(&handler);
            tracing::debug!(
                "webview {name}: SetIsVisible(false)={hidden:?} TrySuspend={started:?}"
            );
            record(started.is_ok());
            if started.is_err() {
                wake_bridge();
            }
        } else {
            let resumed = core3.Resume();
            let shown = controller.SetIsVisible(true);
            tracing::debug!("webview {name}: Resume={resumed:?} SetIsVisible(true)={shown:?}");
            let ok = resumed.is_ok() && shown.is_ok();
            record(ok);
            // Wake either way: success must reach the bridge's outcome sync (it
            // clears the recorded suspended state), failure must replan the retry.
            wake_bridge();
        }
    });
    if let Err(err) = result {
        tracing::debug!("webview suspend on {label} failed: {err}");
        // Same currency rule as the closure: never record a failure for a
        // request a load-finish reset or a newer request superseded (the
        // outcome atomic may still be the gate's current one when only the
        // sequence moved is impossible — both move together — but the
        // stale store must not arm a retry against the fresh page).
        if is_latest_suspend(label, seq) {
            outcome_flag.store(SUSPEND_FAILED, Ordering::Release);
        }
        wake_bridge();
    }
}

#[cfg(not(target_os = "windows"))]
fn set_os_suspended(_app: &AppHandle, _label: &str, _suspend: bool) {}

// ---------------------------------------------------------------------------------------------
// Window registry
// ---------------------------------------------------------------------------------------------

struct WebWindow {
    label: String,
    url: String,
    kind: WebviewKind,
    wallpaper_id: String,
    audio_reactive: bool,
    loaded: bool,
    /// macOS stage cover already removed for the current page load. Reset on
    /// every fresh load; set when a reveal dispatch succeeds, so recovery
    /// and reuse paths know whether another removable cover is up.
    revealed: bool,
    /// A navigation home is owed for this window (its load-handler
    /// navigation home exhausted retries, or a reuse-failure reload was
    /// queued): the bridge navigates home for it (it stays `!loaded`
    /// meanwhile). Cleared only when a load finishes successfully (the load
    /// handler), never when a navigation is merely queued — a queued
    /// navigation can still fail to load.
    awaiting_home: bool,
    /// The load generation for which a home navigation is already in
    /// flight (queued by the bridge, a load-handler failure branch, or a
    /// reuse-failure reload): the bridge must not restart that in-flight
    /// load. A load finishing bumps `load_generation`, which stale-matches
    /// this marker and re-arms the bridge retry if the load failed.
    home_queued_generation: Option<u64>,
    /// When the queued home navigation for `home_queued_generation` was
    /// dispatched: a load that hangs or fails without a finish past the
    /// grace period is re-navigated by the bridge instead of trusting the
    /// in-flight marker forever.
    home_queued_at: Option<Instant>,
    /// Consecutive Finished-failure home navigations (off-origin / token /
    /// scripts) inside the current grace window, and when the last one
    /// navigated: caps the load-handler's immediate re-navigation loop
    /// (see `home_after_finished_failure`) so repeated finished failures
    /// are paced by the bridge grace instead of spinning load-to-load.
    finished_home_failures: u32,
    finished_home_at: Option<Instant>,
    /// Load scripts of the *latest* spec applied to this window (updated on
    /// every reuse): a recovery reload's load handler delivers these, not
    /// the scripts captured when the window was built.
    on_load_scripts: Vec<String>,
    preview_ready_at: Instant,
    paused_sent: Option<bool>,
    /// Bumped on every page-load state reset (off-origin, token failure, fresh
    /// load): bridge sent-state recorded against an older generation must not
    /// land on the new page (the reset wins).
    load_generation: u64,
    /// Load generation `eval_failures` counts consecutive bridge `eval`
    /// failures for: a load-generation bump (every reset site) implicitly
    /// zeroes the streak on the next recorded outcome, so no reset site
    /// needs to touch it. A loaded page whose content process died fails
    /// every eval while staying `loaded`, which the home predicates
    /// (`!loaded`) can never recover — the bridge probes such a page at
    /// `LOADED_EVAL_CRASH_THRESHOLD` and marks it not loaded on a failed
    /// probe (see the bridge's loaded-crash step).
    eval_failure_generation: u64,
    /// Consecutive failed bridge `eval`s for `eval_failure_generation`
    /// (reset by any successful eval).
    eval_failures: u32,
    /// The OS webview is suspended (covered / hidden only, see [`os_suspend_wanted`]).
    os_suspended: bool,
    /// Last volume / mute script sent to the page (`None` = never sent since load).
    audio_sent: Option<String>,
    /// Logical rect of the window (its monitor's rect when it was last placed).
    logical: LogicalRect,
    /// CSS pixel size of the page (logical monitor size) for cursor coordinates.
    css_size: (f64, f64),
    last_cursor: Option<CursorSample>,
    /// Per-window token gating the preload's host controls (set after each page load).
    host_token: String,
}

/// Finished-failure home-navigation pacing streaks, keyed by window label
/// *outside* `WINDOWS`: a failure can land while the window has no entry
/// yet (pre-insert first load) or after its entry was removed, and a
/// streak tied to the entry reset with it — the pacing then never engaged
/// and the load-to-load re-navigation spun unpaced. Entries are dropped
/// on `destroy` (and on a successful load-finish).
static HOME_FAILURE_STREAK: LazyLock<Mutex<HashMap<String, (u32, Option<Instant>)>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

/// Forwarded scripts whose live eval failed, retried on the bridge's next
/// pass: recording them pre-eval (for recovery replay) must not also mean
/// "delivered" — a failed eval otherwise strands the live page without
/// the update until some later reload. `(label, host token, js)`; the
/// token recheck at retry keeps a replacement window from receiving a
/// stale incarnation's script.
static EVAL_RETRIES: LazyLock<Mutex<Vec<(String, String, String)>>> =
    LazyLock::new(|| Mutex::new(Vec::new()));

fn queue_eval_retry(label: &str, token: &str, js: &str) {
    let mut retries = EVAL_RETRIES.lock();
    let entry = (label.to_string(), token.to_string(), js.to_string());
    if retries.contains(&entry) {
        return;
    }
    if retries.len() >= 128 {
        retries.remove(0);
    }
    retries.push(entry);
}

static APP: OnceLock<AppHandle> = OnceLock::new();
/// The host, so page-load callbacks can wake the bridge.
static BRIDGE_HOST: OnceLock<Arc<WallpaperHost>> = OnceLock::new();

fn wake_bridge() {
    if let Some(host) = BRIDGE_HOST.get() {
        host.wake();
    }
}

/// How long the bridge sleeps between passes: 16 ms only while a Web page is live (cursor and
/// audio frames have no push signal), otherwise it waits for host changes.
pub fn bridge_wait(live_pages: bool, has_windows: bool) -> Duration {
    if live_pages {
        ACTIVE_TICK
    } else if has_windows {
        WINDOW_TICK
    } else {
        IDLE_TICK
    }
}
/// `monitor id -> window`.
static WINDOWS: LazyLock<Mutex<HashMap<String, WebWindow>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

/// Runs `js` in `window` only when the window is on a wallpaper origin: the Rust-side
/// check drops the common stale-page case outright (and a failed `url()` lookup outright
/// too — the origin is then unverifiable), and [`guarded_script`] re-checks at the page
/// itself (covering the race between the check and execution).
/// Returns whether the script was actually dispatched, so callers that record "sent" state
/// (bridge pause/audio) only record success: a swallowed failure used to leave the bridge
/// believing the page had the state while it kept the previous one forever.
fn eval_window(window: &tauri::WebviewWindow, js: &str) -> bool {
    // The origin gate is checked synchronously here: when the URL lookup fails the origin
    // cannot be verified, so report failure (callers that record "sent" state retry next
    // pass) instead of claiming a merely *queued* script was dispatched. Residual: a
    // token the page rejects in-page is unobservable from here — the token is handed over
    // on load-finish before the bridge wakes, and the in-page guard drops foreign pages.
    match window.url() {
        Ok(url) => {
            if !wallpaper_origin_allowed(&url) {
                tracing::debug!(
                    "not evaluating on {}: not a wallpaper origin ({url})",
                    window.label()
                );
                return false;
            }
        }
        Err(err) => {
            tracing::debug!(
                "url lookup on {} failed ({err}); not evaluating",
                window.label()
            );
            return false;
        }
    }
    match window.eval(guarded_script(js)) {
        Ok(()) => true,
        Err(err) => {
            tracing::debug!("eval on {} failed: {err}", window.label());
            false
        }
    }
}

/// The `(generation, consecutive-failure count)` after one recorded bridge
/// eval outcome: a generation mismatch (the page reloaded/reset since the
/// streak was counted) restarts the count from this outcome alone; a
/// success clears it. Pure; unit tested.
fn next_eval_failure_streak(
    tracked_generation: u64,
    failures: u32,
    generation: u64,
    ok: bool,
) -> (u64, u32) {
    if tracked_generation != generation {
        return (generation, if ok { 0 } else { 1 });
    }
    (generation, if ok { 0 } else { failures.saturating_add(1) })
}

/// Whether a registered window is a loaded-crash probe candidate: still
/// loaded, its failure streak counted against its current load generation,
/// and at the threshold. Pure; unit tested.
fn loaded_eval_crash_candidate(
    loaded: bool,
    tracked_generation: u64,
    generation: u64,
    failures: u32,
) -> bool {
    loaded && tracked_generation == generation && failures >= LOADED_EVAL_CRASH_THRESHOLD
}

/// Records one bridge `eval` outcome on the window's failure streak (see
/// `WebWindow::eval_failures`). Deliberately only in `eval` (the bridge /
/// forward dispatch path), not `eval_window`: load-handler evals already
/// recover through `home_after_finished_failure`, and counting them here
/// would strand a fresh page's streak from its token/script retries.
fn record_eval_outcome(label: &str, ok: bool) {
    let mut windows = WINDOWS.lock();
    if let Some(w) = windows.values_mut().find(|w| w.label == label) {
        let (generation, failures) = next_eval_failure_streak(
            w.eval_failure_generation,
            w.eval_failures,
            w.load_generation,
            ok,
        );
        w.eval_failure_generation = generation;
        w.eval_failures = failures;
    }
}

fn eval(app: &AppHandle, label: &str, js: &str) -> bool {
    let ok = app
        .get_webview_window(label)
        .is_some_and(|window| eval_window(&window, js));
    record_eval_outcome(label, ok);
    ok
}

/// Load-time eval with one immediate retry: at page-load finish the origin check can
/// still lose a transient URL-lookup race, and the token/load scripts have no later
/// retry point — a swallowed failure there strands the page tokenless forever.
fn eval_with_retry(window: &tauri::WebviewWindow, js: &str) -> bool {
    eval_window(window, js) || eval_window(window, js)
}

/// The reveal script removing the macOS stage cover (`wallpaper-stage.js`
/// conceals the root until reveal).
#[cfg(target_os = "macos")]
const REVEAL_JS: &str = "window.__truongpaper_reveal?.();";

/// Removes the macOS stage cover for a loaded page, checking the dispatch
/// result with one retry (like [`eval_with_retry`]): an unchecked failure
/// left the desktop permanently concealed because no later path dispatched
/// reveal again. Returns whether the reveal was dispatched.
#[cfg(target_os = "macos")]
fn reveal_window(window: &tauri::WebviewWindow) -> bool {
    let delivered = eval_with_retry(window, REVEAL_JS);
    if !delivered {
        tracing::warn!(
            "reveal eval on {} failed repeatedly; the page may stay concealed until it reloads",
            window.label()
        );
    }
    delivered
}

#[cfg(target_os = "macos")]
fn reveal_label(app: &AppHandle, label: &str) -> bool {
    app.get_webview_window(label)
        .is_some_and(|window| reveal_window(&window))
}

/// Marks the registered window `label` not loaded (fresh-page sent-state
/// reset) and wakes the bridge so the next pass replans against it.
/// Guarded by the caller's `(host_token, load_generation)` snapshot,
/// compared inside the lock: a reload or replacement landing between the
/// caller's currency check and this lock must not be marked not-loaded
/// (its sent-state reset and generation bump) by a failure that belongs
/// to the previous page.
fn mark_not_loaded(label: &str, expected_token: &str, expected_generation: u64) {
    if let Some(w) = WINDOWS.lock().values_mut().find(|w| {
        w.label == label
            && w.host_token == expected_token
            && w.load_generation == expected_generation
    }) {
        w.loaded = false;
        w.paused_sent = None;
        w.audio_sent = None;
        w.os_suspended = false;
        w.last_cursor = None;
        w.load_generation = w.load_generation.wrapping_add(1);
        // The load handler's navigation home exhausted its retries (this is
        // its only caller): flag the window so the bridge pass re-navigates
        // home for it instead of stranding it logged-only.
        w.awaiting_home = true;
        w.home_queued_generation = None;
        w.home_queued_at = None;
    }
    wake_bridge();
}

/// Records that a home navigation for `label`'s current load generation is
/// in flight (queued): the bridge must not restart that load, and
/// `awaiting_home` stays set until a load actually finishes (see the field).
fn mark_home_queued(label: &str) {
    if let Some(w) = WINDOWS.lock().values_mut().find(|w| w.label == label) {
        // A queued home navigation is owed until a load finishes
        // successfully (the load handler clears this there) or the recovery
        // lands on a terminal failed state (`mark_not_loaded`, which sets
        // it again for the bridge retry). Without this the bridge's 1b
        // filter (which keys on `awaiting_home`) skipped handler-queued
        // recoveries whose load then hung/failed without Finished.
        w.awaiting_home = true;
        w.home_queued_generation = Some(w.load_generation);
        w.home_queued_at = Some(Instant::now());
    }
}

/// Navigates a window back to its wallpaper page, retrying a transient
/// navigation failure a few times (the load handler runs outside any
/// supervisor that would notice a silently stranded foreign/tokenless page).
fn navigate_home(window: &tauri::WebviewWindow, home_url: &tauri::Url) -> bool {
    for attempt in 0..3 {
        match window.navigate(home_url.clone()) {
            Ok(()) => return true,
            Err(err) => {
                tracing::warn!(
                    "returning {} to its wallpaper page (attempt {}): {err}",
                    window.label(),
                    attempt + 1
                );
            }
        }
    }
    false
}

/// Home navigation after a *Finished* load failed (off-origin, token or
/// load scripts undeliverable), with backoff/cap pacing: the first
/// failures in a grace window navigate home immediately (the fresh load
/// re-runs the token/scripts), but a load that finishes-fails on every
/// attempt must not spin load-to-load re-navigating instantly — after
/// [`MAX_FINISHED_HOME_FAILURES`] such navigations inside
/// [`HOME_LOAD_GRACE`], further failures arm the bridge's grace-paced
/// retry instead (`awaiting_home` with the in-flight marker timestamped
/// at the last actual navigation, so the bridge re-navigates only once
/// the grace since that navigation has elapsed). A successful load
/// resets the streak (Finished handler).
fn home_after_finished_failure(window: &tauri::WebviewWindow, home_url: &tauri::Url) {
    let label = window.label();
    // Currency snapshot for the recheck after the navigation below: a load
    // starting/finishing (or a replacement) during it bumps the generation
    // (or changes the token), making this failure's streak writes stale.
    let currency_before = WINDOWS
        .lock()
        .values()
        .find(|w| w.label == label)
        .map(|w| (w.host_token.clone(), w.load_generation));
    // The streak lives outside `WINDOWS` (see `HOME_FAILURE_STREAK`): this
    // handler can run before the first-load entry is inserted or after it
    // was removed, and the pacing must survive both.
    let (streak, last_at) = HOME_FAILURE_STREAK
        .lock()
        .get(label)
        .copied()
        .unwrap_or_default();
    let within_grace = last_at.is_some_and(|at| at.elapsed() < HOME_LOAD_GRACE);
    if within_grace && streak >= MAX_FINISHED_HOME_FAILURES {
        // Paced out: stay not-loaded and home-awaiting, but keep the
        // grace anchor at the last real navigation — `mark_not_loaded`
        // would clear the marker and let the bridge restart the load on
        // its very next pass, bypassing the pacing entirely.
        //
        // Currency recheck under the same lock as the writes (mirroring
        // the post-navigation recheck below): a load starting/finishing
        // (or a replacement) since the entry snapshot above must not be
        // marked home-awaiting for this failure — its own handlers own
        // its state from here.
        {
            let mut windows = WINDOWS.lock();
            let currency_now = windows
                .values()
                .find(|w| w.label == label)
                .map(|w| (w.host_token.clone(), w.load_generation));
            if currency_before.is_some() && currency_now != currency_before {
                return;
            }
            if let Some(w) = windows.values_mut().find(|w| w.label == label) {
                w.awaiting_home = true;
                w.home_queued_generation = Some(w.load_generation);
                w.home_queued_at = last_at;
            }
        }
        wake_bridge();
        return;
    }
    let navigated = navigate_home(window, home_url);
    let currency_now = WINDOWS
        .lock()
        .values()
        .find(|w| w.label == label)
        .map(|w| (w.host_token.clone(), w.load_generation));
    if currency_before.is_some() && currency_now != currency_before {
        // The window's currency changed while navigating (a new load
        // started/finished, or a replacement took the label): inserting the
        // streak computed from the pre-navigation snapshot (or marking the
        // new page not-loaded) would corrupt the new page's state. The new
        // load's own handlers own its streak/state from here.
        return;
    }
    // Recompute from the streak entry as it stands now (another failure may
    // have updated it during the navigation), rather than inserting counts
    // derived from the stale snapshot read at entry.
    let at = Instant::now();
    let failures = {
        let mut streaks = HOME_FAILURE_STREAK.lock();
        let (current_streak, current_last) = streaks.get(label).copied().unwrap_or_default();
        let failures = if current_last.is_some_and(|last| last.elapsed() < HOME_LOAD_GRACE) {
            current_streak + 1
        } else {
            1
        };
        streaks.insert(label.to_string(), (failures, Some(at)));
        failures
    };
    if let Some(w) = WINDOWS.lock().values_mut().find(|w| w.label == label) {
        w.finished_home_failures = failures;
        w.finished_home_at = Some(at);
    }
    if navigated {
        mark_home_queued(label);
    } else {
        // Stay not loaded and dirty: the bridge replans this registered
        // window instead of stranding it logged-only. Pass the
        // post-navigation currency snapshot: the guard inside
        // `mark_not_loaded` rechecks it under the lock, closing the race
        // between that snapshot and the mutation. No entry at snapshot
        // time means nothing to mark (a window inserted since is a new
        // load whose own handlers own its state); still wake the bridge.
        match currency_now {
            Some((token, generation)) => {
                mark_not_loaded(label, &token, generation);
            }
            None => wake_bridge(),
        }
    }
}

/// Consecutive finished-failure home navigations allowed inside one
/// [`HOME_LOAD_GRACE`] window before the bridge grace pacing takes over
/// (matches `navigate_home`'s immediate retry count).
const MAX_FINISHED_HOME_FAILURES: u32 = 3;

fn destroy(app: &AppHandle, label: &str) {
    // Labels are unique per build, so a destroyed window's suspend gate would
    // otherwise accumulate in `SUSPEND_GATE` forever.
    SUSPEND_GATE.lock().remove(label);
    HOME_FAILURE_STREAK.lock().remove(label);
    // The window's host VFS registration goes too: every destroy path
    // (replacement, geometry close on disconnect, bridge stale cleanup,
    // shutdown) funnels through here, and labels are unique per build, so
    // no live window can still need this label's mount. (Build-failure
    // paths in `show` remove it directly as well; the bridge host is set
    // by `start` before any window exists.)
    if let Some(host) = BRIDGE_HOST.get() {
        host.prune_webview_vfs(&[label.to_string()]);
    }
    if let Some(window) = app.get_webview_window(label) {
        if let Err(err) = window.destroy() {
            tracing::warn!("closing wallpaper window {label}: {err}");
        }
    }
}

/// Destroys `label` only when no *different* window now owns it: a captured stale entry
/// (identified by its per-build `host_token`) must not destroy a replacement `show()`
/// inserted under the same label while the stale cleanup was in flight. An absent entry
/// (or the captured one) means the old window is still the current one to close.
fn destroy_if_still_current(app: &AppHandle, label: &str, captured_token: &str) {
    let replaced = WINDOWS
        .lock()
        .values()
        .any(|w| w.label == label && w.host_token != captured_token);
    if replaced {
        tracing::debug!("not destroying {label}: a replacement window owns the label now");
        return;
    }
    destroy(app, label);
}

/// What [`show`] creates for one monitor.
#[derive(Debug, Clone)]
pub struct WebviewSpec {
    pub monitor_id: String,
    pub kind: WebviewKind,
    pub wallpaper_id: String,
    /// `web_wallpaper_url` / `video_host_url` result.
    pub url: String,
    pub audio_reactive: bool,
    /// Sent after every page load: full property set (Web) / adjustments (Video).
    pub on_load_scripts: Vec<String>,
}

/// A consistent `(started, finished, loaded)` snapshot of one window-build's
/// load atomics, read sequence-lock style: the counters only ever increase
/// and `loaded` flips around their bumps, so two identical triple reads
/// cannot straddle a Started/Finished landing. A single non-atomic triple
/// read could bake in a Started/Finished pair that landed between the
/// reads (e.g. `loaded=false` recorded before a finish that the started/
/// finished reads then observe), stranding the window `loaded=false` with
/// no home retry owed — the bridge neither dispatches nor reloads it.
fn stable_load_snapshot(
    started: &std::sync::atomic::AtomicU64,
    finished: &std::sync::atomic::AtomicU64,
    loaded: &std::sync::atomic::AtomicBool,
) -> (u64, u64, bool) {
    use std::sync::atomic::Ordering;
    loop {
        let first = (
            started.load(Ordering::Acquire),
            finished.load(Ordering::Acquire),
            loaded.load(Ordering::Acquire),
        );
        let second = (
            started.load(Ordering::Acquire),
            finished.load(Ordering::Acquire),
            loaded.load(Ordering::Acquire),
        );
        if first == second {
            return second;
        }
    }
}

/// Whether a stable load triple owes a home retry (`awaiting_home` derivation
/// for the insert and its recheck in `show`): a load that started but has not
/// finished successfully (`started != finished`, `!loaded`) is owed one, and
/// so is a finished-but-failed load — `started == finished > 0` with
/// `!loaded` (e.g. the finish raced a new start's `loaded=false`, or the
/// finish failed its token/scripts/off-origin handling) — provided no home
/// navigation is already queued for it (`!home_queued`; a queued marker
/// stays authoritative and is not re-armed here). A never-started load
/// (`started == finished == 0`) owes nothing. Pure; unit tested.
fn awaiting_home_for_load(started: u64, finished: u64, loaded: bool, home_queued: bool) -> bool {
    !loaded && (started != finished || (started > 0 && !home_queued))
}

/// Creates (or reuses) the desktop webview window of `spec.monitor_id`. Fails when the monitor is
/// not connected (the window would otherwise land on another screen); the scheduler restores it
/// once the monitor is back.
pub async fn show(
    app: &AppHandle,
    host: &WallpaperHost,
    vfs: Arc<WeVirtualFileSystem>,
    spec: WebviewSpec,
    activate: impl FnOnce(String) -> Result<(), String>,
) -> Result<(), String> {
    let _ = APP.set(app.clone());
    let base_label = wallpaper_window_label(&spec.monitor_id);
    let url = tauri::Url::parse(&spec.url).map_err(|e| format!("invalid wallpaper URL: {e}"))?;
    let monitor = crate::commands::monitor::live_monitors(app)
        .into_iter()
        .find(|m| m.id == spec.monitor_id)
        .ok_or_else(|| format!("Monitor '{}' is not connected", spec.monitor_id))?;

    // Same wallpaper already open: just resend the scripts.
    // Capture the load generation (and reveal state) with the label: a reload
    // or replacement landing between this snapshot and the script evals /
    // `emit_loaded` below must not be treated as the snapshot page (the same
    // snapshot-token discipline the bridge uses for sent-state recording).
    let reuse = WINDOWS
        .lock()
        .get(&spec.monitor_id)
        .filter(|w| w.kind == spec.kind && w.wallpaper_id == spec.wallpaper_id && w.url == spec.url)
        .map(|w| (w.label.clone(), w.load_generation, w.revealed))
        .filter(|(label, _, _)| app.get_webview_window(label).is_some());
    if let Some((label, mut reuse_generation, reuse_revealed)) = reuse {
        host.set_webview_vfs(&label, &spec.wallpaper_id, vfs);
        activate(label.clone())?;
        if let Some(w) = WINDOWS.lock().get_mut(&spec.monitor_id) {
            // Only the snapshot instance: a replacement under the same
            // monitor id (different label) is not ours to reset. The load
            // *generation* must not gate this: `activate` above may have
            // started/bumped a load, and this spec's scripts are exactly
            // what that in-flight load's handler must deliver on finish —
            // skipping the update on a generation bump left the reload
            // running the previous spec's scripts.
            if w.label == label {
                // The page keeps its volume, but re-sent scripts may reset it: resend ours.
                w.audio_sent = None;
                // The reused window must follow the new spec's audio-reactivity
                // (the previous value was recorded for the earlier application).
                w.audio_reactive = spec.audio_reactive;
                // A reload triggered below (or by the bridge) must deliver
                // *this* spec's scripts, not the build-captured ones.
                w.on_load_scripts = spec.on_load_scripts.clone();
            }
        }
        // The store above already covers an *in-flight* reload: its load
        // handler reads the stored scripts at finish. But a reload that
        // *finished* (new generation, loaded) between the capture and the
        // store delivered the previous spec's scripts on its fresh page —
        // adopt its generation so the eval below re-delivers this spec's
        // scripts to that page instead of treating the reuse as a
        // generation mismatch and silently returning with the stale
        // scripts running.
        if let Some(w) = WINDOWS.lock().values().find(|w| w.label == label) {
            if w.loaded && w.load_generation != reuse_generation {
                reuse_generation = w.load_generation;
            }
        }
        // Same retry discipline as the load handler: a script that fails both
        // attempts marks the window not loaded and reloads home (the load
        // handler re-runs the scripts on the fresh page).
        // Re-check the snapshot before evaling: scripts sent into a page that
        // reloaded/replaced since the capture would be lost while
        // `scripts_delivered` claimed success (and `emit_loaded` below would
        // announce a page that never got them).
        let reuse_still_current = WINDOWS
            .lock()
            .values()
            .find(|w| w.label == label)
            .is_some_and(|w| w.load_generation == reuse_generation && w.loaded);
        let mut scripts_delivered = reuse_still_current;
        match app.get_webview_window(&label) {
            Some(window) if reuse_still_current => {
                // Adoption loop, like the load handler: a property forward
                // recorded+evaluated between these spec evals lands in the
                // stored history, and a later full-properties spec eval
                // would overwrite it on the live page while the history
                // claims the forward — stale vs history. Recheck the stored
                // history after each round and re-deliver the current set
                // when it changed during the evals, so the live page ends
                // on the recorded values. Only a fully delivered set loops:
                // a failed eval takes the reload-home path below instead.
                let mut delivered_scripts = spec.on_load_scripts.clone();
                let mut adoption_rounds = 0u32;
                loop {
                    adoption_rounds += 1;
                    let mut delivered = true;
                    for js in &delivered_scripts {
                        delivered &= eval_with_retry(&window, js);
                    }
                    scripts_delivered &= delivered;
                    if !delivered || adoption_rounds >= 8 {
                        break;
                    }
                    let current = WINDOWS
                        .lock()
                        .values()
                        .find(|w| w.label == label)
                        .map(|w| w.on_load_scripts.clone());
                    match current {
                        Some(current) if current != delivered_scripts => {
                            delivered_scripts = current;
                        }
                        _ => break,
                    }
                }
                // Final re-read after the cap, like the load handler: a
                // forward landing during the last capped round updated the
                // history after that round's delivery.
                if scripts_delivered && adoption_rounds >= 8 {
                    let current = WINDOWS
                        .lock()
                        .values()
                        .find(|w| w.label == label)
                        .map(|w| w.on_load_scripts.clone());
                    if let Some(current) = current {
                        if current != delivered_scripts {
                            delivered_scripts = current;
                            let mut delivered = true;
                            for js in &delivered_scripts {
                                delivered &= eval_with_retry(&window, js);
                            }
                            scripts_delivered &= delivered;
                        }
                    }
                }
            }
            Some(_) => {}
            None => scripts_delivered = false,
        }
        // And again after the evals, before success is claimed below: a load
        // completing during dispatch bumps the generation, and the load
        // handler re-delivers token + its own load scripts onto the fresh
        // page (the reload-home branch below re-runs this spec's scripts).
        scripts_delivered &= WINDOWS
            .lock()
            .values()
            .find(|w| w.label == label)
            .is_some_and(|w| w.load_generation == reuse_generation && w.loaded);
        if !scripts_delivered {
            tracing::warn!(
                "reused wallpaper window {label}: load scripts could not be delivered; \
                 marking it not loaded and reloading home"
            );
            // Recovery already in flight for this generation (a home
            // navigation queued and not yet finished): do not reset or
            // restart it. The load handler delivers this spec's scripts
            // (stored on the entry above) when that load finishes, and
            // the bridge's grace-period retry re-arms it if it hangs.
            // In flight only while still owed (`awaiting_home`) and within
            // the grace period: a queued load older than that is stale
            // (hung/failed without Finished), so fall through and
            // re-navigate instead of returning Ok into a stranded window.
            let recovery_in_flight = WINDOWS
                .lock()
                .values()
                .find(|w| w.label == label && w.load_generation == reuse_generation)
                .is_some_and(|w| {
                    w.awaiting_home
                        && w.home_queued_generation == Some(reuse_generation)
                        && w.home_queued_at
                            .is_some_and(|at| at.elapsed() < HOME_LOAD_GRACE)
                });
            if recovery_in_flight {
                return Ok(());
            }
            // Generation-gated reset: a fresh load completing during the
            // evals above bumped the generation and is already being handled
            // by the load handler (which delivers this spec's scripts from
            // the entry updated above) — resetting/navigating here would
            // clobber that fresh page. Only the still-current generation is
            // ours to reset and reload.
            let queued_generation = if let Some(w) = WINDOWS
                .lock()
                .values_mut()
                .find(|w| w.label == label && w.load_generation == reuse_generation)
            {
                w.loaded = false;
                w.paused_sent = None;
                w.audio_sent = None;
                w.os_suspended = false;
                w.last_cursor = None;
                w.load_generation = w.load_generation.wrapping_add(1);
                // The reload queued below owes the bridge a home load: flag
                // it (cleared by the load handler on load-finish) so a failed
                // recovery load is retried home instead of stranded. The
                // in-flight marker is recorded only after the navigation
                // below actually succeeds — setting it here stranded the
                // window when the navigate failed (bridge retry skipped
                // the marked generation forever).
                w.awaiting_home = true;
                w.home_queued_generation = None;
                w.home_queued_at = None;
                Some(w.load_generation)
            } else {
                None
            };
            let Some(queued_generation) = queued_generation else {
                // Distinguish why the snapshot generation is gone: the
                // entry still present means a fresh load bumped the
                // generation and its handler is delivering these scripts
                // (retry/Ok) — but a *removed* entry means the reused
                // window is gone, and reporting Ok would strand the
                // monitor not-loaded with no rebuild queued.
                if WINDOWS.lock().values().any(|w| w.label == label) {
                    return Ok(());
                }
                return Err(format!(
                    "wallpaper window {label} is no longer available (not loaded)"
                ));
            };
            wake_bridge();
            match app.get_webview_window(&label) {
                Some(window) => {
                    if let Err(err) = window.navigate(url.clone()) {
                        // No reload is coming to recover this window: leave
                        // the in-flight marker clear so the bridge retries
                        // home, and surface the failure to the caller (the
                        // window stays visibly not-loaded above) instead of
                        // reporting a successful show.
                        tracing::warn!("returning {label} to its wallpaper page: {err}");
                        return Err(format!("could not reload wallpaper window {label}: {err}"));
                    }
                }
                // The reused window vanished between the reuse check and the
                // reload: reporting Ok would strand the monitor not-loaded
                // with no rebuild queued — surface it so the caller rebuilds.
                None => {
                    return Err(format!(
                        "wallpaper window {label} is no longer available (not loaded)"
                    ));
                }
            }
            // Navigation queued: only now record the in-flight generation
            // (still current — a load starting meanwhile bumps it).
            if let Some(w) = WINDOWS
                .lock()
                .values_mut()
                .find(|w| w.label == label && w.load_generation == queued_generation)
            {
                w.home_queued_generation = Some(queued_generation);
                w.home_queued_at = Some(Instant::now());
            }
            return Ok(());
        }
        // Reveal covers reuse too, not only new builds: a recovered (or
        // never-revealed) page is still concealed when this path is reached.
        #[cfg(target_os = "macos")]
        if !reuse_revealed && reveal_label(app, &label) {
            if let Some(w) = WINDOWS
                .lock()
                .values_mut()
                .find(|w| w.label == label && w.load_generation == reuse_generation)
            {
                w.revealed = true;
            }
        }
        // Recheck after the reveal eval above: a reload completing during
        // it bumps the generation, and announcing loaded for the snapshot
        // page would credit a page that is no longer showing. The new
        // load's handler performs its own reveal + emit on finish.
        let still_current = WINDOWS
            .lock()
            .values()
            .find(|w| w.label == label && w.load_generation == reuse_generation)
            .is_some_and(|w| w.loaded);
        if still_current {
            emit_loaded(app, &spec.monitor_id, Some(spec.wallpaper_id.clone()));
            wake_bridge();
        }
        return Ok(());
    }

    // Every build gets a fresh label and the previous window is only destroyed after the
    // replacement built and activated successfully (below): a build/activate failure
    // keeps the old wallpaper on screen instead of leaving the display bare. (Previously
    // non-macOS destroyed the old window *before* building — it needed the label free —
    // so any failure after that point lost the old wallpaper too. Labels are stored per
    // runtime/window entry and never matched against `base_label` elsewhere, so the
    // unique suffix is safe on every platform.)
    let label = {
        static NEXT_WINDOW: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        format!(
            "{base_label}-{}",
            NEXT_WINDOW.fetch_add(1, Ordering::Relaxed)
        )
    };

    let (lx, ly, lw, lh) = monitor.logical_rect();

    let load_label = label.clone();
    let load_scripts = spec.on_load_scripts.clone();
    let loaded = Arc::new(AtomicBool::new(false));
    let page_loaded = loaded.clone();
    // Atomic load-start sequence for the window inserted below: a Started
    // landing before (or during) the insert (no `WINDOWS` entry yet) must
    // survive it as `awaiting_home` (see the insert), not be lost with the
    // lookup. A boolean loses a Started+Finished pair landing during the
    // insert; the sequence (bumped per Started, with the last Finished
    // start recorded separately) does not.
    let load_started = Arc::new(AtomicU64::new(0));
    let page_started = load_started.clone();
    let load_finished = Arc::new(AtomicU64::new(0));
    let page_finished = load_finished.clone();
    let kind = spec.kind;
    // Per-window token gating the preload's host controls; handed to the page closure after
    // each load finishes (see the page-load handler) and sent with every bridge script.
    let host_token = next_ready_token();
    let load_host_token = host_token.clone();
    let home_url = url.clone();
    #[cfg(target_os = "macos")]
    let ready_token = next_ready_token();
    #[cfg(target_os = "macos")]
    let ready_token_signal = ready_token.clone();
    let mut builder = WebviewWindowBuilder::new(app, &label, WebviewUrl::CustomProtocol(url))
        // Wallpaper pages are untrusted: no popups or extra windows.
        .on_new_window(|_, _| tauri::webview::NewWindowResponse::Deny)
        // Deny every permission prompt (camera/mic/geolocation/notifications/…) instead of
        // letting the platform ask the user or use a persisted grant silently. Note the
        // documented limit: a permission already allowed persistently for this wallpaper's
        // own data store bypasses the handler (the store is per-wallpaper, so grants cannot
        // leak across wallpapers that share the origin — see `wallpaper_data_key`); the
        // handler stays the deny path for every new request.
        .on_permission_request(|_, _| tauri::webview::PermissionResponse::Deny)
        // No downloads: a wallpaper page must never escape into a download manager or a
        // file of its choosing on disk (`false` cancels the download on Requested).
        .on_download(|_, _| false)
        .title("TruongPaper Wallpaper")
        .decorations(false)
        .skip_taskbar(true)
        .focused(false)
        .resizable(false)
        .shadow(false)
        .visible(false)
        .position(lx, ly)
        .inner_size(lw, lh)
        .on_page_load(move |window, payload| {
            if payload.event() == tauri::webview::PageLoadEvent::Started {
                // Any load start bumps the generation: snapshots recorded
                // against the dying page must not land on the new one, and
                // a home navigation queued for the old generation is
                // superseded by this load actually starting. EVERY started
                // load (home-awaiting or spontaneous/page-initiated) clears
                // the stale loaded/sent state — the dying page is gone, so
                // dispatching token-gated scripts into it (or claiming the
                // new page loaded) is wrong — and re-arms the watchdog
                // (`awaiting_home` + in-flight marker with a fresh grace
                // timestamp): a load that now hangs without Finished
                // still gets the bridge's timed retry, which keys on
                // `awaiting_home` and would otherwise miss a spontaneous
                // reload entirely. A load that finishes clears
                // `awaiting_home` in the Finished handler below.
                page_started.fetch_add(1, Ordering::AcqRel);
                page_loaded.store(false, Ordering::Release);
                // Invalidate every suspend request queued against the dying
                // page, exactly like the load-finish reset below: without the
                // sequence bump a queued suspend closure passes its
                // execution-time `is_latest_suspend` recheck, hides and
                // TrySuspends this still-loading page, and the finish then
                // clears `os_suspended` over a controller that is actually
                // suspended (black until the reassert safety net replans).
                clear_suspend_backoff(&load_label);
                if let Some(w) = WINDOWS.lock().values_mut().find(|w| w.label == load_label) {
                    w.load_generation = w.load_generation.wrapping_add(1);
                    w.loaded = false;
                    w.paused_sent = None;
                    w.audio_sent = None;
                    w.os_suspended = false;
                    w.last_cursor = None;
                    w.revealed = false;
                    w.awaiting_home = true;
                    w.home_queued_generation = Some(w.load_generation);
                    w.home_queued_at = Some(Instant::now());
                }
                // Wake the bridge so its next pass re-evaluates the
                // home-queued generation against the bumped load generation
                // (the timed retry after the grace period keys on this).
                wake_bridge();
                return;
            }
            if payload.event() != tauri::webview::PageLoadEvent::Finished {
                return;
            }
            // A finished load on a foreign origin is not our wallpaper page (top-level
            // navigation away, stale document): it gets no load scripts, no ready signal,
            // and the bridge never marks the window loaded for it. Whether or not this
            // window had finished a good load before (WKWebView's navigation callback
            // cannot tell main frame from subframe, so the macOS gate cannot block
            // top-level escapes — WebView2's can and does), clear the loaded state so the
            // bridge stops dispatching to the foreign page, and navigate back home so the
            // wallpaper recovers instead of leaving a foreign page on the desktop. A
            // window whose very first load finished off-origin recovers the same way.
            if !wallpaper_origin_allowed(payload.url()) {
                tracing::debug!(
                    "page load on {} finished off-origin ({}); not dispatching",
                    window.label(),
                    payload.url()
                );
                page_loaded.store(false, Ordering::Release);
                if let Some(w) = WINDOWS.lock().values_mut().find(|w| w.label == load_label) {
                    w.loaded = false;
                    w.paused_sent = None;
                    w.audio_sent = None;
                    w.os_suspended = false;
                    w.last_cursor = None;
                    w.load_generation = w.load_generation.wrapping_add(1);
                }
                wake_bridge();
                home_after_finished_failure(&window, &home_url);
                return;
            }
            // Hand the page its host token before anything wakes the bridge: bridge scripts
            // are token-gated and would be ignored until the token lands. A token eval
            // that still fails after one retry surfaces as not-loaded (the bridge must
            // not dispatch token-gated scripts into a page that never got its token,
            // and the load scripts must not run ahead of it).
            let mut token_delivered = true;
            if kind == WebviewKind::Web {
                token_delivered &= eval_with_retry(
                    &window,
                    &format!(
                        "window.__truongpaper_set_host_token?.({});",
                        token_js(&load_host_token)
                    ),
                );
            }
            #[cfg(target_os = "macos")]
            {
                token_delivered &= eval_with_retry(
                    &window,
                    &format!(
                        "window.__truongpaper_set_ready_token?.({});",
                        token_js(&ready_token_signal)
                    ),
                );
            }
            if !token_delivered {
                tracing::warn!(
                    "page load on {} finished but its host token could not be delivered; \
                     marking it not loaded and reloading home",
                    window.label()
                );
                page_loaded.store(false, Ordering::Release);
                if let Some(w) = WINDOWS.lock().values_mut().find(|w| w.label == load_label) {
                    w.loaded = false;
                    w.paused_sent = None;
                    w.audio_sent = None;
                    w.os_suspended = false;
                    w.last_cursor = None;
                    w.load_generation = w.load_generation.wrapping_add(1);
                }
                wake_bridge();
                // Reload home (like the off-origin path above): the token arrives
                // via the init script, so a fresh load can deliver it — leaving
                // the tokenless page loaded-but-not-loaded strands it forever.
                home_after_finished_failure(&window, &home_url);
                return;
            }
            // Load scripts that still fail after the retry are not stranded
            // loaded-but-unconfigured: mark not loaded and reload home (like
            // the token path), so a fresh load re-runs them. The loaded flag
            // and the bridge wake happen only *after* the scripts succeed
            // (below): setting them here let a bridge pass dispatch pause/
            // audio state into a page that had not yet received its load
            // scripts (e.g. the silent on-load adjustments).
            // Latest spec's scripts for an already-registered window (a reuse
            // updated them; recovery reloads must not re-run the scripts the
            // window was originally built with). The first load has no entry
            // yet and uses the build-captured scripts.
            let mut handler_scripts = WINDOWS
                .lock()
                .values()
                .find(|w| w.label == load_label)
                .map(|w| w.on_load_scripts.clone())
                .unwrap_or_else(|| load_scripts.clone());
            // A reuse landing *during* the eval loop updates the stored
            // scripts (adopting the reuse store): recheck after the loop
            // and redeliver when they changed, or this fresh page runs
            // the previous spec's scripts while the reuse's own delivery
            // went to the dying page. Only a fully delivered set loops —
            // a failed eval takes the reload-home path below instead.
            let mut scripts_delivered;
            // Bounded adoption: a reuse landing during every eval round
            // would otherwise loop forever re-delivering scripts. After
            // the cap, mark loaded with the latest store in `WINDOWS`
            // (the reuse's own delivery/replay covers the newest spec);
            // the delivered set is the last fully evaled round.
            let mut adoption_rounds = 0u32;
            loop {
                adoption_rounds += 1;
                let mut delivered = true;
                for js in &handler_scripts {
                    delivered &= eval_with_retry(&window, js);
                }
                scripts_delivered = delivered;
                if !delivered || adoption_rounds >= 8 {
                    break;
                }
                let current = WINDOWS
                    .lock()
                    .values()
                    .find(|w| w.label == load_label)
                    .map(|w| w.on_load_scripts.clone());
                match current {
                    Some(current) if current != handler_scripts => {
                        handler_scripts = current;
                    }
                    _ => break,
                }
            }
            // Final re-read after the cap: a reuse landing during the last
            // capped round updated the store after that round's delivery, so
            // one last bounded round delivers the latest scripts to this
            // page instead of marking it loaded on the stale set.
            if scripts_delivered && adoption_rounds >= 8 {
                let current = WINDOWS
                    .lock()
                    .values()
                    .find(|w| w.label == load_label)
                    .map(|w| w.on_load_scripts.clone());
                if let Some(current) = current {
                    if current != handler_scripts {
                        handler_scripts = current;
                        let mut delivered = true;
                        for js in &handler_scripts {
                            delivered &= eval_with_retry(&window, js);
                        }
                        scripts_delivered = delivered;
                    }
                }
            }
            // Forward a spec stored *during* the delivery above, then mark
            // loaded — atomically. A reuse landing after the last re-read
            // (or during the final capped round's evals) updates the stored
            // scripts and returns Ok expecting this handler to deliver them
            // on the fresh page; marking loaded with the snapshot set would
            // strand the newest spec's scripts until the next reload. The
            // check-and-mark therefore happens under the `WINDOWS` lock the
            // reuse store also takes: a store landing before the mark is
            // caught here and forwarded (bounded rounds; at the cap the
            // reload-home path below re-reads the newest store on a fresh
            // load instead of marking loaded on a stale set), while a store
            // landing after the mark is re-delivered by the reuse itself,
            // which adopts the loaded generation and evals directly.
            let mut forward_rounds = 0u32;
            loop {
                if !scripts_delivered {
                    tracing::warn!(
                        "page load on {} finished but its load scripts could not be delivered; \
                         marking it not loaded and reloading home",
                        window.label()
                    );
                    page_loaded.store(false, Ordering::Release);
                    if let Some(w) = WINDOWS.lock().values_mut().find(|w| w.label == load_label) {
                        w.loaded = false;
                        w.paused_sent = None;
                        w.audio_sent = None;
                        w.os_suspended = false;
                        w.last_cursor = None;
                        w.load_generation = w.load_generation.wrapping_add(1);
                    }
                    wake_bridge();
                    home_after_finished_failure(&window, &home_url);
                    return;
                }
                let mut newest_scripts: Option<Vec<String>> = None;
                {
                    let mut windows = WINDOWS.lock();
                    match windows.values_mut().find(|w| w.label == load_label) {
                        Some(w) if w.on_load_scripts != handler_scripts => {
                            newest_scripts = Some(w.on_load_scripts.clone());
                        }
                        Some(w) => {
                            w.loaded = true;
                            // Fresh page: its stage cover is up again (reveal pending) and
                            // no bridge home navigation is owed for it any more. This
                            // load-finish is where `awaiting_home` clears (never at
                            // navigation-queue time).
                            w.revealed = false;
                            w.awaiting_home = false;
                            w.home_queued_generation = None;
                            w.home_queued_at = None;
                            w.finished_home_failures = 0;
                            w.finished_home_at = None;
                            // The bridge re-sends the pause and audio state for the fresh page.
                            w.paused_sent = None;
                            w.audio_sent = None;
                            w.os_suspended = false;
                            // Fresh page: cursor transitions restart from no known position, or
                            // the enter edge is computed against the previous page's cursor.
                            w.last_cursor = None;
                            w.load_generation = w.load_generation.wrapping_add(1);
                        }
                        None => {}
                    }
                }
                let Some(newest) = newest_scripts else {
                    break;
                };
                forward_rounds += 1;
                if forward_rounds > 8 {
                    scripts_delivered = false;
                    continue;
                }
                handler_scripts = newest;
                let mut delivered = true;
                for js in &handler_scripts {
                    delivered &= eval_with_retry(&window, js);
                }
                scripts_delivered = delivered;
            }
            // Ready means token *and* load scripts delivered: only now may the
            // non-macOS gate in `show` (and anything reading this flag) treat the
            // page as loaded. Setting it at load-finish, before the token/scripts
            // below, passed that gate for a page that then failed both.
            // Record the finish before `loaded`: a stable-triple reader that
            // observes `loaded=true` (Release/Acquire pair) then also
            // observes the finished counter that precedes it in program
            // order, never a loaded-but-unfinished torn triple.
            page_finished.store(page_started.load(Ordering::Acquire), Ordering::Release);
            page_loaded.store(true, Ordering::Release);
            // Any successful finish clears the pacing streak, even a
            // pre-insert first load whose handler found no `WINDOWS`
            // entry yet (the streak lives outside it): tying the clear
            // to the entry block below left pre-insert failures pacing
            // a page that had since loaded fine.
            HOME_FAILURE_STREAK.lock().remove(&load_label);
            clear_suspend_backoff(&load_label);
            wake_bridge();
            // A recovered load of an already-registered window (the reuse and
            // token/scripts failure paths above navigate home and land here):
            // announce it, since the `show` that dispatched the recovery returned
            // without emitting (or is the original build, which emits itself for
            // a first load — no registry entry exists yet then, so no duplicate).
            // Extract the entry first and drop the guard before any handler
            // work: an `if let` scrutinee temporary lives through the whole
            // consequent on edition 2021, and the macOS reveal below
            // re-locks the non-reentrant `WINDOWS` — holding the guard
            // across it self-deadlocks.
            let recovered_entry = {
                WINDOWS
                    .lock()
                    .iter()
                    .find(|(_, w)| w.label == load_label)
                    .map(|(id, w)| (id.clone(), w.wallpaper_id.clone(), w.load_generation))
            };
            if let Some((monitor_id, wallpaper_id, generation)) = recovered_entry {
                emit_loaded(window.app_handle(), &monitor_id, Some(wallpaper_id));
                // Recovery loads are loaded paths too: the fresh page's stage
                // cover must come down here as well, not only on the new-build
                // path in `show` (which never runs for a recovered window).
                // Generation-tagged like the other reveal recordings: only
                // mark revealed if this load is still the current one when
                // the eval completes.
                #[cfg(target_os = "macos")]
                if reveal_window(&window) {
                    if let Some(w) = WINDOWS
                        .lock()
                        .values_mut()
                        .find(|w| w.label == load_label && w.load_generation == generation)
                    {
                        w.revealed = true;
                    }
                }
            }
            #[cfg(target_os = "macos")]
            if kind == WebviewKind::Web {
                // The result is not ignored: a failed signal eval is retried
                // here, and `show`'s ready gate keeps polling/retrying within
                // its timeout instead of destroying this loaded window on a
                // single eval failure.
                let mut signalled = false;
                for _ in 0..3 {
                    signalled = eval_with_retry(&window, "window.__truongpaper_signal_ready?.()");
                    if signalled {
                        break;
                    }
                }
                if !signalled {
                    tracing::warn!(
                        "ready signal eval on {} failed repeatedly; \
                         the show gate will keep retrying it",
                        window.label()
                    );
                }
            }
        });
    #[cfg(target_os = "macos")]
    let (ready_sender, ready) = tokio::sync::oneshot::channel();
    #[cfg(target_os = "macos")]
    {
        let ready_sender = Mutex::new(Some(ready_sender));
        let nav_token = ready_token.clone();
        builder = builder
            .transparent(true)
            // Per-wallpaper WKWebView data store: persisted permission grants are keyed by
            // origin, and every wallpaper shares `wpe://localhost`, so one shared store
            // would apply one wallpaper's grants to all others.
            .data_store_identifier(wallpaper_data_key(&spec.wallpaper_id))
            // Origin-guarded like the Web preload: on a foreign page these must not install.
            .initialization_script(guarded_script(STAGE_SCRIPT))
            // After the stage script: swaps its tokenless ready signal for this build's
            // token-carrying one (see `ready_token_script`).
            .initialization_script(guarded_script(&ready_token_script()))
            .on_navigation(move |url| {
                if is_ready_path(url) {
                    // Always cancel the handshake navigation; only this build's token
                    // completes it, so a stale page's signal cannot ready a later load.
                    if is_ready_signal(url, &nav_token) {
                        if let Some(sender) = ready_sender.lock().take() {
                            let _ = sender.send(());
                        }
                    }
                    return false;
                }
                wallpaper_navigation_allowed(url, true)
            });
    }
    // WebView2 reports top-level navigations only, so the strict form applies.
    #[cfg(not(target_os = "macos"))]
    {
        builder = builder.on_navigation(|url| wallpaper_navigation_allowed(url, false));
    }
    if spec.kind == WebviewKind::Web {
        // One combined, origin-guarded initialization script: the preload hooks must never
        // install on a foreign page the window navigated to (see `guarded_script`). The
        // per-window host token rides *inside* this init script (runs before any page
        // script): the preload consumes and deletes it during its own init, locking its
        // setter to the backend token before page code can call it — closing the
        // first-set-wins race the load-finish eval delivery had (see the preload).
        builder = builder.initialization_script(guarded_script(&format!(
            "window.__truongpaper_injected_host_token = {};\n{WEB_PLAYBACK_PRELOAD_JS}\n{}",
            token_js(&host_token),
            truongpaper_platform::WEB_WALLPAPER_PRELOAD_JS
        )));
    }
    #[cfg(target_os = "windows")]
    {
        // Webviews with different browser arguments need their own data directory.
        builder = builder
            .additional_browser_args(truongpaper_platform::WEBVIEW2_WALLPAPER_BROWSER_ARGS)
            // WebView2 paints white until the page draws; black blends with the wallpaper.
            .background_color(tauri::window::Color(0, 0, 0, 255));
        // Per-wallpaper WebView2 profile under the app data folder (Local AppData; see
        // `lib.rs::data_dir`): persisted permission grants are per-origin and every
        // wallpaper shares `wpe.localhost`, so a shared profile would let one wallpaper's
        // grants apply to all others (see `wallpaper_data_key`).
        if let Some(state) = app.try_state::<crate::state::AppState>() {
            builder = builder.data_directory(
                state
                    .app_data_dir
                    .join("wallpaper-webview")
                    .join(wallpaper_data_key_hex(&spec.wallpaper_id)),
            );
        }
    }
    host.set_webview_vfs(&label, &spec.wallpaper_id, vfs);
    let window = match builder.build() {
        Ok(window) => window,
        Err(error) => {
            host.remove_webview_vfs(&label);
            return Err(format!("could not open the wallpaper window: {error}"));
        }
    };

    let physical = (monitor.x, monitor.y, monitor.width, monitor.height);
    #[cfg(target_os = "macos")]
    {
        attach_to_desktop(app, window.clone(), physical);
        // Poll the ready handshake within the timeout instead of one shot:
        // a single failed ready-signal eval (load handler) must not destroy
        // an otherwise loaded window, so while the page is loaded the
        // signal is re-evaled each slice. Only a page that never loaded at
        // all (token/scripts never landed) fails the build.
        let mut ready = ready;
        let deadline = Instant::now() + Duration::from_secs(12);
        let mut handshake = false;
        while Instant::now() < deadline {
            match tokio::time::timeout(Duration::from_millis(250), &mut ready).await {
                Ok(Ok(())) => {
                    handshake = true;
                    break;
                }
                // Sender dropped (window gone): no handshake is coming.
                Ok(Err(_)) => break,
                Err(_) => {
                    if loaded.load(Ordering::Acquire) && spec.kind == WebviewKind::Web {
                        eval(app, &label, "window.__truongpaper_signal_ready?.()");
                    }
                }
            }
        }
        if !handshake && !loaded.load(Ordering::Acquire) {
            host.remove_webview_vfs(&label);
            destroy(app, &label);
            return Err(
                "The new wallpaper could not load. The previous wallpaper is still active.".into(),
            );
        }
        if !handshake {
            tracing::warn!(
                "wallpaper window {label} loaded but its ready handshake timed out; keeping it"
            );
        }
    }
    // Non-macOS ready gate (mirrors the macOS handshake wait above): the
    // previous window is only destroyed and `wallpaper://loaded` only emitted
    // after this build's first load finished successfully — destroying the
    // previous window (and announcing loaded) before that left a black display
    // on any load/token failure. `page_loaded` is set by the load handler only
    // after the token and load scripts landed.
    #[cfg(not(target_os = "macos"))]
    {
        let deadline = Instant::now() + Duration::from_secs(12);
        while !loaded.load(Ordering::Acquire) && Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        if !loaded.load(Ordering::Acquire) {
            host.remove_webview_vfs(&label);
            destroy(app, &label);
            return Err(
                "The new wallpaper could not load. The previous wallpaper is still active.".into(),
            );
        }
    }
    if let Err(error) = activate(label.clone()) {
        host.remove_webview_vfs(&label);
        destroy(app, &label);
        return Err(error);
    }

    #[cfg(target_os = "macos")]
    let preview_ready_at = Instant::now() + REVEAL_DURATION;
    #[cfg(not(target_os = "macos"))]
    let preview_ready_at = Instant::now();
    // A load that Started before this insert (its handler found no entry)
    // but has not Finished successfully by now is owed a home retry:
    // derive `awaiting_home` from a *stable* snapshot of the load atomics
    // (see `stable_load_snapshot`) instead of inserting a clean `false`
    // that strands a hung reload — or a torn triple that strands the
    // window unloaded with no retry owed.
    let (started_before_insert, finished_before_insert, inserted_loaded) =
        stable_load_snapshot(&load_started, &load_finished, &loaded);
    // No entry (hence no queued home navigation) exists yet at the insert.
    let awaiting_home = awaiting_home_for_load(
        started_before_insert,
        finished_before_insert,
        inserted_loaded,
        false,
    );
    let _previous = WINDOWS.lock().insert(
        spec.monitor_id.clone(),
        WebWindow {
            label: label.clone(),
            url: spec.url,
            kind: spec.kind,
            wallpaper_id: spec.wallpaper_id.clone(),
            audio_reactive: spec.audio_reactive,
            loaded: inserted_loaded,
            revealed: false,
            awaiting_home,
            home_queued_generation: awaiting_home.then_some(0),
            home_queued_at: awaiting_home.then_some(Instant::now()),
            finished_home_failures: 0,
            finished_home_at: None,
            on_load_scripts: spec.on_load_scripts.clone(),
            preview_ready_at,
            paused_sent: None,
            load_generation: 0,
            eval_failure_generation: 0,
            eval_failures: 0,
            os_suspended: false,
            audio_sent: None,
            logical: (lx, ly, lw, lh),
            css_size: (lw, lh),
            last_cursor: None,
            host_token,
        },
    );
    // Recheck the whole load triple after the insert, under the `WINDOWS`
    // lock: a load that Started *and* Finished (either half alone, too)
    // during the insert (its handler found no entry and could only move
    // the atomics) must not be masked by the snapshot inserted above.
    // Any triple differing from the inserted snapshot re-derives the
    // entry state from the current triple — an unfinished latest start
    // marks it awaiting-home (with `loaded` cleared), a finished+loaded
    // triple syncs it to loaded, and a finished-but-failed triple
    // (`started == finished && !loaded`, nothing queued yet) likewise
    // marks it awaiting-home instead of leaving the inserted snapshot's
    // clean `false` to strand the window unloaded with no retry owed.
    // A change landing after this recheck finds the entry and sets the
    // state itself (its handler takes the same lock).
    {
        let mut windows = WINDOWS.lock();
        let now = stable_load_snapshot(&load_started, &load_finished, &loaded);
        if now
            != (
                started_before_insert,
                finished_before_insert,
                inserted_loaded,
            )
        {
            let (started_now, finished_now, loaded_now) = now;
            if let Some(w) = windows.values_mut().find(|w| w.label == label) {
                if started_now != finished_now {
                    w.loaded = false;
                    w.awaiting_home = true;
                    w.home_queued_generation = Some(w.load_generation);
                    w.home_queued_at = Some(Instant::now());
                } else if loaded_now {
                    w.loaded = true;
                    w.awaiting_home = false;
                    w.home_queued_generation = None;
                    w.home_queued_at = None;
                } else if awaiting_home_for_load(
                    started_now,
                    finished_now,
                    loaded_now,
                    w.home_queued_generation.is_some(),
                ) {
                    // Finished-but-failed (`started == finished && !loaded`,
                    // no home navigation queued yet): owe the home retry
                    // the inserted snapshot missed.
                    w.loaded = false;
                    w.awaiting_home = true;
                    w.home_queued_generation = Some(w.load_generation);
                    w.home_queued_at = Some(Instant::now());
                }
            }
        }
    }
    #[cfg(target_os = "macos")]
    {
        if !attach_to_desktop(app, window, physical) {
            invalidate_recorded_geometry(&label);
        }
        // Checked dispatch with one retry (was an ignored eval): a failed
        // reveal left the page concealed with no later retry point, and the
        // recovery/reuse paths now re-dispatch when `revealed` stayed false.
        // Generation-tagged: a reload landing during the eval bumps the
        // generation and re-conceals the fresh page, so only record the
        // reveal if the generation is still the one dispatched against.
        let reveal_generation = WINDOWS
            .lock()
            .values()
            .find(|w| w.label == label)
            .map(|w| w.load_generation);
        if reveal_label(app, &label) {
            if let Some(w) = WINDOWS
                .lock()
                .values_mut()
                .find(|w| w.label == label && Some(w.load_generation) == reveal_generation)
            {
                w.revealed = true;
            }
        }
        if let Some(previous) = _previous {
            eval(
                app,
                &previous.label,
                &format!(
                    "window.__truongpaper_set_volume?.({}, 0); document.querySelectorAll('audio,video').forEach(el => {{ el.muted = true; }})",
                    token_js(&previous.host_token)
                ),
            );
            let app = app.clone();
            tauri::async_runtime::spawn(async move {
                tokio::time::sleep(REVEAL_DURATION).await;
                destroy(&app, &previous.label);
            });
        }
    }
    #[cfg(not(target_os = "macos"))]
    {
        if !attach_to_desktop(app, window, physical) {
            invalidate_recorded_geometry(&label);
        }
        // The replacement is live now: destroy the previous window (kept until this
        // point so a failed build/activate above left it showing).
        if let Some(previous) = _previous {
            destroy(app, &previous.label);
        }
    }
    emit_loaded(app, &spec.monitor_id, Some(spec.wallpaper_id));
    wake_bridge();
    Ok(())
}

/// Clears the recorded geometry of `label` so the next geometry plan re-places
/// it (a failed attach must not leave the new rect recorded as placed).
fn invalidate_recorded_geometry(label: &str) {
    if let Some(w) = WINDOWS.lock().values_mut().find(|w| w.label == label) {
        w.logical = (0.0, 0.0, 0.0, 0.0);
    }
}

/// One consistent read of `label`'s preview state (see
/// [`preview_label_state`]): showable now, reveal still pending, and
/// registered at all. For a registered label exactly one of
/// `can_show` / `reveal_pending` holds; for an unregistered one neither
/// does.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct PreviewLabelState {
    pub can_show: bool,
    pub reveal_pending: bool,
    pub registered: bool,
}

/// [`PreviewLabelState`] over an iterator of `(label, preview_ready_at)`
/// pairs, judged at the single instant `now`. Pure; unit tested.
fn preview_label_state_from<'a>(
    now: Instant,
    label: &str,
    windows: impl Iterator<Item = (&'a str, Instant)>,
) -> PreviewLabelState {
    let mut state = PreviewLabelState::default();
    for (window_label, ready_at) in windows {
        if window_label == label {
            state.registered = true;
            if now >= ready_at {
                state.can_show = true;
            } else {
                state.reveal_pending = true;
            }
        }
    }
    state
}

/// Snapshots `label`'s preview state under one lock and one instant.
/// The desktop renderer must not read showable / reveal-pending /
/// registered as three separate lookups: a build's `WINDOWS` insert
/// landing between them pairs a pre-insert answer with a post-insert
/// one and can take the vanished return for a window that just
/// appeared. (`registered` is false between `set_runtime` and the
/// build's insert after the load gate; the renderer reads that as
/// "insert pending", bounded there, not as a vanished label.)
pub fn preview_label_state(label: &str) -> PreviewLabelState {
    let now = Instant::now();
    let windows = WINDOWS.lock();
    preview_label_state_from(
        now,
        label,
        windows
            .values()
            .map(|window| (window.label.as_str(), window.preview_ready_at)),
    )
}

/// Moves the window behind the desktop icons (main thread). Returns whether the
/// attach closure itself succeeded (not merely whether the dispatch queued):
/// the closure records its outcome in a flag the caller reads after dispatch.
#[cfg(target_os = "macos")]
fn attach_to_desktop(
    app: &AppHandle,
    window: tauri::WebviewWindow,
    _physical: (i32, i32, u32, u32),
) -> bool {
    // `run_on_main_thread` queues the closure: reading a flag right after dispatch
    // would always see the pre-closure value. The closure reports its result over
    // a channel and this waits (bounded) for it instead.
    let (tx, rx) = std::sync::mpsc::channel::<bool>();
    let dispatched = app.run_on_main_thread(move || {
        let result = (|| {
            let mtm = objc2::MainThreadMarker::new()?;
            match window.ns_window() {
                Ok(ptr) if !ptr.is_null() => {
                    // SAFETY: Tauri returns the live NSWindow of this webview window; we are on the
                    // main thread and only borrow it for the duration of the call.
                    let ns_window: &objc2_app_kit::NSWindow =
                        unsafe { &*(ptr as *const objc2_app_kit::NSWindow) };
                    truongpaper_platform::mac_desktop::attach_window_to_desktop(mtm, ns_window);
                    Some(true)
                }
                Ok(_) => {
                    tracing::warn!("wallpaper window has no NSWindow");
                    None
                }
                Err(err) => {
                    tracing::warn!("wallpaper window NSWindow: {err}");
                    None
                }
            }
        })()
        .unwrap_or(false);
        let _ = tx.send(result);
    });
    if let Err(err) = dispatched {
        tracing::warn!("could not attach the wallpaper window: {err}");
        return false;
    }
    rx.recv_timeout(Duration::from_secs(5)).unwrap_or(false)
}

#[cfg(target_os = "windows")]
fn attach_to_desktop(
    app: &AppHandle,
    window: tauri::WebviewWindow,
    physical: (i32, i32, u32, u32),
) -> bool {
    let (x, y, w, h) = physical;
    // Same queued-closure discipline as the macOS twin: wait (bounded) on the
    // channel the closure reports through instead of reading a flag it has not
    // had a chance to set.
    let (tx, rx) = std::sync::mpsc::channel::<bool>();
    let dispatched = app.run_on_main_thread(move || {
        let result = (|| {
            let tauri_hwnd = window.hwnd().ok()?;
            let hwnd = windows::Win32::Foundation::HWND(tauri_hwnd.0);
            let rect = windows::Win32::Foundation::RECT {
                left: x,
                top: y,
                right: x + w as i32,
                bottom: y + h as i32,
            };
            // SAFETY: `hwnd` belongs to this process; desktop handles are freshly queried.
            unsafe {
                let desktop = truongpaper_platform::win_desktop::setup_desktop_layer()?;
                if truongpaper_platform::win_desktop::attach_hwnd_to_desktop(hwnd, &desktop, rect) {
                    Some(true)
                } else {
                    tracing::warn!("attaching the wallpaper window to the desktop failed");
                    None
                }
            }
        })()
        .unwrap_or(false);
        let _ = tx.send(result);
    });
    if let Err(err) = dispatched {
        tracing::warn!("could not attach the wallpaper window: {err}");
        return false;
    }
    rx.recv_timeout(Duration::from_secs(5)).unwrap_or(false)
}

#[cfg(not(any(target_os = "macos", target_os = "windows")))]
fn attach_to_desktop(
    _app: &AppHandle,
    window: tauri::WebviewWindow,
    _physical: (i32, i32, u32, u32),
) -> bool {
    window.show().is_ok()
}

/// Applies `updates` to the open windows: closes windows whose monitor is gone, moves / resizes
/// the others to their monitor's current rect (also updating the CSS size used for cursor
/// coordinates) and attaches them to the desktop again.
fn apply_geometry_updates(app: &AppHandle, updates: Vec<GeometryUpdate>) {
    for update in updates {
        match update {
            GeometryUpdate::Close {
                monitor_id,
                host_token,
            } => {
                if close_monitor_matching(&monitor_id, &host_token) {
                    tracing::info!(
                        "monitor {monitor_id} disconnected; closing its wallpaper window"
                    );
                    // Restored by the scheduler when the monitor is seen again, even if it comes
                    // back before the scheduler's next monitor refresh.
                    crate::scheduler::note_monitor_disconnected(&monitor_id);
                }
                // Token mismatch: the planned incarnation was already
                // replaced under this monitor id — leave the replacement
                // (and the scheduler's view of the monitor) alone.
            }
            GeometryUpdate::Place {
                monitor_id,
                host_token,
                logical,
                physical,
            } => {
                let label = {
                    let windows = WINDOWS.lock();
                    let Some(w) = windows.get(&monitor_id) else {
                        continue;
                    };
                    // Token mismatch: the planned incarnation was replaced
                    // under this monitor id — moving/recording the
                    // replacement from a stale plan would fight its own
                    // placement; leave it to its own plans.
                    if w.host_token != host_token {
                        continue;
                    }
                    w.label.clone()
                };
                let Some(window) = app.get_webview_window(&label) else {
                    continue;
                };
                // Windows: `attach_hwnd_to_desktop` positions the child window in physical
                // pixels itself; elsewhere the top-level window is moved here.
                let mut placed = true;
                #[cfg(not(target_os = "windows"))]
                {
                    let (x, y, w, h) = logical;
                    if let Err(err) = window.set_position(tauri::LogicalPosition::new(x, y)) {
                        tracing::warn!("moving wallpaper window {label}: {err}");
                        placed = false;
                    }
                    if let Err(err) = window.set_size(tauri::LogicalSize::new(w, h)) {
                        tracing::warn!("resizing wallpaper window {label}: {err}");
                        placed = false;
                    }
                }
                placed &= attach_to_desktop(app, window, physical);
                // Record the new geometry only after positioning succeeded (and only
                // onto the same window instance): recording it upfront made a failed
                // move look placed, so the next plan diffed clean and never retried.
                // On failure clear the recorded rect so the next pass re-places.
                if let Some(w) = WINDOWS.lock().get_mut(&monitor_id) {
                    if w.label == label && w.host_token == host_token {
                        if placed {
                            w.logical = logical;
                            w.css_size = (logical.2, logical.3);
                        } else {
                            w.logical = (0.0, 0.0, 0.0, 0.0);
                        }
                    }
                }
            }
        }
    }
}

/// Current `(monitor id, logical rect, host token)` of every open window.
fn window_rects() -> Vec<(String, LogicalRect, String)> {
    WINDOWS
        .lock()
        .iter()
        .map(|(id, w)| (id.clone(), w.logical, w.host_token.clone()))
        .collect()
}

/// Re-places every open wallpaper window after the desktop surfaces were recreated (display
/// hotplug, resolution / scale change) or explorer.exe restarted: windows of disconnected
/// monitors are closed, the others follow their monitor's rect and are attached again.
pub fn reattach_all() {
    let Some(app) = APP.get() else {
        return;
    };
    let monitors = live_monitors_cached(app);
    note_display_set(&monitors);
    apply_geometry_updates(app, plan_geometry_updates(&window_rects(), &monitors, true));
}

/// Monitor ids seen by the last display check.
static KNOWN_MONITORS: Mutex<Option<Vec<String>>> = parking_lot::const_mutex(None);

/// Tells the scheduler about displays that appeared, came back or vanished since the last check,
/// so it re-applies their persisted Web / Video source (this module never creates a window on
/// its own: `plan_geometry_updates` only moves or closes existing ones).
fn note_display_set(live: &[LiveMonitor]) {
    if live.is_empty() {
        return;
    }
    let ids: Vec<String> = live.iter().map(|m| m.id.clone()).collect();
    let previous = KNOWN_MONITORS.lock().replace(ids.clone());
    if let Some(previous) = previous {
        for id in hotplug_restore_ids(&previous, &ids) {
            crate::scheduler::note_monitor_disconnected(&id);
        }
    }
}

/// Moves / closes windows whose monitor changed since the last check (bridge thread; also
/// covers display changes when no desktop renderer is attached).
fn follow_display_changes(app: &AppHandle) {
    let monitors = live_monitors_cached(app);
    note_display_set(&monitors);
    let rects = window_rects();
    if rects.is_empty() {
        return;
    }
    apply_geometry_updates(app, plan_geometry_updates(&rects, &monitors, false));
    #[cfg(target_os = "windows")]
    keep_windows_over_monitors(app, &monitors);
}

/// Whether `hwnd`'s class is `expected` (read-only class query).
#[cfg(target_os = "windows")]
fn window_class_is(hwnd: windows::Win32::Foundation::HWND, expected: &str) -> bool {
    if hwnd.0.is_null() {
        return false;
    }
    let mut buf = [0u16; 64];
    // SAFETY: read-only query accepting any handle value.
    let len = (unsafe { windows::Win32::UI::WindowsAndMessaging::GetClassNameW(hwnd, &mut buf) })
        .max(0) as usize;
    let len = len.min(buf.len());
    len > 0 && String::from_utf16_lossy(&buf[..len]) == expected
}

/// A window's extended style, or `None` when the read itself failed (a
/// zero return is a legitimate style only when no error was set).
#[cfg(target_os = "windows")]
fn window_exstyle(hwnd: windows::Win32::Foundation::HWND) -> Option<u32> {
    use windows::Win32::Foundation::{GetLastError, SetLastError, ERROR_SUCCESS};
    use windows::Win32::UI::WindowsAndMessaging::{GetWindowLongPtrW, GWL_EXSTYLE};
    // SAFETY: plain accessors accepting any handle value.
    unsafe { SetLastError(ERROR_SUCCESS) };
    let style = unsafe { GetWindowLongPtrW(hwnd, GWL_EXSTYLE) as u32 };
    if style == 0 && unsafe { GetLastError() } != ERROR_SUCCESS {
        return None;
    }
    Some(style)
}

/// The *true* parent of `hwnd`: only a `WS_CHILD` window has one.
/// `GetParent` on an owned top-level (`WS_POPUP`) window returns its
/// *owner*, which must never count as a desktop parent.
#[cfg(target_os = "windows")]
fn true_window_parent(
    hwnd: windows::Win32::Foundation::HWND,
) -> Option<windows::Win32::Foundation::HWND> {
    use windows::Win32::UI::WindowsAndMessaging::{
        GetParent, GetWindowLongPtrW, GWLP_HWNDPARENT, GWL_STYLE, WS_CHILD,
    };
    if hwnd.0.is_null() {
        return None;
    }
    // SAFETY: read-only queries accepting any handle value.
    unsafe {
        if GetWindowLongPtrW(hwnd, GWL_STYLE) as u32 & WS_CHILD.0 == 0 {
            return None;
        }
        let parent_ptr = GetWindowLongPtrW(hwnd, GWLP_HWNDPARENT);
        if parent_ptr != 0 {
            return Some(windows::Win32::Foundation::HWND(
                parent_ptr as *mut std::ffi::c_void,
            ));
        }
        GetParent(hwnd).ok().filter(|p| !p.0.is_null())
    }
}

/// Whether `hwnd` is genuinely attached to the Explorer desktop: a
/// `WS_CHILD` whose true parent is the desktop parent — `WorkerW` on a
/// proven-classic desktop (Progman without the raised-layered bit), or
/// `Progman` on the raised (24H2) desktop with correct sibling order
/// (`SHELLDLL_DefView` before `hwnd`, a `WorkerW` after it) and the
/// layered style the attach sets there. Any other parent (an owner
/// reached past a top-level window, a foreign parent) is *not* attached:
/// counting it would skip the desktop lookup/reattach forever.
#[cfg(target_os = "windows")]
fn attached_to_desktop(hwnd: windows::Win32::Foundation::HWND) -> bool {
    use windows::Win32::UI::WindowsAndMessaging::{
        FindWindowW, GetWindow, GetWindowLongPtrW, GWL_EXSTYLE, GW_CHILD, GW_HWNDNEXT,
        WS_EX_LAYERED, WS_EX_NOREDIRECTIONBITMAP,
    };
    let Some(parent) = true_window_parent(hwnd) else {
        return false;
    };
    if window_class_is(parent, "WorkerW") {
        // A WorkerW parent is the desktop only on a proven-classic
        // desktop: on the raised (24H2) desktop the required parent is
        // Progman and WorkerW is its child. A missing/unreadable Progman
        // proves nothing — treat as unattached so the caller looks the
        // desktop up (and retries next pass if that also fails).
        use windows::core::w;
        let progman = unsafe { FindWindowW(w!("Progman"), windows::core::PCWSTR::null()) };
        let Ok(progman) = progman else {
            return false;
        };
        if progman.0.is_null() {
            return false;
        }
        let Some(style) = window_exstyle(progman) else {
            return false;
        };
        if style & WS_EX_NOREDIRECTIONBITMAP.0 != 0 {
            return false;
        }
        // Revalidate after the bit read (the platform twin's
        // death-between-find-and-read guard): Explorer restarting in the
        // window above can kill this Progman and recycle its HWND, and
        // trusting the single find+read would false-attach to a handle
        // that is no longer the classic desktop's Progman. Only the same
        // HWND still classed `Progman` on a fresh find counts.
        let reprogman = unsafe { FindWindowW(w!("Progman"), windows::core::PCWSTR::null()) };
        let Ok(reprogman) = reprogman else {
            return false;
        };
        if reprogman != progman || !window_class_is(progman, "Progman") {
            return false;
        }
        // Re-read the bit on the revalidated handle (the platform twin's
        // cached-handle path re-reads too): a Progman recycled at the same
        // HWND value between the first read and this re-find would pass
        // both checks above on the *new* window while the bit came from
        // the dead one.
        match window_exstyle(progman) {
            Some(style) => style & WS_EX_NOREDIRECTIONBITMAP.0 == 0,
            None => false,
        }
    }
    if !window_class_is(parent, "Progman") {
        return false;
    }
    // Raised desktop: the layered style the attach sets, plus sibling
    // order DefView -> hwnd -> WorkerW (both neighbours required).
    // SAFETY: read-only style query accepting any handle value.
    if unsafe { GetWindowLongPtrW(hwnd, GWL_EXSTYLE) as u32 & WS_EX_LAYERED.0 } == 0 {
        return false;
    }
    let mut seen_defview = false;
    let mut seen_self = false;
    // SAFETY: read-only sibling walk accepting any handle value.
    let mut cur = unsafe { GetWindow(parent, GW_CHILD).ok() };
    let mut hops = 0;
    while let Some(h) = cur {
        if h.0.is_null() || hops > 64 {
            return false;
        }
        if h == hwnd {
            seen_self = true;
        } else if window_class_is(h, "SHELLDLL_DefView") && !seen_self {
            seen_defview = true;
        } else if window_class_is(h, "WorkerW") && seen_self {
            return seen_defview;
        }
        hops += 1;
        cur = unsafe { GetWindow(h, GW_HWNDNEXT).ok() };
    }
    false
}

/// Puts back windows that Explorer moved off their display along with its desktop window
/// (see [`truongpaper_platform::win_desktop::keep_over_monitor`]).
#[cfg(target_os = "windows")]
fn keep_windows_over_monitors(app: &AppHandle, monitors: &[LiveMonitor]) {
    let placed: Vec<(String, windows::Win32::Foundation::RECT)> = WINDOWS
        .lock()
        .iter()
        .filter_map(|(id, w)| {
            let m = monitors.iter().find(|m| &m.id == id)?;
            let rect = windows::Win32::Foundation::RECT {
                left: m.x,
                top: m.y,
                right: m.x + m.width as i32,
                bottom: m.y + m.height as i32,
            };
            Some((w.label.clone(), rect))
        })
        .collect();
    if placed.is_empty() {
        return;
    }
    // Genuine desktop attachment only (see `attached_to_desktop`): any
    // live parent — an owner past a top-level window, a foreign parent —
    // counted as attached before, so a window that lost its desktop
    // layer was never looked up or re-attached.
    let attached = attached_to_desktop;
    // Looked up here on the bridge thread, not on the UI thread: it messages Explorer, which
    // may be starting or hung exactly when windows lost their desktop.
    let any_unattached = placed.iter().any(|(label, _)| {
        app.get_webview_window(label)
            .and_then(|w| w.hwnd().ok())
            .is_some_and(|h| !attached(windows::Win32::Foundation::HWND(h.0)))
    });
    struct SendDesktop(truongpaper_platform::win_desktop::DesktopHandles);
    // SAFETY: plain window handles, only used on the main thread below.
    unsafe impl Send for SendDesktop {}
    let desktop = any_unattached
        // SAFETY: plain Win32 window lookups.
        .then(|| unsafe { truongpaper_platform::win_desktop::setup_desktop_layer() })
        .flatten()
        .map(SendDesktop);
    let handle = app.clone();
    let _ = app.run_on_main_thread(move || {
        for (label, rect) in placed {
            let Some(window) = handle.get_webview_window(&label) else {
                // Destroyed with Explorer's desktop window: drop it so the scheduler shows the
                // display's wallpaper again instead of leaving the Windows wallpaper there.
                let gone = {
                    let mut windows = WINDOWS.lock();
                    let id = windows
                        .iter()
                        .find(|(_, w)| w.label == label)
                        .map(|(id, _)| id.clone());
                    id.inspect(|id| {
                        windows.remove(id);
                    })
                };
                if let Some(id) = gone {
                    tracing::info!(
                        "wallpaper window {label} is gone; showing {id}'s wallpaper again"
                    );
                    crate::scheduler::note_monitor_disconnected(&id);
                }
                // Funnel through `destroy` (its window lookup no-ops for the
                // already-gone window) so the label's `SUSPEND_GATE` entry is
                // cleaned up instead of leaking per Explorer-killed window.
                destroy(&handle, &label);
                continue;
            };
            let Ok(hwnd) = window.hwnd() else {
                continue;
            };
            let hwnd = windows::Win32::Foundation::HWND(hwnd.0);
            if !attached(hwnd) {
                // Every registered window is attached right away, so this one lost (or never
                // got) its desktop layer: Explorer restarted or was still starting. Without a
                // desktop yet, the next check tries again.
                if let Some(desktop) = &desktop {
                    tracing::info!(
                        "wallpaper window {label} is not on the desktop; attaching it again"
                    );
                    // SAFETY: a window of this process on the main thread; fresh handles.
                    unsafe {
                        truongpaper_platform::win_desktop::attach_hwnd_to_desktop(
                            hwnd, &desktop.0, rect,
                        );
                    }
                }
                continue;
            }
            // SAFETY: as above.
            if unsafe {
                truongpaper_platform::win_desktop::keep_over_monitor(
                    hwnd,
                    desktop.as_ref().map(|d| &d.0),
                    rect,
                )
            } {
                tracing::info!("wallpaper window {label} had moved off its display; moved back");
            }
        }
    });
}

/// Closes the wallpaper window of `monitor_id` (no-op when none is open).
pub fn close_monitor(monitor_id: &str) {
    let removed = WINDOWS.lock().remove(monitor_id);
    if let (Some(app), Some(w)) = (APP.get(), removed) {
        // A replacement may have inserted itself under the same label by now.
        destroy_if_still_current(app, &w.label, &w.host_token);
    }
}

/// Closes `monitor_id`'s window only when the registered entry is still
/// the incarnation carrying `host_token` (a geometry plan's snapshot).
/// Returns whether that entry was closed.
fn close_monitor_matching(monitor_id: &str, host_token: &str) -> bool {
    let removed = {
        let mut windows = WINDOWS.lock();
        match windows.get(monitor_id) {
            Some(w) if w.host_token == host_token => windows.remove(monitor_id),
            _ => None,
        }
    };
    let Some(w) = removed else {
        return false;
    };
    if let Some(app) = APP.get() {
        destroy_if_still_current(app, &w.label, &w.host_token);
    }
    true
}

/// Closes every wallpaper window (shutdown).
pub fn close_all() {
    let windows: Vec<WebWindow> = WINDOWS.lock().drain().map(|(_, w)| w).collect();
    if let Some(app) = APP.get() {
        for w in windows {
            destroy(app, &w.label);
        }
    }
}

/// Hard bound on recorded load-script history per window (see
/// [`record_on_load_script`]): per-key merging keeps real property histories
/// far below this — distinct property keys are finite — so the cap only
/// ever sheds the oldest forward-shaped scripts for pathological inputs.
const MAX_ON_LOAD_HISTORY: usize = 64;

/// The property payload object (and general-settings argument verbatim) of
/// a `__truongpaper_dispatch_properties` script, when `js` is one and its
/// payload parses as a JSON object.
fn dispatch_payload(js: &str) -> Option<(serde_json::Map<String, serde_json::Value>, String)> {
    let rest = js.strip_prefix("window.__truongpaper_dispatch_properties(")?;
    let mut stream = serde_json::Deserializer::from_str(rest).into_iter::<serde_json::Value>();
    let value = stream.next()?.ok()?;
    let obj = value.as_object()?.clone();
    // The call shape is `(<props>, <general|null>);` — require the comma so a
    // coincidental prefix match elsewhere is not treated as a dispatch.
    let tail = rest[stream.byte_offset()..].strip_prefix(',')?.trim();
    let general = tail.strip_suffix(");").unwrap_or(tail).trim().to_string();
    Some((obj, general))
}

/// Whether `js` is an actual `__truongpaper_files_by_prop` assignment script
/// (the only shape its builder emits: `window.__truongpaper_files_by_prop =
/// {...};`), parsed structurally. A mere mention of the token — e.g. inside a
/// property-dispatch JSON payload — is not a files snapshot and must never
/// supersede (or be pinned as) one.
fn is_files_by_prop_script(js: &str) -> bool {
    let Some(rest) = js.trim().strip_prefix("window.__truongpaper_files_by_prop") else {
        return false;
    };
    let Some(rest) = rest.trim_start().strip_prefix('=') else {
        return false;
    };
    let rest = rest.trim_start();
    let mut stream = serde_json::Deserializer::from_str(rest).into_iter::<serde_json::Value>();
    let Some(value) = stream.next() else {
        return false;
    };
    let Ok(value) = value else {
        return false;
    };
    value.is_object() && rest[stream.byte_offset()..].trim() == ";"
}

/// Rewrites a dispatch script carrying only `payload` (used when earlier
/// forwards are shrunk by a newer one, see [`record_on_load_script`]).
fn dispatch_script(payload: &serde_json::Map<String, serde_json::Value>, general: &str) -> String {
    let json = serde_json::Value::Object(payload.clone())
        .to_string()
        .replace("</", "<\\/");
    format!("window.__truongpaper_dispatch_properties({json}, {general});")
}

/// The scripts a queued eval retry should actually re-run against a
/// window's recorded load-script history: the failed script as-is when it
/// is still recorded verbatim; otherwise, for a property dispatch, each
/// recorded dispatch projected onto the failed script's payload keys
/// (recorded value per retained key, the recorded script's own general
/// argument). Recorded values are the latest per key
/// ([`record_on_load_script`] strips superseded keys from earlier
/// dispatches), so a projection never reverts a newer value, and keys the
/// failed script did not carry are not replayed from it. Projecting —
/// rather than requiring the recorded payload to be a subset of the
/// failed one — covers the history cap merging a shed dispatch's keys
/// into the next retained dispatch: that merged superset carries the
/// failed script's keys plus the shed ones, and a subset check would
/// drop the retry (and its keys' live delivery) entirely. A retry with
/// no retained key in any recorded dispatch was fully superseded: no
/// scripts are returned.
fn retry_effective_scripts(recorded_scripts: &[String], js: &str) -> Vec<String> {
    if recorded_scripts.iter().any(|recorded| recorded == js) {
        return vec![js.to_string()];
    }
    let Some((payload, _general)) = dispatch_payload(js) else {
        return Vec::new();
    };
    let mut effective = Vec::new();
    for recorded in recorded_scripts {
        let Some((recorded_payload, general)) = dispatch_payload(recorded) else {
            continue;
        };
        let mut projected = recorded_payload;
        projected.retain(|key, _| payload.contains_key(key));
        if !projected.is_empty() {
            effective.push(dispatch_script(&projected, &general));
        }
    }
    effective
}

/// Records a forwarded script into a window's load-script history, bounded:
/// exact duplicates (consecutive or not) collapse to the latest position,
/// a `__truongpaper_files_by_prop` assignment supersedes earlier ones (it
/// is a full snapshot), and a property dispatch strips its keys from every
/// earlier dispatch (the latest value per property key wins, so a replay
/// converges to the current values without re-sending superseded ones).
/// Non-property scripts keep their order; the total is capped at
/// [`MAX_ON_LOAD_HISTORY`].
fn record_on_load_script(scripts: &mut Vec<String>, js: &str) {
    scripts.retain(|existing| existing != js);
    // Classify structurally, dispatch first: a property dispatch whose JSON
    // payload merely mentions the files token is a dispatch (its keys strip
    // earlier dispatches), never a files snapshot superseding earlier files
    // assignments — classifying by substring first stripped the real files
    // assignment from history and lost it on recovery replay.
    if let Some((new_payload, _)) = dispatch_payload(js) {
        let new_keys: Vec<String> = new_payload.keys().cloned().collect();
        let mut rewritten: Vec<String> = Vec::new();
        for existing in scripts.iter_mut() {
            let Some((mut payload, general)) = dispatch_payload(existing) else {
                continue;
            };
            if !payload.keys().any(|k| new_keys.contains(k)) {
                continue;
            }
            payload.retain(|k, _| !new_keys.contains(k));
            if payload.is_empty() {
                rewritten.push(existing.clone());
            } else {
                // Each earlier script keeps its own general argument.
                *existing = dispatch_script(&payload, &general);
            }
        }
        scripts.retain(|existing| !rewritten.contains(existing));
    } else if is_files_by_prop_script(js) {
        scripts.retain(|existing| !is_files_by_prop_script(existing));
    }
    scripts.push(js.to_string());
    while scripts.len() > MAX_ON_LOAD_HISTORY {
        // Pin the latest `files_by_prop` snapshot: it is a full snapshot
        // (earlier ones are superseded on record), so shedding the sole
        // remaining one would lose the window's file assignments on a
        // recovery reload with no later script to restore them. Dispatch
        // scripts shed first (per-key merging keeps their replay
        // convergent), then the oldest entry that is not the pinned
        // snapshot.
        let pinned = scripts.iter().rposition(|s| is_files_by_prop_script(s));
        let dispatch_positions: Vec<usize> = scripts
            .iter()
            .enumerate()
            .filter(|(_, s)| dispatch_payload(s).is_some())
            .map(|(i, _)| i)
            .collect();
        // Shed a dispatch script only when another dispatch remains to
        // merge its per-key values into (below): shedding the sole
        // dispatch loses its keys' latest values outright.
        let idx = if dispatch_positions.len() > 1 {
            dispatch_positions[0]
        } else {
            scripts
                .iter()
                .enumerate()
                .find(|(i, _)| Some(*i) != pinned)
                .map(|(i, _)| i)
                .unwrap_or(0)
        };
        // Merge the shed dispatch's per-key values into the next retained
        // dispatch (its own keys win): replay order is preserved (the
        // merged script still replays before every later dispatch), so
        // no property key loses its latest recorded value to the cap.
        if dispatch_positions.len() > 1 {
            if let Some((shed_payload, _)) = dispatch_payload(&scripts[idx]) {
                let target = dispatch_positions[1];
                if let Some((mut target_payload, target_general)) =
                    dispatch_payload(&scripts[target])
                {
                    for (key, value) in shed_payload {
                        target_payload.entry(key).or_insert(value);
                    }
                    scripts[target] = dispatch_script(&target_payload, &target_general);
                }
            }
        }
        scripts.remove(idx);
    }
}

/// Runs `js` in every Web (`kind = Web`) or Video window showing `wallpaper_id`.
///
/// The script is also recorded on each window's stored load scripts
/// *before* the eval: property forwards are the only callers, and a
/// recovery reload's load handler replays the stored scripts — without
/// recording, it re-ran the build-time property snapshot and lost every
/// forward since. (Reuse writes the latest spec's scripts first the same
/// way, in `show`.) Recording is bounded and per-key deduplicated (see
/// [`record_on_load_script`]).
pub fn eval_for_wallpaper(wallpaper_id: &str, kind: WebviewKind, js: &str) {
    let Some(app) = APP.get() else {
        return;
    };
    // Snapshot and record under one lock: the recorded set and the eval
    // set must be the same window incarnations. (The eval itself runs
    // after the lock drops — it dispatches to the webview thread, whose
    // load handler needs this lock — so each target's host token captured
    // with the record is rechecked before evaling: a replacement inserted
    // under the same monitor since the snapshot is not evaled into, and
    // its own latest-spec scripts/replay cover it instead.)
    let targets: Vec<(String, String)> = {
        let mut windows = WINDOWS.lock();
        let mut targets = Vec::new();
        for w in windows
            .values_mut()
            .filter(|w| w.wallpaper_id == wallpaper_id && w.kind == kind)
        {
            record_on_load_script(&mut w.on_load_scripts, js);
            targets.push((w.label.clone(), w.host_token.clone()));
        }
        targets
    };
    for (label, token) in targets {
        let current = WINDOWS
            .lock()
            .values()
            .find(|w| w.label == label)
            .is_some_and(|w| w.host_token == token);
        if current {
            if !eval(app, &label, js) {
                // Not delivered: retry on the bridge's next pass instead
                // of relying on the recorded replay alone (which only a
                // recovery reload would deliver).
                queue_eval_retry(&label, &token, js);
                wake_bridge();
            }
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Bridge thread
// ---------------------------------------------------------------------------------------------

/// Starts the webview bridge thread (also owns the audio-worker demand for scenes).
pub fn start(app: AppHandle, host: Arc<WallpaperHost>) {
    let _ = APP.set(app.clone());
    let _ = BRIDGE_HOST.set(Arc::clone(&host));
    let spawned = std::thread::Builder::new()
        .name("truongpaper-webview-bridge".into())
        .spawn(move || bridge_main(app, host));
    if let Err(err) = spawned {
        tracing::error!("failed to start the webview bridge thread: {err}");
    }
}

/// A loaded, playing Web page (snapshot taken once per bridge tick).
struct LiveWebPage {
    monitor_id: String,
    label: String,
    /// Host token captured with the snapshot: cursor state advances only onto the
    /// exact window instance the snapshot was taken from, never a replacement that
    /// reused the monitor id meanwhile.
    host_token: String,
    audio_reactive: bool,
    css_size: (f64, f64),
    last_cursor: Option<CursorSample>,
    load_generation: u64,
}

fn bridge_main(app: AppHandle, host: Arc<WallpaperHost>) {
    let mut throttle = AudioPushThrottle::new();
    let mut cursor = CursorPoller::new();
    let mut geoms = Vec::new();
    let mut geoms_at: Option<Instant> = None;
    let mut display_check_at: Option<Instant> = None;
    let mut last_epoch = u64::MAX;
    let mut last_suspended = false;
    // Last sampled attach state: a detach must reopen the changed-gate
    // below even if its epoch bump raced this pass's sample (the flip
    // landing between the epoch sample and the `last_epoch` store would
    // otherwise be consumed as seen without a rejudge against it).
    let mut last_attached: Option<bool> = None;
    let mut reassert_at = Instant::now();
    // A pause/audio dispatch that failed (off-origin, eval error) left `paused_sent` /
    // `audio_sent` unset, but with no host change the gated block below would not run
    // again to retry it. Any failure dirties the next pass so it re-runs promptly.
    let mut dispatch_dirty = false;

    while !host.is_shutting_down() {
        let epoch = host.epoch();
        let suspended = crate::power::rendering_suspended();
        // Pause / audio / source bookkeeping only runs when the host changed (or the display
        // slept); a live Web page below still ticks on its own. Bridge 1b
        // (home re-navigation) must also run when !changed but a queued home
        // load has gone stale (generation moved on, or its grace period
        // elapsed on the timer tick): otherwise a hung/failed queued load
        // strands the window until some unrelated host change.
        let home_due = WINDOWS.lock().values().any(|w| {
            w.awaiting_home
                && !w.loaded
                && (w.home_queued_generation != Some(w.load_generation)
                    || w.home_queued_at
                        .is_some_and(|at| at.elapsed() >= HOME_LOAD_GRACE))
        });
        // Loaded-crash candidates (step 1c) must also reopen the gated block:
        // a dead content process produces no host change, and the step-4
        // audio/cursor evals that keep failing on it run outside the gate —
        // without this term (and the step-4 dirtying below) the streak could
        // cross the threshold with no pass ever probing it.
        let crash_due = WINDOWS.lock().values().any(|w| {
            loaded_eval_crash_candidate(
                w.loaded,
                w.eval_failure_generation,
                w.load_generation,
                w.eval_failures,
            )
        });
        // Attach/detach rejudge: `keep_outgoing_window` keys on the live
        // renderer, so a detach strands a kept outgoing window unless the
        // gated stale-removal block re-runs against the detached state.
        let attached_now = host.live_renderer_attached();
        let attach_changed = last_attached.is_some_and(|prev| prev != attached_now);
        let changed = epoch != last_epoch
            || suspended != last_suspended
            || attach_changed
            || dispatch_dirty
            || home_due
            || crash_due;
        dispatch_dirty = false;
        last_epoch = epoch;
        last_suspended = suspended;
        last_attached = Some(attached_now);
        let mut has_windows = !WINDOWS.lock().is_empty();
        if changed {
            // 0. Retry forwarded scripts whose live eval failed last pass
            // (see `EVAL_RETRIES`): token-checked per incarnation; a
            // failure re-queues and dirties the next pass. Sequence-checked
            // against the window's recorded load-script history: a retry
            // whose exact script is still recorded retries as-is; a retry
            // superseded only in part (a newer forward landed for some of
            // its property keys, and `record_on_load_script` stripped those
            // keys from the recorded copy) retries the retained dispatch
            // scripts carrying its non-overlapping keys — replaying the
            // original would revert the newer values, and dropping it would
            // lose the retained keys' live delivery. A retry with no
            // retained keys left was fully superseded: drop it. Recorded
            // dispatches are projected onto the failed script's keys (see
            // `retry_effective_scripts`), so a cap-merged superset dispatch
            // still retries its intersection instead of being dropped.
            {
                let pending: Vec<(String, String, String)> =
                    std::mem::take(&mut *EVAL_RETRIES.lock());
                for (label, token, js) in pending {
                    let recorded_scripts = {
                        let windows = WINDOWS.lock();
                        windows
                            .values()
                            .find(|w| w.label == label && w.host_token == token)
                            .map(|w| w.on_load_scripts.clone())
                    };
                    let Some(recorded_scripts) = recorded_scripts else {
                        continue;
                    };
                    let effective = retry_effective_scripts(&recorded_scripts, &js);
                    for script in effective {
                        if !eval(&app, &label, &script) {
                            queue_eval_retry(&label, &token, &script);
                            dispatch_dirty = true;
                        }
                    }
                }
            }
            // 1. Close windows whose monitor switched to another source.
            let stale = {
                // Host locks are taken before `WINDOWS` everywhere else, so query the host
                // first and only then lock `WINDOWS`.
                // Snapshot each window's host token together with its runtime: the
                // judged entry must be the same instance the runtime was read for.
                // Judging a *replacement* window (inserted under the same monitor id
                // since the snapshot) against the snapshot runtime could condemn the
                // new window — its token would even pass the destroy recheck below,
                // since the token was captured from it during the retain.
                let ids: Vec<(String, String)> = WINDOWS
                    .lock()
                    .iter()
                    .map(|(id, w)| (id.clone(), w.host_token.clone()))
                    .collect();
                let runtimes: HashMap<String, (Option<MonitorRuntime>, String)> = ids
                    .into_iter()
                    .map(|(id, token)| {
                        let rt = host.monitor(&id);
                        (id.clone(), (rt, token))
                    })
                    .collect();
                let attached = host.live_renderer_attached();
                // Candidates judged stale by the snapshot runtime. The
                // destroy decision below re-reads the runtime (with no
                // `WINDOWS` lock held, preserving the host-before-WINDOWS
                // lock order) and rechecks the host epoch under the
                // `WINDOWS` lock, so a runtime change landing between the
                // snapshot (or the re-read) and the removal cannot
                // condemn a window that matches again now.
                let candidates: Vec<(String, String, String)> = WINDOWS
                    .lock()
                    .iter()
                    .filter_map(|(id, window)| {
                        // A window added since the snapshot is judged on the next pass.
                        let (_, token) = runtimes.get(id)?;
                        // Replaced since the snapshot: keep it for a later pass, where it
                        // is judged against a fresh runtime read.
                        if window.host_token != *token {
                            return None;
                        }
                        let rt = runtimes[id].0.as_ref();
                        (!(window_matches_host(window, rt) || keep_outgoing_window(rt, attached)))
                            .then(|| (id.clone(), window.label.clone(), window.host_token.clone()))
                    })
                    .collect();
                let mut stale = Vec::new();
                for (id, label, token) in candidates {
                    // Re-read the runtime at the destroy decision, with
                    // the host epoch sampled *before* the read: any host
                    // change landing between the read and the `WINDOWS`
                    // lock below bumps the epoch, and the recheck under
                    // that lock then abandons this removal (the next pass,
                    // framed by the changed epoch, rejudges the window
                    // against the fresh runtime). Without it, a `show()`
                    // reuse re-activating this very window for the new
                    // runtime (same token/label — the token recheck below
                    // cannot see it) between the read and the lock was
                    // judged against the stale runtime and destroyed.
                    let epoch_before = host.epoch();
                    let rt = host.monitor(&id);
                    let attached_now = host.live_renderer_attached();
                    let mut windows = WINDOWS.lock();
                    // `epoch()` is a bare atomic load (no host lock), so
                    // reading it here does not invert the
                    // host-before-WINDOWS lock order.
                    if host.epoch() != epoch_before {
                        continue;
                    }
                    let Some(window) = windows.get_mut(&id) else {
                        continue;
                    };
                    if window.host_token != token || window.label != label {
                        continue;
                    }
                    if window_matches_host(window, rt.as_ref())
                        || keep_outgoing_window(rt.as_ref(), attached_now)
                    {
                        continue;
                    }
                    windows.remove(&id);
                    stale.push((label, token));
                }
                stale
            };
            for (label, token) in stale {
                // Identity recheck: a replacement inserted under this label since the
                // snapshot must not be destroyed by this cleanup.
                destroy_if_still_current(&app, &label, &token);
            }

            // 1b. Re-navigate home for registered windows whose load-handler
            // navigation home exhausted its retries (`awaiting_home`, set by
            // `mark_not_loaded` / a reuse-failure reload): without this they
            // stay `!loaded` forever, since every other bridge dispatch
            // filters loaded windows out. A home navigation already in flight
            // for the current generation (`home_queued_generation`) is not
            // restarted within the grace period — but a load that hangs or
            // fails without Finished past that grace is re-navigated here
            // (its queued generation re-arms on every Started dispatch, so
            // the in-flight marker alone can never strand it). `awaiting_home`
            // itself clears only when a load finishes (the load handler),
            // not when a navigation merely queues — a failed attempt
            // dirties the next pass for a retry.
            {
                let stranded: Vec<(String, String, String, u64)> = WINDOWS
                    .lock()
                    .iter()
                    .filter(|(_, w)| {
                        w.awaiting_home
                            && !w.loaded
                            && (w.home_queued_generation != Some(w.load_generation)
                                || w.home_queued_at
                                    .is_some_and(|at| at.elapsed() >= HOME_LOAD_GRACE))
                    })
                    .map(|(_, w)| {
                        (
                            w.label.clone(),
                            w.url.clone(),
                            w.host_token.clone(),
                            w.load_generation,
                        )
                    })
                    .collect();
                for (label, url, token, generation) in stranded {
                    // Snapshot-token recheck: a replacement entry under the
                    // same monitor (new token/generation) is not ours.
                    let current = WINDOWS
                        .lock()
                        .values()
                        .find(|w| w.label == label)
                        .map(|w| (w.host_token.clone(), w.load_generation, w.awaiting_home));
                    if current != Some((token.clone(), generation, true)) {
                        continue;
                    }
                    let Ok(home_url) = tauri::Url::parse(&url) else {
                        tracing::warn!("wallpaper window {label} has an unparseable home URL");
                        continue;
                    };
                    let Some(window) = app.get_webview_window(&label) else {
                        // The window is gone but its entry remains: drop the
                        // entry (this incarnation only) instead of dirty-
                        // spinning every pass on a home navigation that can
                        // never land — the monitor rebuilds from no entry.
                        // Then the full `destroy` cleanup path (suspend gate
                        // + failure streak + window close attempt), not a
                        // partial manual copy: a hand-rolled removal here
                        // leaked the label's `SUSPEND_GATE` entry forever.
                        WINDOWS
                            .lock()
                            .retain(|_, w| !(w.label == label && w.host_token == token));
                        destroy(&app, &label);
                        continue;
                    };
                    if navigate_home(&window, &home_url) {
                        // Queue success only: record the in-flight generation
                        // so the next pass does not restart this load, but
                        // leave `awaiting_home` set — the load handler clears
                        // it on load-finish, and a load that never finishes
                        // (or fails) must stay retryable here.
                        if let Some(w) = WINDOWS.lock().values_mut().find(|w| {
                            w.label == label
                                && w.host_token == token
                                && w.load_generation == generation
                        }) {
                            w.home_queued_generation = Some(generation);
                            w.home_queued_at = Some(Instant::now());
                        }
                    } else {
                        dispatch_dirty = true;
                    }
                }
            }

            // 1c. Loaded-page crash recovery: a page whose content
            // process died stays `loaded` (no load handler fires for a
            // dead renderer), so the home predicates above (`!loaded`)
            // never re-navigate it and every bridge dispatch keeps
            // failing into the void. Tauri exposes no content-process-
            // terminated callback, so detect it from the eval streak
            // `eval` records: at `LOADED_EVAL_CRASH_THRESHOLD`
            // consecutive failures on the current load generation, one
            // probe eval decides — a failed probe marks the page not
            // loaded (`mark_not_loaded`: fresh-page sent-state reset +
            // `awaiting_home`), and the 1b home retry re-navigates it
            // next pass; a successful probe already cleared the streak
            // (the failures were transient) and the page stays loaded.
            {
                let candidates: Vec<(String, String, u64)> = WINDOWS
                    .lock()
                    .values()
                    .filter(|w| {
                        loaded_eval_crash_candidate(
                            w.loaded,
                            w.eval_failure_generation,
                            w.load_generation,
                            w.eval_failures,
                        )
                    })
                    .map(|w| (w.label.clone(), w.host_token.clone(), w.load_generation))
                    .collect();
                for (label, token, generation) in candidates {
                    // Currency recheck (same snapshot-token discipline as
                    // 1b): a replacement/reloaded window is not ours.
                    let current = WINDOWS
                        .lock()
                        .values()
                        .find(|w| w.label == label)
                        .map(|w| (w.host_token.clone(), w.load_generation, w.loaded));
                    if current != Some((token.clone(), generation, true)) {
                        continue;
                    }
                    if eval(&app, &label, CRASH_PROBE_JS) {
                        continue;
                    }
                    let still_current = WINDOWS
                        .lock()
                        .values()
                        .find(|w| w.label == label)
                        .map(|w| (w.host_token.clone(), w.load_generation, w.loaded));
                    if still_current == Some((token.clone(), generation, true)) {
                        tracing::warn!(
                            "wallpaper window {label} failed repeated evals and a liveness probe; \
                             marking it not loaded so it reloads home"
                        );
                        // Pass the verified snapshot: `mark_not_loaded`
                        // rechecks token+generation inside the lock, so a
                        // reload/replacement landing between the check
                        // above and that lock is not marked not-loaded.
                        mark_not_loaded(&label, &token, generation);
                    }
                }
            }

            // 1d. Re-dispatch reveal for loaded windows whose stage cover
            // never came down (a one-shot reveal eval failed at build /
            // recovery / reuse time): checked eval with one immediate
            // retry through `eval`, so every attempt records into the
            // window's generation-tagged failure streak — recording is
            // what lets the 1c crash probe engage home recovery at the
            // threshold when these failures are a dead content process,
            // instead of retrying reveal into the void forever (the
            // `reveal_label`/`reveal_window` bypass recorded nothing).
            // A failure dirties the next pass.
            #[cfg(target_os = "macos")]
            {
                let unrevealed: Vec<(String, u64)> = WINDOWS
                    .lock()
                    .iter()
                    .filter(|(_, w)| w.loaded && !w.revealed)
                    .map(|(_, w)| (w.label.clone(), w.load_generation))
                    .collect();
                for (label, generation) in unrevealed {
                    let delivered = eval(&app, &label, REVEAL_JS) || eval(&app, &label, REVEAL_JS);
                    if delivered {
                        if let Some(w) = WINDOWS
                            .lock()
                            .values_mut()
                            .find(|w| w.label == label && w.load_generation == generation)
                        {
                            w.revealed = true;
                        }
                    } else {
                        tracing::warn!(
                            "reveal eval on {label} failed repeatedly; the page may \
                             stay concealed until it reloads"
                        );
                        dispatch_dirty = true;
                    }
                }
            }

            // 2. Audio loopback worker runs only while an audio-reactive wallpaper plays.
            crate::audio_bridge::set_demand(if crate::power::rendering_suspended() {
                None
            } else {
                host.audio_demand()
            });

            // 3. Pause / resume (user pause + Smart Pause).
            let states: Vec<WindowPauseState> = WINDOWS
                .lock()
                .iter()
                .map(|(id, w)| WindowPauseState {
                    monitor_id: id.clone(),
                    label: w.label.clone(),
                    kind: w.kind,
                    loaded: w.loaded,
                    paused_sent: w.paused_sent,
                    host_token: w.host_token.clone(),
                    load_generation: w.load_generation,
                })
                .collect();
            let playing = |id: &str| !suspended && host.monitor_should_render(id);
            // 3a. Wake pages that are no longer covered / hidden before the JS pause state goes
            // out, then suspend the covered ones after it. First fold in the queued
            // suspend/resume closures' recorded outcomes (a confirmed resume clears
            // `os_suspended` here); a recorded failure dirties this pass for a retry.
            if sync_suspend_outcomes() {
                dispatch_dirty = true;
            }
            let suspend_plan: Vec<(String, bool)> = {
                // Snapshot under `WINDOWS`, then query the host *after* dropping it:
                // holding `WINDOWS` while taking the host's monitors lock inverts the
                // established host-before-WINDOWS lock order.
                let snapshot: Vec<(String, String, bool, bool)> = WINDOWS
                    .lock()
                    .iter()
                    .map(|(id, w)| (id.clone(), w.label.clone(), w.loaded, w.os_suspended))
                    .collect();
                let windows: Vec<(String, bool, bool, bool)> = snapshot
                    .into_iter()
                    .map(|(id, label, loaded, os_suspended)| {
                        let policy = host
                            .monitor(&id)
                            .map_or(MonitorPlaybackPolicy::Playing, |rt| rt.policy);
                        let wanted = os_suspend_wanted(policy, suspended);
                        (label, loaded, wanted, os_suspended)
                    })
                    .collect();
                plan_os_suspend(&windows)
            };
            let mut resumed_labels: Vec<String> = Vec::new();
            for (label, suspend) in suspend_plan.iter().filter(|(_, s)| !*s) {
                // Rate-limit resume retries like suspends: a failed resume
                // arms a backoff in the gate (see `sync_suspend_outcomes`),
                // and dirtying the pass keeps the retry coming once it opens.
                if cfg!(target_os = "windows") && !resume_allowed(label) {
                    dispatch_dirty = true;
                    continue;
                }
                set_os_suspended(&app, label, *suspend);
                // On Windows the queued closure records into the gate outcome and
                // the sync at the top of the next pass clears the recorded state
                // (a failed resume leaves it set so the plan retries); only the
                // synchronous non-Windows stub records here.
                if !cfg!(target_os = "windows") {
                    resumed_labels.push(label.clone());
                }
            }
            for (label, js, paused) in plan_pause_updates(&states, playing) {
                // Record the pause state only when the script really dispatched; a failed
                // or off-origin eval must be retried next pass, not remembered as sent.
                // Gated on the snapshot's load generation: a reload that reset the
                // sent-state while this eval was dispatching wins — recording onto
                // the new page would strand it without the state.
                if eval(&app, &label, &js) {
                    let generation = states
                        .iter()
                        .find(|state| state.label == label)
                        .map(|state| state.load_generation);
                    if let Some(w) = WINDOWS
                        .lock()
                        .values_mut()
                        .find(|w| w.label == label && Some(w.load_generation) == generation)
                    {
                        w.paused_sent = Some(paused);
                    }
                } else {
                    dispatch_dirty = true;
                }
            }

            for (label, suspend) in suspend_plan.iter().filter(|(_, s)| *s) {
                // A suspend that was not confirmed yet (or failed) is retried after a delay,
                // not on every pass. Dirty the next pass so the retry actually runs when
                // the gate opens: without a host change the gated block above would
                // never re-run, and the suspend would stay unretried forever.
                if cfg!(target_os = "windows") && !suspend_allowed(label) {
                    dispatch_dirty = true;
                    continue;
                }
                set_os_suspended(&app, label, *suspend);
                // A failed start is recorded into the gate outcome by the queued
                // closure, whose failure wakes the bridge and whose sync above
                // dirties the retry pass (the gate still paces it). On Windows a
                // successful start is confirmed by the completion callback; the
                // non-Windows stub has neither, so record it here.
                if !cfg!(target_os = "windows") {
                    if let Some(w) = WINDOWS.lock().values_mut().find(|w| &w.label == label) {
                        w.os_suspended = true;
                    }
                }
            }
            // A resume is recorded at once on non-Windows (above); on Windows the
            // outcome sync records it (a failed resume keeps `os_suspended` set so
            // the plan retries it); a suspend is recorded by its completion
            // callback.
            for label in &resumed_labels {
                if let Some(w) = WINDOWS.lock().values_mut().find(|w| &w.label == label) {
                    w.os_suspended = false;
                }
            }

            // 3b. Volume: one sound owner per wallpaper, scaled by the display volume.
            let audio_states: Vec<WindowAudioState> = WINDOWS
                .lock()
                .iter()
                .map(|(id, w)| WindowAudioState {
                    monitor_id: id.clone(),
                    label: w.label.clone(),
                    kind: w.kind,
                    loaded: w.loaded,
                    audio_sent: w.audio_sent.clone(),
                    host_token: w.host_token.clone(),
                    load_generation: w.load_generation,
                })
                .collect();
            has_windows = !audio_states.is_empty();
            if audio_states.iter().any(|w| w.loaded) {
                let adjustments = host.webview_audio_adjustments(playing);
                for (label, script) in plan_audio_updates(&audio_states, &adjustments) {
                    if eval(&app, &label, &script) {
                        // Load-generation gated like the pause recording above.
                        let generation = audio_states
                            .iter()
                            .find(|state| state.label == label)
                            .map(|state| state.load_generation);
                        if let Some(w) = WINDOWS
                            .lock()
                            .values_mut()
                            .find(|w| w.label == label && Some(w.load_generation) == generation)
                        {
                            w.audio_sent = Some(script);
                        }
                    } else {
                        dispatch_dirty = true;
                    }
                }
            }

            // 3c. Application wallpapers: suspend the process tree while not playing.
            #[cfg(target_os = "windows")]
            host.sync_application_suspension(playing);
        }

        // 1b. Follow display changes (moved / resized / disconnected monitors); the monitor
        // list is shared and cached, so this is a cheap comparison between refreshes.
        if display_check_at.is_none_or(|t| t.elapsed() >= GEOMETRY_REFRESH) {
            follow_display_changes(&app);
            #[cfg(target_os = "windows")]
            host.keep_applications_in_place();
            display_check_at = Some(Instant::now());
        }

        // 3c. Windows safety net: a suspend that raced with an uncover (or a failed
        // `TrySuspend` after the page was hidden) must not leave the wallpaper black.
        if cfg!(target_os = "windows") && reassert_at.elapsed() >= REASSERT_INTERVAL {
            reassert_at = Instant::now();
            // Snapshot first, host queries after dropping `WINDOWS` (lock order above).
            let snapshot: Vec<(String, String, bool)> = WINDOWS
                .lock()
                .iter()
                .map(|(id, w)| (id.clone(), w.label.clone(), w.loaded))
                .collect();
            let windows: Vec<(String, bool, bool)> = snapshot
                .into_iter()
                .map(|(id, label, loaded)| {
                    let policy = host
                        .monitor(&id)
                        .map_or(MonitorPlaybackPolicy::Playing, |rt| rt.policy);
                    (label, loaded, os_suspend_wanted(policy, suspended))
                })
                .collect();
            for label in plan_reassert(&windows) {
                if cfg!(target_os = "windows") && !resume_allowed(&label) {
                    continue;
                }
                set_os_suspended(&app, &label, false);
                // Recorded through the gate outcome sync on Windows (a confirmed
                // resume clears the state; a failure leaves it for the next
                // reassert and dirties a retry pass) and directly elsewhere.
                if !cfg!(target_os = "windows") {
                    if let Some(w) = WINDOWS.lock().values_mut().find(|w| w.label == label) {
                        w.os_suspended = false;
                    }
                }
            }
        }

        let playing = |id: &str| !suspended && host.monitor_should_render(id);
        // 4. Audio frames + cursor events for playing Web pages. Snapshot under
        // `WINDOWS`, drop the guard, then filter by the host's per-monitor pause:
        // the guard temporary of a single chained expression would otherwise stay
        // held across `playing()` (host lock), inverting the host-before-WINDOWS
        // lock order used everywhere else.
        let snapshot: Vec<LiveWebPage> = {
            let windows = WINDOWS.lock();
            windows
                .iter()
                .filter(|(_, w)| w.kind == WebviewKind::Web && w.loaded)
                .map(|(id, w)| LiveWebPage {
                    monitor_id: id.clone(),
                    label: w.label.clone(),
                    host_token: w.host_token.clone(),
                    audio_reactive: w.audio_reactive,
                    css_size: w.css_size,
                    last_cursor: w.last_cursor,
                    load_generation: w.load_generation,
                })
                .collect()
        };
        let live: Vec<LiveWebPage> = snapshot
            .into_iter()
            .filter(|page| playing(&page.monitor_id))
            .collect();
        if !live.is_empty() {
            let now = Instant::now();
            if live.iter().any(|p| p.audio_reactive) && throttle.ready(now) {
                if let Some(frame) = crate::audio_bridge::latest_frame() {
                    let js =
                        audio_dispatch_js(&pack_web_audio_frame(&frame.left_64, &frame.right_64));
                    for page in live.iter().filter(|p| p.audio_reactive) {
                        // A failed frame eval counts toward the loaded-crash
                        // streak in `eval`; dirty the next pass so the gated
                        // crash probe (step 1c) actually runs at threshold —
                        // step 4 executes outside the gate, so without this
                        // nothing reopens it for a page whose only failing
                        // evals are audio frames.
                        if !eval(&app, &page.label, &js) {
                            dispatch_dirty = true;
                        }
                    }
                }
            }
            if geoms_at.is_none_or(|t| t.elapsed() >= GEOMETRY_REFRESH) {
                geoms = monitor_geometries(&app);
                geoms_at = Some(now);
            }
            for page in &live {
                let sample = cursor.poll(&geoms, &page.monitor_id);
                let (w, h) = page.css_size;
                // Advance `last_cursor` only when every transition actually dispatched:
                // a failed/off-origin eval must be retried next pass, not recorded as
                // delivered (the page would miss the enter/leave edge forever).
                let mut all_dispatched = true;
                for (kind, pos) in cursor_transitions(page.last_cursor, sample) {
                    match cursor_event_js(kind, f64::from(pos[0]) * w, f64::from(pos[1]) * h) {
                        Ok(js) => {
                            all_dispatched &= eval(&app, &page.label, &js);
                        }
                        Err(err) => {
                            tracing::debug!("cursor event: {err}");
                            all_dispatched = false;
                        }
                    }
                }
                if !all_dispatched {
                    // Same crash-probe reopening as the audio frames above: a
                    // cursor-only page's failures must dirty the next pass so
                    // step 1c probes it instead of stranding it loaded-but-dead.
                    dispatch_dirty = true;
                }
                if all_dispatched {
                    // Key by label + the snapshot's host token, not the monitor id:
                    // a replacement window under the same monitor id must not inherit
                    // this page's cursor state (its transitions would be computed
                    // against a cursor position it never saw).
                    if let Some(win) = WINDOWS.lock().values_mut().find(|w| {
                        w.label == page.label
                            && w.host_token == page.host_token
                            && w.load_generation == page.load_generation
                    }) {
                        win.last_cursor = sample;
                    }
                }
            }
        }

        host.wait_for_change(epoch, bridge_wait(!live.is_empty(), has_windows));
    }
    close_all();
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::UniversalAdjustments;

    #[test]
    fn eval_failure_streak_counts_per_load_generation_and_resets_on_success() {
        // Same generation: failures accumulate, a success clears.
        assert_eq!(next_eval_failure_streak(5, 0, 5, false), (5, 1));
        assert_eq!(next_eval_failure_streak(5, 1, 5, false), (5, 2));
        assert_eq!(next_eval_failure_streak(5, 2, 5, true), (5, 0));
        // A new load generation restarts the count from this outcome alone
        // (the bump sites never touch the streak fields).
        assert_eq!(next_eval_failure_streak(5, 9, 6, false), (6, 1));
        assert_eq!(next_eval_failure_streak(5, 9, 6, true), (6, 0));
        // Saturation cannot wrap into a fresh page.
        assert_eq!(
            next_eval_failure_streak(5, u32::MAX, 5, false),
            (5, u32::MAX)
        );
    }

    #[test]
    fn preview_label_state_is_one_consistent_snapshot() {
        let now = Instant::now();
        // No window carries the label: nothing showable, pending or registered.
        assert_eq!(
            preview_label_state_from(now, "A", [("B", now)].into_iter()),
            PreviewLabelState::default()
        );
        // Reveal window in the future: registered + pending, not showable.
        assert_eq!(
            preview_label_state_from(now, "A", [("A", now + Duration::from_secs(1))].into_iter()),
            PreviewLabelState {
                can_show: false,
                reveal_pending: true,
                registered: true,
            }
        );
        // Reveal window elapsed: registered + showable, not pending. Other
        // labels never leak into the snapshot.
        assert_eq!(
            preview_label_state_from(
                now,
                "A",
                [("A", now), ("B", now + Duration::from_secs(1))].into_iter()
            ),
            PreviewLabelState {
                can_show: true,
                reveal_pending: false,
                registered: true,
            }
        );
    }

    #[test]
    fn awaiting_home_derivation_covers_unfinished_and_finished_but_failed_loads() {
        // Unfinished latest start: owed either way.
        assert!(awaiting_home_for_load(2, 1, false, false));
        assert!(awaiting_home_for_load(2, 1, false, true));
        // Finished-but-failed: owed only when no home navigation is queued.
        assert!(awaiting_home_for_load(2, 2, false, false));
        assert!(!awaiting_home_for_load(2, 2, false, true));
        // Loaded: never owed.
        assert!(!awaiting_home_for_load(2, 1, true, false));
        assert!(!awaiting_home_for_load(2, 2, true, false));
        // Never started: nothing finished (or failed) yet.
        assert!(!awaiting_home_for_load(0, 0, false, false));
    }

    #[test]
    fn loaded_crash_candidate_requires_loaded_current_generation_at_threshold() {
        assert!(loaded_eval_crash_candidate(
            true,
            5,
            5,
            LOADED_EVAL_CRASH_THRESHOLD
        ));
        assert!(!loaded_eval_crash_candidate(
            true,
            5,
            5,
            LOADED_EVAL_CRASH_THRESHOLD - 1
        ));
        // Not loaded: the home predicates own that window already.
        assert!(!loaded_eval_crash_candidate(
            false,
            5,
            5,
            LOADED_EVAL_CRASH_THRESHOLD + 10
        ));
        // A stale-generation streak never condemns the fresh page.
        assert!(!loaded_eval_crash_candidate(
            true,
            4,
            5,
            LOADED_EVAL_CRASH_THRESHOLD + 10
        ));
    }

    #[test]
    fn data_keys_are_stable_and_per_wallpaper() {
        assert_eq!(
            wallpaper_data_key("workshop:1"),
            wallpaper_data_key("workshop:1")
        );
        assert_ne!(
            wallpaper_data_key("workshop:1"),
            wallpaper_data_key("workshop:2")
        );
        assert_ne!(
            wallpaper_data_key_hex("workshop:1"),
            wallpaper_data_key_hex("local:1")
        );
        // The ready-token init script must not contain a literal token:
        // the `?t=` value must be built from the closure-held `token`
        // (`?t=' + token`) — required outright, not as one side of a
        // disjunction a tokenless (or literal-token) script would pass.
        let script = ready_token_script();
        assert!(
            script.contains("__truongpaper_ready__?t=' + token"),
            "ready signal must carry the closure token as ?t=: {script}"
        );
        assert!(script.contains("__truongpaper_set_ready_token"));
        // Hardened like the stage twin: `sent` latches only after the href
        // assignment, and `scheduled` only after both legs armed (or the
        // first leg's error propagates for a host retry).
        let href_at = script.find("window.location.href").unwrap();
        let sent_at = script.find("sent = true").unwrap();
        assert!(
            href_at < sent_at,
            "sent must latch after the assignment: {script}"
        );
        assert!(script.contains("if (!armed) throw firstError"), "{script}");
        let armed_at = script.find("if (!armed) throw firstError").unwrap();
        let scheduled_at = script.find("scheduled = true").unwrap();
        assert!(
            armed_at < scheduled_at,
            "scheduled must latch last: {script}"
        );
    }

    #[test]
    fn navigation_is_limited_to_our_own_origin() {
        let url = |s: &str| tauri::Url::parse(s).unwrap();
        // Top-level (WebView2): only the app origin.
        for ok in [
            "wpe://localhost/index.html",
            "http://wpe.localhost/index.html?x=1",
            "https://wpe.localhost/a/b.html",
            "about:blank",
        ] {
            assert!(wallpaper_navigation_allowed(&url(ok), false), "{ok}");
        }
        for bad in [
            "https://example.com/",
            "http://wpe.localhost.evil.example/",
            // A non-default port is a different origin: the JS guard's
            // `location.host` includes it, so Rust must reject it too.
            "http://wpe.localhost:9090/index.html",
            "https://wpe.localhost:9090/a/b.html",
            "wpe://localhost:9090/index.html",
            "wpe://evil/index.html",
            "file:///etc/passwd",
            "data:text/html,hi",
            "blob:https://wpe.localhost/1",
            "about:srcdoc",
            "tel:123",
        ] {
            assert!(!wallpaper_navigation_allowed(&url(bad), false), "{bad}");
        }
        // WKWebView also reports iframe navigations: embeds work, local files and app schemes
        // stay blocked.
        for ok in [
            "https://player.example/embed",
            "data:text/html,hi",
            "wpe://localhost/x",
        ] {
            assert!(wallpaper_navigation_allowed(&url(ok), true), "{ok}");
        }
        for bad in [
            "file:///etc/passwd",
            "tel:123",
            "wpe://evil/x",
            "javascript:alert(1)",
        ] {
            assert!(!wallpaper_navigation_allowed(&url(bad), true), "{bad}");
        }
    }

    #[test]
    fn eval_origin_is_strict_and_scripts_are_guarded() {
        let url = |s: &str| tauri::Url::parse(s).unwrap();
        for ok in [
            "wpe://localhost/index.html",
            "http://wpe.localhost/index.html",
            "https://wpe.localhost/a/b.html",
        ] {
            assert!(wallpaper_origin_allowed(&url(ok)), "{ok}");
        }
        for bad in [
            "https://example.com/",
            "http://wpe.localhost.evil.example/",
            // Port-bearing hosts: `location.host` in the page includes a
            // non-default port, so the guarded scripts no-op there — the
            // Rust gate must refuse the same origins instead of passing
            // the page and recording it loaded on eval success.
            "http://wpe.localhost:9090/index.html",
            "https://wpe.localhost:8443/a/b.html",
            "wpe://localhost:9090/index.html",
            "wpe://evil/index.html",
            "wpe://localhost@evil/x",
            "file:///etc/passwd",
            "data:text/html,hi",
            "about:blank",
        ] {
            assert!(!wallpaper_origin_allowed(&url(bad)), "{bad}");
        }
        // Ready handshake needs this build's token on our origin.
        let token = next_ready_token();
        assert!(is_ready_path(&url("wpe://localhost/__truongpaper_ready__")));
        assert!(is_ready_signal(
            &url(&format!("wpe://localhost/__truongpaper_ready__?t={token}")),
            &token
        ));
        assert!(!is_ready_signal(
            &url("wpe://localhost/__truongpaper_ready__"),
            &token
        ));
        assert!(!is_ready_signal(
            &url("wpe://localhost/__truongpaper_ready__?t=stale-token"),
            &token
        ));
        assert!(!is_ready_path(&url(
            "https://example.com/__truongpaper_ready__"
        )));
        // Tokens are unique per call and JS/URL-safe.
        let other = next_ready_token();
        assert_ne!(token, other);
        assert!(token.chars().all(|c| c.is_ascii_hexdigit()));
        // Guarded scripts keep the payload verbatim inside the origin block.
        let guarded = guarded_script("window.__x?.(1);");
        assert!(guarded.starts_with("if (((location.protocol === 'wpe:'"));
        assert!(
            guarded.contains("!location.port"),
            "JS guard must carry the same port rule as the Rust origin check: {guarded}"
        );
        assert!(guarded.contains("window.__x?.(1);"));
        assert!(guarded.trim_end().ends_with('}'));
        // The ready-token script carries no literal token: the backend hands it over
        // through the setter after load, and the signal polls for it.
        let ready_script = ready_token_script();
        assert!(!ready_script.contains(&token), "token must not be embedded");
        assert!(ready_script.contains("__truongpaper_set_ready_token"));
        assert!(ready_script.contains("?t=' + token"));
    }

    #[test]
    fn on_load_history_keeps_latest_value_per_property_key() {
        fn dispatch(props: &str) -> String {
            format!("window.__truongpaper_dispatch_properties({props}, null);")
        }
        let mut scripts = vec![dispatch(r#"{"a":{"value":1},"b":{"value":2}}"#)];
        // A later forward for `a` shrinks the earlier one to just `b`.
        record_on_load_script(&mut scripts, &dispatch(r#"{"a":{"value":3}}"#));
        assert_eq!(
            scripts,
            vec![
                dispatch(r#"{"b":{"value":2}}"#),
                dispatch(r#"{"a":{"value":3}}"#),
            ]
        );
        // Re-forwarding an identical script collapses to one (latest) copy.
        record_on_load_script(&mut scripts, &dispatch(r#"{"a":{"value":3}}"#));
        assert_eq!(scripts.len(), 2);
        // A files snapshot supersedes earlier files snapshots entirely.
        record_on_load_script(
            &mut scripts,
            "window.__truongpaper_files_by_prop = {\"d\":[\"x\"]};",
        );
        record_on_load_script(
            &mut scripts,
            "window.__truongpaper_files_by_prop = {\"d\":[\"y\"]};",
        );
        assert_eq!(
            scripts
                .iter()
                .filter(|s| s.contains("files_by_prop"))
                .count(),
            1
        );
        // The history stays bounded under a forward flood.
        for i in 0..(MAX_ON_LOAD_HISTORY * 3) {
            record_on_load_script(&mut scripts, &format!("forward({i});"));
        }
        assert!(scripts.len() <= MAX_ON_LOAD_HISTORY);
    }

    #[test]
    fn eval_retry_reconstruction_projects_a_cap_merged_superset() {
        fn dispatch(props: &str) -> String {
            format!("window.__truongpaper_dispatch_properties({props}, null);")
        }
        // The history cap shed `{"a":...}` into the next retained dispatch,
        // so the recorded script is a superset of the failed retry (the
        // next dispatch's original): reconstruction must intersect the
        // recorded payload with the failed script's keys instead of
        // requiring a subset, which would drop the retry entirely.
        let recorded = vec![dispatch(r#"{"a":{"value":1},"b":{"value":2}}"#)];
        assert_eq!(
            retry_effective_scripts(&recorded, &dispatch(r#"{"b":{"value":2}}"#)),
            vec![dispatch(r#"{"b":{"value":2}}"#)]
        );
        // Shed keys outside the failed script's payload are not replayed
        // from this retry, and retained keys keep their recorded values.
        assert_eq!(
            retry_effective_scripts(&recorded, &dispatch(r#"{"a":{"value":1},"b":{"value":9}}"#)),
            vec![dispatch(r#"{"a":{"value":1},"b":{"value":2}}"#)]
        );
        // The partially superseded case still works: a newer forward
        // stripped `a` from the recorded copy, and only `b` retries.
        let shrunk = vec![dispatch(r#"{"b":{"value":2}}"#)];
        assert_eq!(
            retry_effective_scripts(&shrunk, &dispatch(r#"{"a":{"value":1},"b":{"value":2}}"#)),
            vec![dispatch(r#"{"b":{"value":2}}"#)]
        );
        // A verbatim recorded retry is replayed as-is, and a retry with no
        // retained keys anywhere is fully superseded (dropped).
        let failed = dispatch(r#"{"b":{"value":2}}"#);
        assert_eq!(
            retry_effective_scripts(&[failed.clone()], &failed),
            vec![failed]
        );
        assert!(retry_effective_scripts(&shrunk, &dispatch(r#"{"z":{"value":1}}"#)).is_empty());
    }

    #[test]
    fn dispatch_mentioning_files_token_is_not_a_files_snapshot() {
        let files = "window.__truongpaper_files_by_prop = {\"d\":[\"x\"]};";
        let mut scripts = vec![files.to_string()];
        // A property dispatch whose JSON payload mentions the files token:
        // it strips earlier dispatch keys, but must not supersede the real
        // files assignment recorded before it.
        record_on_load_script(
            &mut scripts,
            r#"window.__truongpaper_dispatch_properties({"note":{"value":"__truongpaper_files_by_prop"}, "a":{"value":1}}, null);"#,
        );
        assert!(
            scripts.iter().any(|s| s == files),
            "real files assignment survives a token-mentioning dispatch: {scripts:?}"
        );
        assert!(is_files_by_prop_script(files));
        assert!(!is_files_by_prop_script(
            r#"window.__truongpaper_dispatch_properties({"note":"window.__truongpaper_files_by_prop = {};"}, null);"#
        ));
        assert!(!is_files_by_prop_script(
            "window.__truongpaper_files_by_prop;"
        ));
        // A later genuine files snapshot still supersedes the earlier one only.
        record_on_load_script(
            &mut scripts,
            "window.__truongpaper_files_by_prop = {\"d\":[\"y\"]};",
        );
        assert_eq!(
            scripts
                .iter()
                .filter(|s| is_files_by_prop_script(s))
                .count(),
            1
        );
        assert!(scripts
            .iter()
            .any(|s| s.contains("__truongpaper_dispatch_properties")));
    }

    #[test]
    fn bridge_ticks_fast_only_for_live_web_pages() {
        assert_eq!(bridge_wait(true, true), ACTIVE_TICK);
        assert_eq!(bridge_wait(false, true), WINDOW_TICK);
        assert_eq!(bridge_wait(false, false), IDLE_TICK);
        assert!(WINDOW_TICK >= Duration::from_secs(1));
    }

    #[test]
    fn labels_are_sanitized() {
        assert_eq!(wallpaper_window_label("DISPLAY-1"), "wallpaper-DISPLAY-1");
        assert_eq!(
            wallpaper_window_label("LG UltraFine #2"),
            "wallpaper-LG_UltraFine__2"
        );
        assert_eq!(
            wallpaper_window_label("\\\\.\\DISPLAY1"),
            "wallpaper-____DISPLAY1"
        );
        assert_eq!(wallpaper_window_label("Écran"), "wallpaper-_cran");
        let label = wallpaper_window_label("a/b:c");
        assert!(label
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_'));
    }

    #[test]
    fn pause_scripts_per_kind() {
        assert_eq!(
            pause_script(WebviewKind::Video, true, "tok"),
            "window.__truongpaper_set_paused(true);"
        );
        assert_eq!(
            pause_script(WebviewKind::Video, false, "tok"),
            "window.__truongpaper_set_paused(false);"
        );
        assert_eq!(
            pause_script(WebviewKind::Web, true, "tok"),
            "window.__truongpaper_set_paused?.(\"tok\", true);"
        );
        assert_eq!(
            pause_script(WebviewKind::Web, false, "tok"),
            "window.__truongpaper_set_paused?.(\"tok\", false);"
        );
    }

    #[test]
    fn pause_updates_go_only_to_loaded_windows_that_changed() {
        let w = |id: &str, kind, loaded, sent| WindowPauseState {
            monitor_id: id.into(),
            label: wallpaper_window_label(id),
            kind,
            loaded,
            paused_sent: sent,
            host_token: format!("tok-{id}"),
            load_generation: 0,
        };
        let windows = [
            w("A", WebviewKind::Video, true, None),
            w("B", WebviewKind::Web, true, Some(false)),
            w("C", WebviewKind::Web, false, None),
            w("D", WebviewKind::Video, true, Some(true)),
        ];
        // A and D playing; B and C paused.
        let playing = |id: &str| id == "A" || id == "D";
        let plan = plan_pause_updates(&windows, playing);
        assert_eq!(
            plan,
            vec![
                ("wallpaper-A".to_string(), video_set_paused_js(false), false),
                (
                    "wallpaper-B".to_string(),
                    pause_script(WebviewKind::Web, true, "tok-B"),
                    true
                ),
                ("wallpaper-D".to_string(), video_set_paused_js(false), false),
            ]
        );
        // Nothing to send once every loaded window is in sync.
        let synced = [
            w("A", WebviewKind::Video, true, Some(false)),
            w("B", WebviewKind::Web, true, Some(true)),
        ];
        assert!(plan_pause_updates(&synced, playing).is_empty());
    }

    #[test]
    fn audio_push_is_throttled_to_60_hz() {
        let mut t = AudioPushThrottle::new();
        let t0 = Instant::now();
        assert!(t.ready(t0));
        assert!(!t.ready(t0 + Duration::from_millis(5)));
        assert!(!t.ready(t0 + Duration::from_millis(16)));
        assert!(t.ready(t0 + Duration::from_millis(17)));
        assert!(!t.ready(t0 + Duration::from_millis(20)));
        assert!(t.ready(t0 + Duration::from_millis(40)));
        // Clock going backwards never panics and does not push.
        assert!(!t.ready(t0));
    }

    #[test]
    fn windows_follow_their_monitor_and_close_when_it_disconnects() {
        let monitor = |id: &str, x: i32, w: u32, scale: f64| LiveMonitor {
            id: id.into(),
            name: id.into(),
            width: w,
            height: 2160,
            x,
            y: 0,
            scale_factor: scale,
            is_primary: x == 0,
        };
        let windows = vec![
            (
                "BUILTIN".to_string(),
                (0.0, 0.0, 1920.0, 1080.0),
                "tok-builtin".to_string(),
            ),
            (
                "EXT".to_string(),
                (1920.0, 0.0, 3840.0, 2160.0),
                "tok-ext".to_string(),
            ),
            (
                "GONE".to_string(),
                (0.0, 0.0, 1920.0, 1080.0),
                "tok-gone".to_string(),
            ),
        ];
        // BUILTIN switched from 2x to 1x scaling; EXT is unchanged; GONE was unplugged.
        let live = vec![
            monitor("BUILTIN", 0, 3840, 1.0),
            monitor("EXT", 3840, 3840, 1.0),
        ];
        let plan = plan_geometry_updates(&windows, &live, false);
        assert_eq!(
            plan,
            vec![
                GeometryUpdate::Place {
                    monitor_id: "BUILTIN".into(),
                    host_token: "tok-builtin".into(),
                    logical: (0.0, 0.0, 3840.0, 2160.0),
                    physical: (0, 0, 3840, 2160),
                },
                GeometryUpdate::Place {
                    monitor_id: "EXT".into(),
                    host_token: "tok-ext".into(),
                    logical: (3840.0, 0.0, 3840.0, 2160.0),
                    physical: (3840, 0, 3840, 2160),
                },
                GeometryUpdate::Close {
                    monitor_id: "GONE".into(),
                    host_token: "tok-gone".into(),
                },
            ]
        );
        // Unchanged windows are left alone unless the desktop surfaces were recreated.
        let settled = vec![(
            "EXT".to_string(),
            live[1].logical_rect(),
            "tok-ext".to_string(),
        )];
        assert!(plan_geometry_updates(&settled, &live, false).is_empty());
        assert_eq!(plan_geometry_updates(&settled, &live, true).len(), 1);
        // A failed monitor query never closes everything.
        assert!(plan_geometry_updates(&windows, &[], true).is_empty());
    }

    #[test]
    fn windows_are_kept_only_while_the_host_shows_them() {
        let window = WebWindow {
            label: "wallpaper-A".into(),
            url: "wpe://localhost/index.html".into(),
            kind: WebviewKind::Web,
            wallpaper_id: "w1".into(),
            audio_reactive: false,
            loaded: true,
            revealed: false,
            awaiting_home: false,
            home_queued_generation: None,
            home_queued_at: None,
            finished_home_failures: 0,
            finished_home_at: None,
            on_load_scripts: vec![],
            preview_ready_at: Instant::now(),
            paused_sent: None,
            load_generation: 0,
            eval_failure_generation: 0,
            eval_failures: 0,
            os_suspended: false,
            audio_sent: None,
            logical: (0.0, 0.0, 100.0, 100.0),
            css_size: (100.0, 100.0),
            last_cursor: None,
            host_token: "tok".into(),
        };
        let host = WallpaperHost::new();
        host.set_source(
            "A",
            crate::models::WallpaperSource::Workshop {
                wallpaper_id: "w1".into(),
            },
            Some("w1".into()),
            Default::default(),
        );
        host.set_runtime(
            "A",
            ActiveRuntime::Webview {
                kind: WebviewKind::Web,
                label: "wallpaper-A".into(),
                preview_path: None,
            },
            UniversalAdjustments::default(),
            false,
        );
        assert!(window_matches_host(&window, host.monitor("A").as_ref()));
        // Same monitor now shows a video page: the web window must go.
        host.set_runtime(
            "A",
            ActiveRuntime::Webview {
                kind: WebviewKind::Video,
                label: "wallpaper-A".into(),
                preview_path: None,
            },
            UniversalAdjustments::default(),
            false,
        );
        assert!(!window_matches_host(&window, host.monitor("A").as_ref()));
        host.ensure_photo_runtime("A");
        assert!(!window_matches_host(&window, host.monitor("A").as_ref()));
        let generation = host.set_photo("A", "photo.jpg".into(), None);
        assert!(keep_outgoing_window(host.monitor("A").as_ref(), true));
        host.note_presented("A", generation - 1);
        assert!(keep_outgoing_window(host.monitor("A").as_ref(), true));
        host.note_presented("A", generation);
        assert!(!keep_outgoing_window(host.monitor("A").as_ref(), true));
        assert!(!window_matches_host(&window, None));
    }

    #[test]
    fn audio_updates_follow_owner_and_volume_changes() {
        let mut adj = std::collections::HashMap::new();
        let loud = UniversalAdjustments {
            volume: 0.5,
            ..UniversalAdjustments::default()
        };
        adj.insert("A".to_string(), loud);
        adj.insert(
            "B".to_string(),
            UniversalAdjustments {
                muted: true,
                ..loud
            },
        );
        let state = |id: &str, kind, loaded, sent: Option<String>| WindowAudioState {
            monitor_id: id.into(),
            label: format!("wallpaper-{id}"),
            kind,
            loaded,
            audio_sent: sent,
            host_token: format!("tok-{id}"),
            load_generation: 0,
        };
        let windows = [
            state("A", WebviewKind::Web, true, None),
            state("B", WebviewKind::Web, true, None),
            state("C", WebviewKind::Web, false, None),
            state("D", WebviewKind::Web, true, None),
        ];
        let plan = plan_audio_updates(&windows, &adj);
        assert_eq!(
            plan,
            vec![
                (
                    "wallpaper-A".to_string(),
                    audio_script(WebviewKind::Web, &adj["A"], "tok-A")
                ),
                (
                    "wallpaper-B".to_string(),
                    audio_script(WebviewKind::Web, &adj["B"], "tok-B")
                ),
            ],
            "unloaded windows and windows without host state are skipped"
        );
        assert!(plan[0]
            .1
            .starts_with(&web_volume_script(0.5, false, "tok-A")));
        assert!(plan[1]
            .1
            .starts_with(&web_volume_script(0.5, true, "tok-B")));
        assert!(plan[0].1.contains("__truongpaper_apply_web_adjustments"));
        // A speed change alone resends the script.
        let mut faster = adj.clone();
        faster.get_mut("A").unwrap().playback_speed = 2.0;
        let synced_a = [state("A", WebviewKind::Web, true, Some(plan[0].1.clone()))];
        let resend = plan_audio_updates(&synced_a, &faster);
        assert_eq!(resend.len(), 1);
        assert!(resend[0].1.contains("\"playbackSpeed\":2.0"));
        let synced = [
            state("A", WebviewKind::Web, true, Some(plan[0].1.clone())),
            state("B", WebviewKind::Web, true, Some(plan[1].1.clone())),
        ];
        assert!(plan_audio_updates(&synced, &adj).is_empty());
        let video = plan_audio_updates(&[state("A", WebviewKind::Video, true, None)], &adj);
        assert!(video[0]
            .1
            .starts_with("window.__truongpaper_apply_video_adjustments("));
    }

    #[test]
    fn os_suspend_only_for_covered_or_hidden_not_user_pause_or_battery() {
        use MonitorPlaybackPolicy::*;
        assert!(os_suspend_wanted(PausedFullscreen, false));
        assert!(os_suspend_wanted(PausedMaximized, false));
        assert!(os_suspend_wanted(PausedDisplaySleep, false));
        assert!(os_suspend_wanted(Playing, true));
        assert!(!os_suspend_wanted(Playing, false));
        assert!(!os_suspend_wanted(PausedBattery, false));
    }

    #[test]
    fn reassert_targets_loaded_windows_that_should_be_awake() {
        let windows = [
            ("a".to_string(), true, false),
            ("b".to_string(), true, true),
            ("c".to_string(), false, false),
        ];
        assert_eq!(plan_reassert(&windows), ["a"]);
    }

    #[test]
    fn suspend_requests_are_sequenced_and_retried_after_a_delay() {
        let label = "seq-test-window";
        let (first, _) = next_suspend_request(label, true);
        assert!(is_latest_suspend(label, first));
        assert!(!suspend_allowed(label), "a pending suspend closes the gate");
        let (resume, _) = next_suspend_request(label, false);
        assert!(
            !is_latest_suspend(label, first),
            "a late completion is ignored"
        );
        assert!(is_latest_suspend(label, resume));
        assert!(suspend_allowed(label), "a resume opens the gate");
        let now = Instant::now();
        assert!(suspend_gate_open(None, now));
        assert!(!suspend_gate_open(Some(now + SUSPEND_RETRY), now));
        assert!(suspend_gate_open(Some(now), now + SUSPEND_RETRY));
    }

    #[test]
    fn load_finish_reset_invalidates_stale_suspend_outcomes() {
        let label = "load-reset-test-window";
        let (seq, outcome) = next_suspend_request(label, false);
        outcome.store(SUSPEND_FAILED, Ordering::Release);
        // Load finish for a fresh page.
        clear_suspend_backoff(label);
        assert!(
            !is_latest_suspend(label, seq),
            "a late pre-reload completion must not flip the fresh page"
        );
        assert!(resume_allowed(label), "fresh page gate starts open");
        // Consuming outcomes after the reset must not re-arm the stale
        // failed-resume backoff against the fresh page.
        let _ = sync_suspend_outcomes();
        assert!(
            resume_allowed(label),
            "stale failed outcome must not re-arm the resume backoff"
        );
        // Even a late store into the pre-reload outcome atomic is inert:
        // the gate now holds a fresh pending atomic.
        outcome.store(SUSPEND_FAILED, Ordering::Release);
        let _ = sync_suspend_outcomes();
        assert!(resume_allowed(label));
    }

    #[test]
    fn os_suspend_plan_lists_only_loaded_changes() {
        let w = |l: &str, loaded, wanted, applied| (l.to_string(), loaded, wanted, applied);
        let plan = plan_os_suspend(&[
            w("A", true, true, false),
            w("B", true, false, true),
            w("C", true, true, true),
            w("D", false, true, false),
        ]);
        assert_eq!(plan, vec![("A".into(), true), ("B".into(), false)]);
    }
}
