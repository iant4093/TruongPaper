//! System-audio loopback bridge.
//!
//! Capture is demand-owned: removing or pausing the last audio-reactive wallpaper stops the
//! worker and releases its capture backend. Demand starts a fresh worker on resume.

use parking_lot::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use truongpaper_audio::AudioSpectrumFrame;

type FrameReader = Box<dyn Fn() -> Arc<AudioSpectrumFrame> + Send + Sync>;

struct AudioBridge {
    read: FrameReader,
    all_paused: Arc<AtomicBool>,
    gain: Arc<AtomicU32>,
    started: Instant,
    /// Dropping the bridge drops the last handle, which stops and joins the worker.
    _worker: truongpaper_audio::AudioWorkerHandle,
}

/// Requested analyzer rate (`f32::to_bits`), applied to the running worker and to new ones.
static TICK_HZ: AtomicU32 = AtomicU32::new(0x4270_0000); // 60.0

/// Analyzer tick rate for a render fps cap: `min(60, fps)`, never below 5.
pub fn analyzer_hz(fps: u32) -> f32 {
    (fps as f32).clamp(5.0, 60.0)
}

/// Aligns the analyzer tick with the render frame rate (no-op when unchanged).
pub fn set_tick_hz(hz: f32) {
    let bits = hz.to_bits();
    if TICK_HZ.swap(bits, Ordering::Relaxed) == bits {
        return;
    }
    if let Some(bridge) = BRIDGE.lock().as_ref() {
        bridge._worker.set_tick_hz(hz);
    }
}

static BRIDGE: Mutex<Option<AudioBridge>> = parking_lot::const_mutex(None);

fn start() -> Option<AudioBridge> {
    let all_paused = Arc::new(AtomicBool::new(false));
    let gain = Arc::new(AtomicU32::new(1.0f32.to_bits()));
    // `Arc<ArcSwap<AudioSpectrumFrame>>`; the type comes from the worker signature (the
    // `arc-swap` crate is not a direct dependency of this package).
    let latest = Arc::default();
    let worker = truongpaper_audio::start_audio_loopback_worker(
        Arc::clone(&latest),
        Arc::clone(&gain),
        Arc::clone(&all_paused),
    )
    .map_err(|error| tracing::warn!("could not start the audio analyzer thread: {error}"))
    .ok()?;
    worker.set_tick_hz(f32::from_bits(TICK_HZ.load(Ordering::Relaxed)));
    tracing::info!("system audio loopback worker started");
    Some(AudioBridge {
        read: Box::new(move || latest.load_full()),
        all_paused,
        gain,
        started: Instant::now(),
        _worker: worker,
    })
}

/// Sanitized analyzer gain for `UniversalAdjustments::audio_sensitivity`.
pub fn sensitivity_gain(sensitivity: f32) -> f32 {
    if sensitivity.is_finite() {
        sensitivity.clamp(0.0, 5.0)
    } else {
        1.0
    }
}

/// `Some(sensitivity)` = an audio-reactive wallpaper is playing (starts / resumes the worker);
/// `None` suspends it: the worker stops, joins and releases the capture device.
///
/// The capture device is started and stopped outside the `BRIDGE` mutex, so
/// [`latest_frame`] never waits on a slow device open or on a worker join.
pub fn set_demand(demand: Option<f32>) {
    match demand {
        Some(sensitivity) => {
            let gain = sensitivity_gain(sensitivity).to_bits();
            let running = {
                let current = BRIDGE.lock();
                current.as_ref().map(|bridge| {
                    bridge.gain.store(gain, Ordering::Relaxed);
                    bridge.all_paused.store(false, Ordering::Relaxed);
                })
            };
            if running.is_some() {
                return;
            }
            let Some(bridge) = start() else {
                return;
            };
            bridge.gain.store(gain, Ordering::Relaxed);
            let loser = {
                let mut current = BRIDGE.lock();
                if current.is_none() {
                    *current = Some(bridge);
                    None
                } else {
                    Some(bridge)
                }
            };
            // A concurrent caller won the race: stop our duplicate outside the lock.
            drop(loser);
        }
        None => {
            let old = BRIDGE.lock().take();
            drop(old);
        }
    }
}

/// Newest spectrum frame, or `None` while the worker is not running / suspended.
pub fn latest_frame() -> Option<Arc<AudioSpectrumFrame>> {
    let current = BRIDGE.lock();
    let bridge = current.as_ref()?;
    if bridge.all_paused.load(Ordering::Relaxed) {
        return None;
    }
    Some((bridge.read)())
}

/// Time the worker gets to open its capture device before it counts as not capturing.
const CAPTURE_GRACE: Duration = Duration::from_secs(2);

/// Whether system sound reaches audio-reactive wallpapers: `None` while none is playing,
/// `Some(false)` when no capture device could be opened (Mac without a loopback device).
#[tauri::command]
pub fn audio_capture_status() -> Option<bool> {
    let current = BRIDGE.lock();
    let bridge = current.as_ref()?;
    if bridge.all_paused.load(Ordering::Relaxed) {
        return None;
    }
    Some(bridge._worker.is_capturing() || bridge.started.elapsed() < CAPTURE_GRACE)
}

// Creator borrows the shared loopback while the user is monitoring. The short
// lease releases the device even if Studio crashes without sending a stop.
static CREATOR_UNTIL: Mutex<Option<Instant>> = parking_lot::const_mutex(None);
const CREATOR_LEASE: Duration = Duration::from_secs(2);

pub(crate) fn creator_remaining() -> Option<Duration> {
    CREATOR_UNTIL
        .lock()
        .and_then(|end| end.checked_duration_since(Instant::now()))
}

#[tauri::command]
pub async fn creator_audio_sample(stop: Option<bool>) -> Option<Vec<f32>> {
    let now = Instant::now();
    let listening = !stop.unwrap_or(false);
    let changed = {
        let mut end = CREATOR_UNTIL.lock();
        let was_active = end.is_some_and(|t| t > now);
        *end = listening.then_some(now + CREATOR_LEASE);
        listening != was_active
    };
    if changed {
        crate::wallpaper_webview::wake_bridge();
    }
    if !listening || crate::power::rendering_suspended() {
        return None;
    }
    let bridge = BRIDGE.lock();
    let Some(active) = bridge.as_ref() else {
        return Some(vec![]);
    };
    if !active._worker.is_capturing() {
        return (active.started.elapsed() < CAPTURE_GRACE).then(Vec::new);
    }
    Some((active.read)().web_stereo_128.to_vec())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn creator_monitor_lease_expires_and_stops_without_a_device() {
        // No host is running in this test. Sampling itself must never start a worker.
        let _ = creator_audio_sample(None).await;
        assert!(creator_remaining().is_some_and(|left| left <= CREATOR_LEASE));
        *CREATOR_UNTIL.lock() = Some(Instant::now() - Duration::from_millis(1));
        assert_eq!(creator_remaining(), None);
        let _ = creator_audio_sample(None).await;
        assert_eq!(creator_audio_sample(Some(true)).await, None);
        assert_eq!(creator_remaining(), None);
        assert!(latest_frame().is_none());
    }

    #[test]
    fn sensitivity_is_clamped() {
        assert_eq!(sensitivity_gain(2.0), 2.0);
        assert_eq!(sensitivity_gain(9.0), 5.0);
        assert_eq!(sensitivity_gain(-1.0), 0.0);
        assert_eq!(sensitivity_gain(f32::NAN), 1.0);
    }

    #[test]
    fn analyzer_follows_the_fps_cap_up_to_sixty() {
        assert_eq!(analyzer_hz(30), 30.0);
        assert_eq!(analyzer_hz(144), 60.0);
        assert_eq!(analyzer_hz(1), 5.0);
        assert_eq!(
            truongpaper_audio::tick_period_for_hz(30.0),
            std::time::Duration::from_secs_f64(1.0 / 30.0)
        );
    }

    #[test]
    fn no_frames_before_the_worker_starts() {
        // Only the `None` path runs here: starting the worker would open an audio device.
        set_demand(None);
        assert!(BRIDGE.lock().is_none());
        assert!(latest_frame().is_none());
        assert_eq!(audio_capture_status(), None);
    }
}
