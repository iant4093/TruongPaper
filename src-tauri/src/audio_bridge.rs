//! System-audio loopback bridge.
//!
//! Capture is demand-owned: removing or pausing the last audio-reactive wallpaper stops the
//! worker and releases its capture backend. Demand starts a fresh worker on resume.

use parking_lot::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::Arc;
use truongpaper_audio::AudioSpectrumFrame;

type FrameReader = Box<dyn Fn() -> Arc<AudioSpectrumFrame> + Send + Sync>;

struct AudioBridge {
    read: FrameReader,
    all_paused: Arc<AtomicBool>,
    gain: Arc<AtomicU32>,
    /// Dropping the bridge drops the last handle, which stops and joins the worker.
    _worker: truongpaper_audio::AudioWorkerHandle,
}

/// Requested analyzer rate (`f32::to_bits`), applied to the running worker and to new ones.
static TICK_HZ: AtomicU32 = AtomicU32::new(0x4270_0000); // 60.0

/// Analyzer tick rate for a render fps cap: `min(60, fps)`, never below 5.
pub fn analyzer_hz(fps: u32) -> f32 {
    (fps as f32).clamp(5.0, 60.0)
}

/// Sanitized analyzer rate: finite values clamp to `5..=60` Hz, non-finite resets to 60 Hz
/// (the same rule as the audio crate's `tick_period_for_hz`).
fn sanitized_tick_hz(hz: f32) -> f32 {
    if hz.is_finite() {
        hz.clamp(5.0, 60.0)
    } else {
        60.0
    }
}

/// Aligns the analyzer tick with the render frame rate (no-op when unchanged).
///
/// The stored rate is swapped *while holding* `BRIDGE`: publishing a freshly started bridge
/// re-reads it under the same lock (see [`set_demand`]), so a tick change can neither be lost
/// between a worker start and its publish nor overwritten by a stale swap that lost the race.
pub fn set_tick_hz(hz: f32) {
    let hz = sanitized_tick_hz(hz);
    let bits = hz.to_bits();
    let bridge = BRIDGE.lock();
    if TICK_HZ.swap(bits, Ordering::Relaxed) == bits {
        return;
    }
    if let Some(bridge) = bridge.as_ref() {
        bridge._worker.set_tick_hz(hz);
    }
}

static BRIDGE: Mutex<Option<AudioBridge>> = parking_lot::const_mutex(None);

/// Bumped on every [`set_demand`] call. A `Some` caller that started its worker outside the
/// lock only publishes when its sequence is still the latest demand: a concurrent `None`
/// (demand withdrawn) or a newer `Some` bumped the counter while the start was in flight, so
/// the stale bridge is dropped instead of resurrecting demand nobody wants any more.
static DEMAND_SEQ: AtomicU64 = AtomicU64::new(0);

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
            let seq = DEMAND_SEQ.fetch_add(1, Ordering::AcqRel) + 1;
            let gain = sensitivity_gain(sensitivity).to_bits();
            let running = {
                let current = BRIDGE.lock();
                current.as_ref().map(|bridge| {
                    bridge.gain.store(gain, Ordering::Relaxed);
                    bridge.all_paused.store(false, Ordering::Relaxed);
                    bridge._worker.resume();
                })
            };
            if running.is_some() {
                return;
            }
            let Some(bridge) = start() else {
                return;
            };
            bridge.gain.store(gain, Ordering::Relaxed);
            // Publish only if this demand is still the latest one: a concurrent `None` (or a
            // `Some` that started its own worker) bumped `DEMAND_SEQ` while `start` ran
            // outside the lock, and publishing unconditionally would resurrect withdrawn
            // demand. When a winner already holds the slot and this call is still the latest
            // demand, re-apply this call's gain (and the resume) to the winner before
            // dropping our duplicate, so the loser's sensitivity is not lost.
            let loser = {
                let mut current = BRIDGE.lock();
                if DEMAND_SEQ.load(Ordering::Acquire) != seq {
                    Some(bridge)
                } else if let Some(winner) = current.as_ref() {
                    winner.gain.store(gain, Ordering::Relaxed);
                    winner.all_paused.store(false, Ordering::Relaxed);
                    winner._worker.resume();
                    Some(bridge)
                } else {
                    // Re-apply the requested tick under the lock: `start` read it before this
                    // point, and `set_tick_hz` only swaps it while holding `BRIDGE`, so this
                    // read is the latest one (no lost tick update).
                    bridge
                        ._worker
                        .set_tick_hz(f32::from_bits(TICK_HZ.load(Ordering::Relaxed)));
                    *current = Some(bridge);
                    None
                }
            };
            // A concurrent caller won the race (or demand moved on): stop our duplicate
            // outside the lock.
            drop(loser);
        }
        None => {
            // Bump first, so a worker start already in flight fails its publish check.
            DEMAND_SEQ.fetch_add(1, Ordering::AcqRel);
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

#[cfg(test)]
mod tests {
    use super::*;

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
    fn tick_hz_is_sanitized_and_stored_without_a_worker() {
        assert_eq!(sanitized_tick_hz(30.0), 30.0);
        assert_eq!(sanitized_tick_hz(240.0), 60.0);
        assert_eq!(sanitized_tick_hz(1.0), 5.0);
        assert_eq!(sanitized_tick_hz(f32::NAN), 60.0);
        assert_eq!(sanitized_tick_hz(f32::INFINITY), 60.0);
        // With no bridge running the rate is only stored (applied on the next start); the
        // publish path re-reads it under the lock. Restore the default for other tests.
        set_tick_hz(30.0);
        assert_eq!(f32::from_bits(TICK_HZ.load(Ordering::Relaxed)), 30.0);
        set_tick_hz(30.0);
        assert_eq!(f32::from_bits(TICK_HZ.load(Ordering::Relaxed)), 30.0);
        set_tick_hz(60.0);
        assert_eq!(f32::from_bits(TICK_HZ.load(Ordering::Relaxed)), 60.0);
    }

    #[test]
    fn no_frames_before_the_worker_starts() {
        // Only the `None` path runs here: starting the worker would open an audio device.
        set_demand(None);
        assert!(BRIDGE.lock().is_none());
        assert!(latest_frame().is_none());
    }
}
