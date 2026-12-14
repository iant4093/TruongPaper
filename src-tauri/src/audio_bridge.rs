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

/// When a failed worker spawn may be retried from the demand path
/// ([`latest_frame`], called every frame) instead of waiting for the next
/// host-epoch-gated `set_demand`: a transient spawn failure (device busy at
/// login) otherwise left demand wanted but workerless until some unrelated
/// host change re-ran the bridge pass. Paced by [`SPAWN_RETRY_DELAY`] so a
/// persistently failing spawn cannot churn a thread per frame; an explicit
/// `set_demand` always retries immediately regardless of this timestamp.
static SPAWN_RETRY_AT: Mutex<Option<Instant>> = parking_lot::const_mutex(None);
const SPAWN_RETRY_DELAY: Duration = Duration::from_secs(1);

fn spawn_retry_deadline(now: Instant) -> Instant {
    now + SPAWN_RETRY_DELAY
}

fn schedule_spawn_retry() {
    *SPAWN_RETRY_AT.lock() = Some(spawn_retry_deadline(Instant::now()));
}

/// Pure core of [`take_spawn_retry_due`] over an explicit slot/clock.
fn take_spawn_retry_due_from(slot: &mut Option<Instant>, now: Instant) -> bool {
    if slot.is_some_and(|at| at <= now) {
        *slot = None;
        true
    } else {
        false
    }
}

/// Seq-gated clear: only the demand claim that is still the latest (and
/// still wanted) may clear the retry. An unconditional clear from a
/// superseded starter wiped a *newer* claim's scheduled retry (scheduled
/// after this starter captured its seq but before it cleared), stranding
/// that demand workerless until the next host change.
/// Pure core of [`clear_spawn_retry_if_current`] over an explicit
/// slot/demand snapshot.
fn clear_spawn_retry_if_current_from(slot: &mut Option<Instant>, demand: &DemandState, seq: u64) {
    if demand.seq == seq && demand.wanted {
        *slot = None;
    }
}

fn clear_spawn_retry_if_current(seq: u64) {
    let mut retry = SPAWN_RETRY_AT.lock();
    let demand = DEMAND.lock();
    clear_spawn_retry_if_current_from(&mut retry, &demand, seq);
}

/// Clears the spawn retry only if it is still the timestamp the caller
/// captured: a withdrawal (`set_demand(None)`) must not wipe a *newer*
/// claim's retry that a concurrent failed spawn scheduled after the
/// withdrawal captured its timestamp (that demand would then never retry).
/// Pure core of [`clear_spawn_retry_if`] over an explicit slot.
fn clear_spawn_retry_if_from(slot: &mut Option<Instant>, captured: Option<Instant>) {
    if *slot == captured {
        *slot = None;
    }
}

fn clear_spawn_retry_if(captured: Option<Instant>) {
    let mut retry = SPAWN_RETRY_AT.lock();
    clear_spawn_retry_if_from(&mut retry, captured);
}

/// `true` once when a scheduled spawn retry has come due (consuming it).
fn take_spawn_retry_due() -> bool {
    let mut retry = SPAWN_RETRY_AT.lock();
    take_spawn_retry_due_from(&mut retry, Instant::now())
}

/// Latest demand claim: sequence plus whether any demand is wanted at all. Bumped on every
/// [`set_demand`] call under this mutex, so the publish/removal checks (taken under
/// `BRIDGE`, then this lock) read the sequence and the wanted flag atomically together:
/// a `Some` caller that started its worker outside the lock only publishes as the winner
/// while its sequence is still the latest; if a *newer `Some`* superseded it, it may still
/// publish as a fallback (the newest starter might fail to spawn — see [`set_demand`]),
/// but once demand was withdrawn (`wanted == false`) a stale bridge must never resurrect.
#[derive(Clone, Copy)]
struct DemandState {
    seq: u64,
    wanted: bool,
    /// Latest requested sensitivity gain (`f32::to_bits`): the pending gain a fallback
    /// publisher applies when the newest starter failed to spawn before publishing, so
    /// the newest demand's gain is never lost to an older fallback bridge.
    gain: u32,
}

static DEMAND: Mutex<DemandState> = parking_lot::const_mutex(DemandState {
    seq: 0,
    wanted: false,
    gain: 0x3f80_0000, // 1.0
});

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

/// Drops a superseded duplicate bridge off the caller's thread: its
/// worker handle stops and *joins* the capture thread on drop, and
/// the demand-path retry in [`latest_frame`] runs inside the render
/// frame — joining there stalls the frame on a slow device teardown.
/// A detached thread performs the join instead (never awaited here).
/// If spawning it fails (resource exhaustion), the duplicate —
/// held in a shared slot the failed closure's drop cannot reach —
/// is leaked without a join rather than blocking the caller: a
/// leaked duplicate worker is recoverable, a wedged frame loop is
/// not. The leaked worker is still stopped first (below): forgetting
/// it running would hold the capture device forever with no handle
/// left to stop it, while a stopped worker exits on its own (the
/// forgotten handle is then unreachable but harmless).
fn drop_loser_offloaded(loser: Option<AudioBridge>) {
    let Some(loser) = loser else {
        return;
    };
    let shared = Arc::new(Mutex::new(Some(loser)));
    let thread_shared = Arc::clone(&shared);
    let spawned = std::thread::Builder::new()
        .name("truongpaper-audio-loser".into())
        .spawn(move || {
            let bridge = { thread_shared.lock().take() };
            drop(bridge);
        });
    if let Err(err) = spawned {
        tracing::warn!(
            "audio bridge loser drop thread spawn failed ({err}); leaking the duplicate worker"
        );
        // Set the worker's stop flag (and unpark it) before forgetting
        // the handle, so the unreachable worker exits and releases
        // its capture device instead of running leaked forever.
        if let Some(loser) = shared.lock().as_ref() {
            loser._worker.stop();
        }
        std::mem::forget(shared);
    }
}

/// `Some(sensitivity)` = an audio-reactive wallpaper is playing (starts / resumes the worker);
/// `None` suspends it: the worker stops, joins and releases the capture device.
///
/// The capture device is started and stopped outside the `BRIDGE` mutex, so
/// [`latest_frame`] never waits on a slow device open or on a worker join.
pub fn set_demand(demand: Option<f32>) {
    set_demand_gated(demand, None);
}

/// [`set_demand`] with an expected demand sequence: when `expected_seq` is
/// `Some`, the claim is published only if the demand sequence is still
/// exactly that (checked atomically under the `DEMAND` lock at claim time).
/// The demand-path retry in [`latest_frame`] passes the sequence it captured
/// so a withdrawal (or a newer claim) landing between its check and this
/// call cannot be resurrected by the retry.
fn set_demand_gated(demand: Option<f32>, expected_seq: Option<u64>) {
    match demand {
        Some(sensitivity) => {
            let gain = sensitivity_gain(sensitivity).to_bits();
            let seq = {
                let mut demand = DEMAND.lock();
                if let Some(expected) = expected_seq {
                    if demand.seq != expected || !demand.wanted {
                        return;
                    }
                }
                demand.seq += 1;
                demand.wanted = true;
                demand.gain = gain;
                demand.seq
            };
            let running = {
                let current = BRIDGE.lock();
                current.as_ref().map(|bridge| {
                    // Only the newest claim stores its gain (checked under the lock at
                    // store time): a superseded starter must not overwrite the gain a
                    // newer claim already applied to the running bridge.
                    let demand = *DEMAND.lock();
                    if demand.seq == seq && demand.wanted {
                        bridge.gain.store(gain, Ordering::Relaxed);
                        // Wake the worker only on an actual
                        // pause->live transition: `resume()` unparks
                        // the analyzer thread, and the fast path runs
                        // on every demand claim — unparking an already
                        // live worker is a spurious wakeup per claim.
                        let was_paused = bridge.all_paused.swap(false, Ordering::Relaxed);
                        if was_paused {
                            bridge._worker.resume();
                        }
                    }
                })
            };
            if running.is_some() {
                clear_spawn_retry_if_current(seq);
                return;
            }
            let Some(bridge) = start() else {
                // Our spawn failed. An older concurrent starter may have published its
                // bridge as a fallback while we were starting (see below): adopt it —
                // re-apply this call's gain and resume — instead of leaving demand with
                // no worker at all.
                let mut adopted = false;
                {
                    let current = BRIDGE.lock();
                    if let Some(winner) = current.as_ref() {
                        let demand = *DEMAND.lock();
                        if demand.wanted {
                            adopted = true;
                            // Resume only on a pause->live transition
                            // (see the fast path above).
                            if winner.all_paused.swap(false, Ordering::Relaxed) {
                                winner._worker.resume();
                            }
                            // Newest claim only: a superseded adoption must not clobber the
                            // gain the newest claim applied (or will apply at publish).
                            if demand.seq == seq {
                                winner.gain.store(gain, Ordering::Relaxed);
                            }
                        }
                    }
                }
                if adopted {
                    clear_spawn_retry_if_current(seq);
                } else {
                    // Nobody is running: schedule a paced retry on the demand
                    // path (`latest_frame`) so a transient spawn failure does
                    // not strand wanted demand until the next host change.
                    schedule_spawn_retry();
                }
                return;
            };
            // Publish decision, taken under `BRIDGE` with the demand state read in the
            // same section: while `start` ran outside the lock a concurrent `None`
            // (withdrawn) or newer `Some` may have superseded this call. Withdrawn demand
            // never publishes (no resurrecting an unwanted worker). A superseded `Some`
            // with the slot still empty publishes as a *fallback*: the newer starter may
            // fail to spawn, and a working bridge beats none — if the newer starter does
            // succeed it finds this winner, applies its gain and drops its duplicate.
            // When a winner already holds the slot, re-apply this call's gain (and the
            // resume) to it before dropping our duplicate.
            let loser = {
                let mut current = BRIDGE.lock();
                let demand = *DEMAND.lock();
                let publish_fallback = demand.wanted && current.is_none() && demand.seq != seq;
                if !demand.wanted && demand.seq != seq {
                    Some(bridge)
                } else if let Some(winner) = current.as_ref() {
                    if demand.wanted {
                        // Resume only on a pause->live transition
                        // (see the fast path above).
                        if winner.all_paused.swap(false, Ordering::Relaxed) {
                            winner._worker.resume();
                        }
                        // Only the newest claim stores its gain (see the fast path).
                        if demand.seq == seq {
                            winner.gain.store(gain, Ordering::Relaxed);
                        }
                    }
                    Some(bridge)
                } else if demand.seq == seq || publish_fallback {
                    // Re-apply the requested tick under the lock: `start` read it before this
                    // point, and `set_tick_hz` only swaps it while holding `BRIDGE`, so this
                    // read is the latest one (no lost tick update).
                    bridge
                        ._worker
                        .set_tick_hz(f32::from_bits(TICK_HZ.load(Ordering::Relaxed)));
                    // A fallback publisher (superseded starter, slot still empty) carries
                    // the *latest pending* gain, not its own older one: the newest
                    // starter may have failed to spawn and had no bridge to adopt into.
                    bridge.gain.store(demand.gain, Ordering::Relaxed);
                    *current = Some(bridge);
                    None
                } else {
                    Some(bridge)
                }
            };
            // A concurrent caller won the race (or demand moved on): stop our duplicate
            // outside the lock — offloaded, because the drop joins the
            // duplicate worker thread and this call may be the
            // `latest_frame` demand-path retry on the render thread.
            drop_loser_offloaded(loser);
            if BRIDGE.lock().is_some() {
                clear_spawn_retry_if_current(seq);
            }
        }
        None => {
            // Capture the pending retry timestamp before claiming: only that
            // exact retry is cleared below (see `clear_spawn_retry_if`).
            let retry_at = *SPAWN_RETRY_AT.lock();
            // Claim withdrawal first, so a worker start already in flight fails its
            // publish check. Removal is sequence-checked under the same lock publishes
            // take: a delayed `None` must not remove a bridge a newer `Some` has since
            // published (its demand is live; nobody would restart the worker).
            let seq = {
                let mut demand = DEMAND.lock();
                demand.seq += 1;
                demand.wanted = false;
                demand.seq
            };
            clear_spawn_retry_if(retry_at);
            let old = {
                let mut current = BRIDGE.lock();
                if DEMAND.lock().seq == seq {
                    current.take()
                } else {
                    None
                }
            };
            drop(old);
        }
    }
}

/// Newest spectrum frame, or `None` while the worker is not running / suspended.
pub fn latest_frame() -> Option<Arc<AudioSpectrumFrame>> {
    // Demand-path spawn retry: a previously failed `start` scheduled a retry
    // timestamp; when it comes due and demand is still wanted, retry the
    // spawn now (paced, and `start` only spawns the worker thread — the
    // capture device opens inside it) instead of waiting for a host change
    // to re-run `set_demand`. No locks are held across the retry call.
    if take_spawn_retry_due() {
        let demand = *DEMAND.lock();
        if demand.wanted {
            // Seq-revalidate at the claim (`set_demand_gated`): a withdrawal
            // or newer claim landing between this read and the retry's claim
            // must not be resurrected/overwritten by the stale retry.
            set_demand_gated(Some(f32::from_bits(demand.gain)), Some(demand.seq));
        }
    }
    let current = BRIDGE.lock();
    let bridge = current.as_ref()?;
    // Seq-gated demand: demand is read under the BRIDGE lock (the publish
    // section's lock order), so a withdrawal that bumped the sequence and
    // cleared `wanted` — but has not taken the bridge yet — is observed
    // here and no frame is served for withdrawn demand.
    {
        let demand = DEMAND.lock();
        if !demand.wanted {
            return None;
        }
    }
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
    fn spawn_retry_helpers_respect_deadline_and_seq_gates() {
        // Deadline is paced by SPAWN_RETRY_DELAY from `now`.
        let now = Instant::now();
        assert_eq!(spawn_retry_deadline(now), now + SPAWN_RETRY_DELAY);
        assert_eq!(SPAWN_RETRY_DELAY, Duration::from_secs(1));

        // Due only at/after the deadline, and consuming: a second take
        // at the same instant is not due again.
        let mut slot = Some(now + Duration::from_millis(50));
        assert!(!take_spawn_retry_due_from(&mut slot, now));
        assert!(slot.is_some(), "not-yet-due retry stays scheduled");
        assert!(!take_spawn_retry_due_from(
            &mut slot,
            now + Duration::from_millis(49)
        ));
        assert!(take_spawn_retry_due_from(
            &mut slot,
            now + Duration::from_millis(50)
        ));
        assert!(slot.is_none(), "due take consumes the retry");
        assert!(!take_spawn_retry_due_from(
            &mut slot,
            now + Duration::from_secs(60)
        ));
        // An empty slot is never due.
        assert!(!take_spawn_retry_due_from(&mut None, now));

        // `clear_if`: only the exact captured timestamp clears — a
        // newer claim's retry scheduled after the capture survives.
        let captured = Some(now);
        let newer = Some(now + Duration::from_secs(5));
        let mut slot = newer;
        clear_spawn_retry_if_from(&mut slot, captured);
        assert_eq!(slot, newer);
        clear_spawn_retry_if_from(&mut slot, newer);
        assert_eq!(slot, None);
        // Capturing an empty slot clears an empty slot (no-op) and
        // never a scheduled one.
        let mut slot = newer;
        clear_spawn_retry_if_from(&mut slot, None);
        assert_eq!(slot, newer);

        // `clear_if_current`: only the latest, still-wanted claim
        // clears; a superseded seq or withdrawn demand preserves the
        // retry its successor scheduled.
        let demand = DemandState {
            seq: 7,
            wanted: true,
            gain: 0,
        };
        let mut slot = newer;
        clear_spawn_retry_if_current_from(&mut slot, &demand, 6);
        assert_eq!(slot, newer, "superseded starter must not clear");
        clear_spawn_retry_if_current_from(&mut slot, &demand, 7);
        assert_eq!(slot, None);
        let withdrawn = DemandState {
            seq: 8,
            wanted: false,
            gain: 0,
        };
        let mut slot = newer;
        clear_spawn_retry_if_current_from(&mut slot, &withdrawn, 8);
        assert_eq!(slot, newer, "withdrawn demand must not clear");
    }

    #[test]
    fn no_frames_before_the_worker_starts() {
        // Only the `None` path runs here: starting the worker would open an audio device.
        set_demand(None);
        assert!(BRIDGE.lock().is_none());
        assert!(latest_frame().is_none());
    }
}
