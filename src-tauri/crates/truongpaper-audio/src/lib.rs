//! `truongpaper-audio`: System audio loopback capture (Windows WASAPI Loopback + macOS CoreAudio Tap),
//! 2048-point Hann-windowed `rustfft` analyzer (16/32/64 stereo bands at 60 Hz), and `kira` sound layer player.
//!
//! Architecture:
//! - A [`LoopbackBackend`] (OS capture, `cpal` on Windows/macOS) pushes PCM into a shared
//!   [`StereoRingBuffer`] which records `last_write`.
//! - A dedicated 60 Hz ticker thread drives [`AudioTicker::tick`], which snapshots the ring (or
//!   feeds `[0.0; 2048]` once `last_write` is older than 35 ms, Pitfall #11) and runs the
//!   [`SpectrumAnalyzer`]. WASAPI stops invoking its callback during silence, so the analyzer
//!   must never be stepped from the capture callback.
//! - The finished [`AudioSpectrumFrame`] is published through an [`ArcSwap`].

use arc_swap::ArcSwap;
use parking_lot::Mutex;
use rustfft::{num_complex::Complex, FftPlanner};
use std::collections::VecDeque;
use std::f32::consts::PI;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

pub mod sound_layer;
pub use sound_layer::{
    effective_volume, plan_scene_sounds, select_sound_path, SceneSoundPlayer, SoundLayerPlan,
    SoundPlaybackMode, MAX_DECODED_SOUND_BYTES, MAX_SOUND_CANDIDATES_PER_LAYER,
    MAX_SOUND_FILE_BYTES, MAX_SOUND_LAYER_BYTES, MAX_SOUND_PLAN_BYTES,
};

/// FFT window length in samples.
pub const FFT_SIZE: usize = 2048;
/// Silence watchdog threshold: no PCM written for longer than this means "silence".
pub const SILENCE_TIMEOUT: Duration = Duration::from_millis(35);
/// Analyzer tick period (60 Hz).
pub const TICK_PERIOD: Duration = Duration::from_nanos(16_666_667);
/// Smoothed band values below this are snapped to exactly `0.0` so silence converges to zeros.
const DENORMAL_FLOOR: f32 = 1.0e-4;

/// One published spectrum frame (smoothed, normalized to `[0, 1]`).
#[derive(Clone, Debug)]
pub struct AudioSpectrumFrame {
    pub left_16: [f32; 16],
    pub right_16: [f32; 16],
    pub left_32: [f32; 32],
    pub right_32: [f32; 32],
    pub left_64: [f32; 64],
    pub right_64: [f32; 64],
    /// Concatenated `[left_64[0..64], right_64[0..64]]` for Web `wallpaperRegisterAudioListener`.
    pub web_stereo_128: [f32; 128],
}

impl Default for AudioSpectrumFrame {
    fn default() -> Self {
        Self {
            left_16: [0.0; 16],
            right_16: [0.0; 16],
            left_32: [0.0; 32],
            right_32: [0.0; 32],
            left_64: [0.0; 64],
            right_64: [0.0; 64],
            web_stereo_128: [0.0; 128],
        }
    }
}

impl AudioSpectrumFrame {
    /// `true` when every band of every resolution is exactly `0.0`.
    pub fn is_silent(&self) -> bool {
        self.web_stereo_128.iter().all(|&v| v == 0.0)
            && self.left_16.iter().all(|&v| v == 0.0)
            && self.right_16.iter().all(|&v| v == 0.0)
            && self.left_32.iter().all(|&v| v == 0.0)
            && self.right_32.iter().all(|&v| v == 0.0)
            && self.left_64.iter().all(|&v| v == 0.0)
            && self.right_64.iter().all(|&v| v == 0.0)
    }
}

/// Last-`FFT_SIZE`-samples stereo ring buffer shared between the capture callback and the ticker.
pub struct StereoRingBuffer {
    pub left: VecDeque<f32>,
    pub right: VecDeque<f32>,
    pub last_write: Instant,
}

impl Default for StereoRingBuffer {
    fn default() -> Self {
        Self::new()
    }
}

impl StereoRingBuffer {
    pub fn new() -> Self {
        let now = Instant::now();
        Self {
            left: VecDeque::from(vec![0.0; FFT_SIZE]),
            right: VecDeque::from(vec![0.0; FFT_SIZE]),
            // Start "long ago" so the watchdog reports silence until real PCM arrives.
            last_write: now.checked_sub(Duration::from_secs(10)).unwrap_or(now),
        }
    }

    /// Clears all buffered PCM back to the freshly-constructed silence state
    /// (zero-filled deques, `last_write` long ago so snapshots read as silence).
    /// Used when the worker pauses: resetting only the analyzer would let the
    /// pre-pause PCM ghost back on the first post-resume tick from the ring.
    pub fn reset(&mut self) {
        *self = Self::new();
    }

    /// Pushes interleaved PCM (`channels` samples per frame). Mono is duplicated to both sides.
    pub fn push_interleaved(&mut self, data: &[f32], channels: usize) {
        if channels == 0 {
            return;
        }
        // Only the newest `FFT_SIZE` frames can survive, so skip the older ones outright.
        let frames = data.len() / channels;
        if frames == 0 {
            // An empty push carries no samples: it must not refresh the silence watchdog.
            return;
        }
        let keep = frames.min(FFT_SIZE);
        let data = &data[(frames - keep) * channels..frames * channels];
        let overflow = (self.left.len() + keep).saturating_sub(FFT_SIZE);
        self.left.drain(..overflow);
        self.right.drain(..overflow);
        self.left.extend(data.chunks_exact(channels).map(|f| f[0]));
        let right_channel = usize::from(channels >= 2);
        self.right
            .extend(data.chunks_exact(channels).map(|f| f[right_channel]));
        self.last_write = Instant::now();
    }

    /// Snapshots 2048 stereo samples, or returns silence if the OS stopped sending packets
    /// more than 35 ms ago.
    pub fn snapshot_or_silence(&self) -> ([f32; FFT_SIZE], [f32; FFT_SIZE]) {
        self.snapshot_or_silence_at(Instant::now())
    }

    /// Same as [`Self::snapshot_or_silence`] with an explicit clock (deterministic in tests).
    pub fn snapshot_or_silence_at(&self, now: Instant) -> ([f32; FFT_SIZE], [f32; FFT_SIZE]) {
        let mut l = [0.0_f32; FFT_SIZE];
        let mut r = [0.0_f32; FFT_SIZE];
        self.snapshot_into(now, &mut l, &mut r);
        (l, r)
    }

    /// Copies the newest samples into the caller's buffers. Returns `false` (buffers untouched)
    /// when the OS stopped sending packets more than 35 ms ago, i.e. the input is silent.
    pub fn snapshot_into(
        &self,
        now: Instant,
        left: &mut [f32; FFT_SIZE],
        right: &mut [f32; FFT_SIZE],
    ) -> bool {
        if now.saturating_duration_since(self.last_write) > SILENCE_TIMEOUT {
            return false;
        }
        copy_deque(&self.left, left);
        copy_deque(&self.right, right);
        true
    }
}

/// Copies `src` into the front of `dst` (the rest of `dst` is zeroed) without per-item iteration.
fn copy_deque(src: &VecDeque<f32>, dst: &mut [f32; FFT_SIZE]) {
    let (a, b) = src.as_slices();
    let a = &a[..a.len().min(FFT_SIZE)];
    let b = &b[..b.len().min(FFT_SIZE - a.len())];
    dst[..a.len()].copy_from_slice(a);
    dst[a.len()..a.len() + b.len()].copy_from_slice(b);
    dst[a.len() + b.len()..].fill(0.0);
}

/// Inclusive-exclusive FFT bin range `[start, end)` of each of `N` log-spaced bands over
/// 20 Hz..16 kHz (clamped to Nyquist). Computed once per sample rate.
fn band_edges(n: usize, sample_rate: f32) -> Vec<(usize, usize)> {
    let bins = FFT_SIZE / 2;
    let min_freq = 20.0_f32;
    let max_freq = (sample_rate * 0.5).min(16000.0);
    let bin_hz = sample_rate / FFT_SIZE as f32;
    (0..n)
        .map(|i| {
            let t0 = i as f32 / n as f32;
            let t1 = (i + 1) as f32 / n as f32;
            let f0 = min_freq * (max_freq / min_freq).powf(t0);
            let f1 = min_freq * (max_freq / min_freq).powf(t1);
            let idx0 = ((f0 / bin_hz).floor() as usize).clamp(1, bins - 1);
            let idx1 = ((f1 / bin_hz).ceil() as usize).clamp(idx0 + 1, bins);
            (idx0, idx1)
        })
        .collect()
}

/// 2048-point Hann-windowed stereo FFT with log-spaced 16/32/64 band reduction and smoothing.
pub struct SpectrumAnalyzer {
    fft: Arc<dyn rustfft::Fft<f32>>,
    hann_window: Vec<f32>,
    scratch_left: Vec<Complex<f32>>,
    scratch_right: Vec<Complex<f32>>,
    mag_left: Vec<f32>,
    mag_right: Vec<f32>,
    edges_16: Vec<(usize, usize)>,
    edges_32: Vec<(usize, usize)>,
    edges_64: Vec<(usize, usize)>,
    prev_frame: AudioSpectrumFrame,
    sample_rate: f32,
}

impl SpectrumAnalyzer {
    pub fn new(sample_rate: f32) -> Self {
        // Non-finite/non-positive rates would collapse every band edge: fall back to 48 kHz.
        let sample_rate = if sample_rate.is_finite() && sample_rate > 0.0 {
            sample_rate
        } else {
            48_000.0
        };
        let mut planner = FftPlanner::<f32>::new();
        let fft = planner.plan_fft_forward(FFT_SIZE);
        let hann_window = (0..FFT_SIZE)
            .map(|n| 0.5 * (1.0 - (2.0 * PI * n as f32 / (FFT_SIZE as f32 - 1.0)).cos()))
            .collect();

        Self {
            fft,
            hann_window,
            scratch_left: vec![Complex::new(0.0, 0.0); FFT_SIZE],
            scratch_right: vec![Complex::new(0.0, 0.0); FFT_SIZE],
            mag_left: vec![0.0; FFT_SIZE / 2],
            mag_right: vec![0.0; FFT_SIZE / 2],
            edges_16: band_edges(16, sample_rate),
            edges_32: band_edges(32, sample_rate),
            edges_64: band_edges(64, sample_rate),
            prev_frame: AudioSpectrumFrame::default(),
            sample_rate,
        }
    }

    pub fn sample_rate(&self) -> f32 {
        self.sample_rate
    }

    /// Clears all analyzer state (smoothed bands and magnitude history) back to
    /// silence. Used when the worker pauses: without it, the first post-resume
    /// tick decays a stale pre-pause `prev_frame` and ghosts the old spectrum
    /// back onto the screen.
    pub fn reset(&mut self) {
        self.prev_frame = AudioSpectrumFrame::default();
        self.mag_left.fill(0.0);
        self.mag_right.fill(0.0);
    }

    pub fn process_stereo_pcm(
        &mut self,
        left_pcm: &[f32; FFT_SIZE],
        right_pcm: &[f32; FFT_SIZE],
        sensitivity_gain: f32,
    ) -> &AudioSpectrumFrame {
        if left_pcm.iter().chain(right_pcm.iter()).all(|&v| v == 0.0) {
            return self.process_silence();
        }
        for i in 0..FFT_SIZE {
            self.scratch_left[i] = Complex::new(left_pcm[i] * self.hann_window[i], 0.0);
            self.scratch_right[i] = Complex::new(right_pcm[i] * self.hann_window[i], 0.0);
        }

        self.fft.process(&mut self.scratch_left);
        self.fft.process(&mut self.scratch_right);

        let nyquist_bins = FFT_SIZE / 2;
        let norm = 2.0 / (FFT_SIZE as f32).sqrt();
        for (dst, c) in self
            .mag_left
            .iter_mut()
            .zip(&self.scratch_left[..nyquist_bins])
        {
            *dst = (c.norm() * norm * sensitivity_gain).clamp(0.0, 1.0);
        }
        for (dst, c) in self
            .mag_right
            .iter_mut()
            .zip(&self.scratch_right[..nyquist_bins])
        {
            *dst = (c.norm() * norm * sensitivity_gain).clamp(0.0, 1.0);
        }

        smooth_bands(&self.mag_left, &self.edges_16, &mut self.prev_frame.left_16);
        smooth_bands(
            &self.mag_right,
            &self.edges_16,
            &mut self.prev_frame.right_16,
        );
        smooth_bands(&self.mag_left, &self.edges_32, &mut self.prev_frame.left_32);
        smooth_bands(
            &self.mag_right,
            &self.edges_32,
            &mut self.prev_frame.right_32,
        );
        smooth_bands(&self.mag_left, &self.edges_64, &mut self.prev_frame.left_64);
        smooth_bands(
            &self.mag_right,
            &self.edges_64,
            &mut self.prev_frame.right_64,
        );

        self.prev_frame.web_stereo_128[..64].copy_from_slice(&self.prev_frame.left_64);
        self.prev_frame.web_stereo_128[64..].copy_from_slice(&self.prev_frame.right_64);

        &self.prev_frame
    }

    /// One step with all-zero input, without running the FFTs: the bands only decay. Gives the
    /// same result as `process_stereo_pcm` on zeros, and nothing at all once they reached `0.0`.
    pub fn process_silence(&mut self) -> &AudioSpectrumFrame {
        if self.prev_frame.is_silent() {
            return &self.prev_frame;
        }
        let zeros = [0.0_f32; FFT_SIZE / 2];
        let f = &mut self.prev_frame;
        smooth_bands(&zeros, &self.edges_16, &mut f.left_16);
        smooth_bands(&zeros, &self.edges_16, &mut f.right_16);
        smooth_bands(&zeros, &self.edges_32, &mut f.left_32);
        smooth_bands(&zeros, &self.edges_32, &mut f.right_32);
        smooth_bands(&zeros, &self.edges_64, &mut f.left_64);
        smooth_bands(&zeros, &self.edges_64, &mut f.right_64);
        f.web_stereo_128[..64].copy_from_slice(&f.left_64);
        f.web_stereo_128[64..].copy_from_slice(&f.right_64);
        &self.prev_frame
    }
}

/// Reduces FFT magnitudes to the band peaks given by precomputed `edges`, then applies the fast
/// attack (0.65) / smooth decay (0.22) smoothing into `out_smoothed`.
fn smooth_bands<const N: usize>(
    magnitudes: &[f32],
    edges: &[(usize, usize)],
    out_smoothed: &mut [f32; N],
) {
    for (slot, &(idx0, idx1)) in out_smoothed.iter_mut().zip(edges) {
        let peak = magnitudes[idx0..idx1]
            .iter()
            .copied()
            .fold(0.0_f32, f32::max);
        let prev = *slot;
        let alpha = if peak > prev { 0.65 } else { 0.22 };
        let next = (prev + alpha * (peak - prev)).clamp(0.0, 1.0);
        *slot = if next < DENORMAL_FLOOR { 0.0 } else { next };
    }
}

/// Drives one analyzer step per call from the shared ring (the body of the 60 Hz ticker thread).
pub struct AudioTicker {
    ring: Arc<Mutex<StereoRingBuffer>>,
    analyzer: SpectrumAnalyzer,
    left: Box<[f32; FFT_SIZE]>,
    right: Box<[f32; FFT_SIZE]>,
}

impl AudioTicker {
    pub fn new(ring: Arc<Mutex<StereoRingBuffer>>, sample_rate: f32) -> Self {
        Self {
            ring,
            analyzer: SpectrumAnalyzer::new(sample_rate),
            left: Box::new([0.0; FFT_SIZE]),
            right: Box::new([0.0; FFT_SIZE]),
        }
    }

    /// Drops all analyzer state (see [`SpectrumAnalyzer::reset`]).
    pub fn reset(&mut self) {
        self.analyzer.reset();
    }

    /// One tick using the real clock. Feeds silence when the ring is stale (watchdog).
    pub fn tick(&mut self, sensitivity_gain: f32) -> AudioSpectrumFrame {
        self.tick_at(Instant::now(), sensitivity_gain)
    }

    /// One tick with an explicit clock.
    pub fn tick_at(&mut self, now: Instant, sensitivity_gain: f32) -> AudioSpectrumFrame {
        let live = self
            .ring
            .lock()
            .snapshot_into(now, &mut self.left, &mut self.right);
        if live {
            self.analyzer
                .process_stereo_pcm(&self.left, &self.right, sensitivity_gain)
                .clone()
        } else {
            self.analyzer.process_silence().clone()
        }
    }
}

/// OS loopback capture abstraction. Implementations push PCM into the ring from their own
/// callback/thread. Constructed *inside* the worker thread (cpal streams are not `Send`),
/// so the backend itself needs no `Send` bound.
pub trait LoopbackBackend {
    /// Starts capture and returns the capture sample rate in Hz.
    fn start(&mut self, ring: Arc<Mutex<StereoRingBuffer>>) -> anyhow::Result<f32>;

    /// Stops capture and releases the device. Called when every monitor is paused, before a
    /// restart and when the worker exits. Must be safe to call when not started.
    fn stop(&mut self) {}

    /// `true` when the running capture is no longer healthy (stream error, default output
    /// device changed) and must be stopped and started again. Polled about every
    /// [`HEALTH_CHECK_PERIOD`].
    fn needs_restart(&mut self) -> bool {
        false
    }
}

/// How often a running backend is asked [`LoopbackBackend::needs_restart`].
pub const HEALTH_CHECK_PERIOD: Duration = Duration::from_secs(2);
/// Minimum spacing of capture start attempts after a failure (device missing / busy).
pub const RESTART_BACKOFF: Duration = Duration::from_secs(2);
/// Poll period of a paused worker (also woken immediately by resume / stop).
const PAUSED_POLL: Duration = Duration::from_millis(250);

struct WorkerShared {
    /// Analyzer tick rate in Hz (`f32::to_bits`); see [`tick_period_for_hz`].
    tick_hz: Arc<AtomicU32>,
    stop: Arc<AtomicBool>,
    thread: Mutex<Option<std::thread::JoinHandle<()>>>,
    waker: std::thread::Thread,
}

impl Drop for WorkerShared {
    /// The last handle stops the analyzer thread, releases the capture device and waits for it.
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        self.waker.unpark();
        if let Some(thread) = self.thread.lock().take() {
            if thread.thread().id() != std::thread::current().id() {
                let _ = thread.join();
            }
        }
    }
}

/// Handle to the running 60 Hz analyzer thread. Clones share the worker; dropping the last
/// clone stops it and joins the thread (the capture backend is stopped with it).
#[derive(Clone)]
pub struct AudioWorkerHandle {
    /// Ring shared with the capture backend. External PCM injectors (e.g. macOS ScreenCaptureKit
    /// `SCStreamOutputTypeAudio`) can call `push_interleaved` on it.
    pub ring: Arc<Mutex<StereoRingBuffer>>,
    shared: Arc<WorkerShared>,
}

/// Analyzer tick period for a requested rate: clamped to 5..=60 Hz (non-finite = 60 Hz).
pub fn tick_period_for_hz(hz: f32) -> Duration {
    let hz = if hz.is_finite() {
        hz.clamp(5.0, 60.0)
    } else {
        60.0
    };
    Duration::from_secs_f64(1.0 / f64::from(hz))
}

impl AudioWorkerHandle {
    /// Sets the analyzer tick rate (use `min(60, render fps cap)`; the spectrum is only
    /// consumed once per rendered frame).
    pub fn set_tick_hz(&self, hz: f32) {
        self.shared.tick_hz.store(hz.to_bits(), Ordering::Relaxed);
    }

    /// Wakes a paused worker immediately (clears the 250 ms poll delay on resume).
    pub fn resume(&self) {
        self.shared.waker.unpark();
    }

    /// Asks the ticker thread to exit (the capture backend is stopped with it).
    pub fn stop(&self) {
        self.shared.stop.store(true, Ordering::Relaxed);
        self.shared.waker.unpark();
    }
}

/// Spawns the capture backend plus the 60 Hz analyzer thread.
///
/// `make_backend` runs on the worker thread; returning `None` or a failing `start` leaves the
/// ring empty, so the watchdog keeps the spectrum at silence (external injectors still work).
/// While `all_monitors_paused` is set the capture device is released; it is opened again on
/// resume. A running capture that reports [`LoopbackBackend::needs_restart`] (stream error,
/// default device change) is restarted, and a failed start is retried every
/// [`RESTART_BACKOFF`].
pub fn spawn_audio_worker<F>(
    make_backend: F,
    latest_frame: Arc<ArcSwap<AudioSpectrumFrame>>,
    sensitivity_gain: Arc<AtomicU32>, // f32::to_bits
    all_monitors_paused: Arc<AtomicBool>,
) -> std::io::Result<AudioWorkerHandle>
where
    F: FnOnce() -> Option<Box<dyn LoopbackBackend>> + Send + 'static,
{
    let ring = Arc::new(Mutex::new(StereoRingBuffer::new()));
    let stop = Arc::new(AtomicBool::new(false));
    let ring_for_thread = Arc::clone(&ring);
    let stop_for_thread = Arc::clone(&stop);
    let tick_hz = Arc::new(AtomicU32::new(60.0f32.to_bits()));
    let tick_for_thread = Arc::clone(&tick_hz);

    let thread = std::thread::Builder::new()
        .name("truongpaper-audio".into())
        .spawn(move || {
            let mut backend = make_backend();
            let mut sample_rate = 48_000.0_f32;
            let mut ticker = AudioTicker::new(Arc::clone(&ring_for_thread), sample_rate);
            let mut running = false;
            let mut warned = false;
            let mut retry_at = Instant::now();
            let mut health_at = Instant::now() + HEALTH_CHECK_PERIOD;
            let mut next_deadline = Instant::now();
            let mut published_silence = false;
            // Ring/analyzer reset done for the current pause: tracked separately from
            // `published_silence`, which is already `true` when the last pre-pause tick
            // happened to be silent — that must not skip the ring reset (PCM pushed
            // since that tick, e.g. by an external injector, would otherwise ghost
            // back on resume).
            let mut pause_reset_done = false;
            while !stop_for_thread.load(Ordering::Relaxed) {
                if all_monitors_paused.load(Ordering::Relaxed) {
                    if running {
                        if let Some(b) = backend.as_mut() {
                            b.stop();
                        }
                        running = false;
                    }
                    // Publish silence while paused (once per pause): otherwise readers
                    // keep the last pre-pause spectrum frozen on screen indefinitely.
                    // Reset the analyzer AND the ring buffer too, so neither the stale
                    // pre-pause frame nor the pre-pause PCM can ghost back (decaying)
                    // on the first tick after resume.
                    if !pause_reset_done {
                        ticker.reset();
                        ring_for_thread.lock().reset();
                        pause_reset_done = true;
                        if !published_silence {
                            latest_frame.store(Arc::new(AudioSpectrumFrame::default()));
                            published_silence = true;
                        }
                    }
                    std::thread::park_timeout(PAUSED_POLL);
                    next_deadline = Instant::now();
                    retry_at = next_deadline;
                    continue;
                }
                if pause_reset_done {
                    // PCM pushed after the pause-entry reset (in-flight callback or
                    // external injector during pause) must not ghost into the first
                    // post-resume tick: reset ring + analyzer again on resume.
                    ticker.reset();
                    ring_for_thread.lock().reset();
                }
                pause_reset_done = false;
                let now = Instant::now();
                if let Some(b) = backend.as_mut() {
                    if running && now >= health_at {
                        health_at = now + HEALTH_CHECK_PERIOD;
                        if b.needs_restart() {
                            tracing::info!("Audio loopback restarting (device or stream changed)");
                            b.stop();
                            running = false;
                            retry_at = now;
                        }
                    }
                    if !running && now >= retry_at {
                        match b.start(Arc::clone(&ring_for_thread)) {
                            Ok(sr) => {
                                running = true;
                                warned = false;
                                health_at = now + HEALTH_CHECK_PERIOD;
                                if sr.is_finite() && sr > 0.0 {
                                    if (sr - sample_rate).abs() > f32::EPSILON {
                                        sample_rate = sr;
                                        ticker = AudioTicker::new(
                                            Arc::clone(&ring_for_thread),
                                            sample_rate,
                                        );
                                    }
                                } else {
                                    tracing::warn!("Audio loopback reported invalid sample rate");
                                }
                            }
                            Err(e) => {
                                if !warned {
                                    tracing::warn!("Audio loopback start failed: {e}");
                                    warned = true;
                                }
                                retry_at = now + RESTART_BACKOFF;
                            }
                        }
                    }
                }
                // 60 Hz tick even during WASAPI silence (no callbacks).
                next_deadline +=
                    tick_period_for_hz(f32::from_bits(tick_for_thread.load(Ordering::Relaxed)));
                let now = Instant::now();
                if let Some(wait) = next_deadline.checked_duration_since(now) {
                    std::thread::park_timeout(wait);
                } else {
                    next_deadline = now; // fell behind; don't burst
                }
                let gain = f32::from_bits(sensitivity_gain.load(Ordering::Relaxed));
                let frame = ticker.tick(gain);
                // Idle silence republishes nothing: no allocation, no change for readers.
                let silent = frame.is_silent();
                if !(silent && published_silence) {
                    latest_frame.store(Arc::new(frame));
                    published_silence = silent;
                }
            }
            if let Some(b) = backend.as_mut() {
                b.stop();
            }
        })?;

    Ok(AudioWorkerHandle {
        ring,
        shared: Arc::new(WorkerShared {
            tick_hz,
            stop,
            waker: thread.thread().clone(),
            thread: Mutex::new(Some(thread)),
        }),
    })
}

/// Starts cross-platform loopback capture with an explicit stop handle for runtime ownership
/// (dropping the last clone of the handle stops and joins the worker):
/// - Windows: WASAPI Loopback (`host.default_output_device()` opened as an input stream).
/// - macOS: Virtual loopback audio device (`BlackHole` / `Loopback` / `Soundflower`) without ever
///   activating the hardware microphone, plus an external PCM injector handle
///   (`Arc<Mutex<StereoRingBuffer>>`) so `ScreenCaptureKit` can push native system audio directly.
/// - Other platforms: no capture; the ring can still be fed externally.
pub fn start_audio_loopback_worker(
    latest_frame: Arc<ArcSwap<AudioSpectrumFrame>>,
    sensitivity_gain: Arc<AtomicU32>,
    all_monitors_paused: Arc<AtomicBool>,
) -> std::io::Result<AudioWorkerHandle> {
    spawn_audio_worker(
        default_backend,
        latest_frame,
        sensitivity_gain,
        all_monitors_paused,
    )
}

#[cfg(any(target_os = "windows", target_os = "macos"))]
fn default_backend() -> Option<Box<dyn LoopbackBackend>> {
    Some(Box::new(cpal_backend::CpalLoopbackBackend::default()))
}

#[cfg(not(any(target_os = "windows", target_os = "macos")))]
fn default_backend() -> Option<Box<dyn LoopbackBackend>> {
    None
}

/// Pushes one capture callback's PCM with a single non-blocking lock attempt. The real-time audio
/// thread never waits on the analyzer: if the ticker holds the ring (a short copy), this chunk
/// is dropped, which the spectrum cannot notice.
#[cfg(any(target_os = "windows", target_os = "macos"))]
fn push_from_callback(ring: &Mutex<StereoRingBuffer>, data: &[f32], channels: usize) {
    if let Some(mut ring) = ring.try_lock() {
        ring.push_interleaved(data, channels);
    }
}

/// `cpal` OS loopback implementation (Windows WASAPI loopback, macOS virtual device).
#[cfg(any(target_os = "windows", target_os = "macos"))]
mod cpal_backend {
    use super::{push_from_callback, LoopbackBackend, StereoRingBuffer};
    use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
    use cpal::SampleFormat;
    use parking_lot::Mutex;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;
    #[cfg(target_os = "windows")]
    use std::time::{Duration, Instant};

    /// Whether the device started on (identified by the name stored
    /// at `start`) is definitively absent from the current candidate
    /// names. `false` whenever the comparison is inconclusive: no
    /// stored name, no candidates, or every candidate name query
    /// failed — only at least one known candidate name that does not
    /// match the stored name counts as a disappearance. (On Windows
    /// the candidate set is the single default output device, so
    /// this is exactly "the default device changed".)
    fn started_device_missing(stored: Option<&str>, candidate_names: &[Option<String>]) -> bool {
        let Some(stored) = stored else {
            return false;
        };
        let mut saw_known = false;
        for name in candidate_names {
            let Some(name) = name else { continue };
            saw_known = true;
            if name == stored {
                return false;
            }
        }
        saw_known
    }

    /// Whether the just-played stream's start already failed via its
    /// error callback. On WASAPI, `cpal`'s `Stream::play` only QUEUES
    /// the play command: the actual `IAudioClient::Start()` runs on
    /// the stream thread, and a failure there surfaces asynchronously
    /// through the error callback (which sets `failed`) while `play`
    /// itself returned `Ok`. Give that thread a brief grace window to
    /// report before the candidate is trusted — otherwise `start`
    /// returns success on a dead stream and every restart re-picks
    /// the same failing candidate first. On other platforms `play`
    /// starts synchronously, so the flag is already final. A failure
    /// landing after the grace window still sets `failed` for
    /// `needs_restart` to act on; the window only decides whether
    /// THIS candidate is accepted or the loop falls through.
    #[cfg(target_os = "windows")]
    fn async_start_failed(failed: &AtomicBool) -> bool {
        let deadline = Instant::now() + Duration::from_millis(50);
        while !failed.load(Ordering::Relaxed) && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(1));
        }
        failed.load(Ordering::Relaxed)
    }

    #[cfg(not(target_os = "windows"))]
    fn async_start_failed(failed: &AtomicBool) -> bool {
        failed.load(Ordering::Relaxed)
    }

    /// Holds the live `cpal::Stream` (kept alive until [`LoopbackBackend::stop`]).
    #[derive(Default)]
    pub struct CpalLoopbackBackend {
        stream: Option<cpal::Stream>,
        /// Name of the device the stream was opened on.
        device_name: Option<String>,
        /// Set by the stream error callback (device unplugged, format change).
        failed: Arc<AtomicBool>,
    }

    impl LoopbackBackend for CpalLoopbackBackend {
        fn start(&mut self, ring: Arc<Mutex<StereoRingBuffer>>) -> anyhow::Result<f32> {
            self.stop();
            let host = cpal::default_host();
            let candidates = candidate_devices(&host);
            if candidates.is_empty() {
                anyhow::bail!("no loopback audio device available");
            }
            self.failed.store(false, Ordering::Relaxed);
            // Try EVERY (device, config) candidate before giving up: a
            // preferred config a driver rejects at build/play time must
            // not fail the whole capture when a default config (or the
            // next matching loopback device) would have worked — the
            // worker's retry would otherwise re-pick the same candidate
            // and fail identically forever.
            let mut last_error = String::from("unsupported loopback sample format");
            for (device, configs) in &candidates {
                for config in configs {
                    // Fresh failure flag per candidate: a previous
                    // candidate's asynchronous error (or a synchronous
                    // play/build failure's callback) must not poison
                    // this attempt's verdict.
                    self.failed.store(false, Ordering::Relaxed);
                    let sample_rate = config.sample_rate().0 as f32;
                    let Some(stream) = build_capture_stream(
                        device,
                        config,
                        Arc::clone(&ring),
                        Arc::clone(&self.failed),
                    ) else {
                        last_error = format!(
                            "build failed for {} @ {} Hz {}ch {:?}",
                            device.name().unwrap_or_default(),
                            config.sample_rate().0,
                            config.channels(),
                            config.sample_format()
                        );
                        continue;
                    };
                    match stream.play() {
                        Ok(()) => {
                            // WASAPI: `play()` returning `Ok` only means
                            // the start command was queued — a failed
                            // `Start()` reports through the error
                            // callback instead. Treat that like a play
                            // failure and fall through to the next
                            // candidate (the dropped stream's thread is
                            // joined by its `Drop`, so its callback
                            // cannot fire into the next attempt).
                            if async_start_failed(&self.failed) {
                                last_error = format!(
                                    "start failed for {} @ {} Hz (stream error during start)",
                                    device.name().unwrap_or_default(),
                                    config.sample_rate().0
                                );
                                tracing::warn!(
                                    "Audio loopback start failed ({last_error}); trying next candidate"
                                );
                                continue;
                            }
                            // Success: clear any stale failure (e.g. a
                            // rejected earlier candidate's callback that
                            // landed after its attempt) so
                            // `needs_restart` does not restart-loop on a
                            // healthy stream.
                            self.failed.store(false, Ordering::Relaxed);
                            self.device_name = device.name().ok();
                            self.stream = Some(stream);
                            return Ok(sample_rate);
                        }
                        Err(err) => {
                            last_error = format!(
                                "play failed for {} @ {} Hz: {err}",
                                device.name().unwrap_or_default(),
                                config.sample_rate().0
                            );
                            tracing::warn!(
                                "Audio loopback start failed ({last_error}); trying next candidate"
                            );
                        }
                    }
                }
            }
            anyhow::bail!("no loopback audio device/config could be started: {last_error}")
        }

        fn stop(&mut self) {
            self.stream = None;
        }

        fn needs_restart(&mut self) -> bool {
            if self.failed.load(Ordering::Relaxed) {
                return true;
            }
            // Compare against the STARTED device's name (stored at
            // `start`): restart only when that device is definitively
            // gone from the candidate set (Windows: the default
            // output device changed, so the started name is no
            // longer the sole candidate; macOS: the virtual driver
            // that was opened disappeared). Comparing against the
            // FIRST candidate instead would restart-loop forever
            // whenever `start` fell back to a later candidate (the
            // first device still enumerates but never opened).
            // Only a definite disappearance counts: no stored name,
            // an empty candidate list, or failed name queries are
            // NOT a change — treating them as one would
            // restart-loop against the same device every check.
            let Some(stored) = self.device_name.as_deref() else {
                return false;
            };
            let host = cpal::default_host();
            let candidates = candidate_devices(&host);
            started_device_missing(
                Some(stored),
                &candidates
                    .iter()
                    .map(|(device, _)| device.name().ok())
                    .collect::<Vec<_>>(),
            )
        }
    }

    /// Format preference for capture configs, best first: the formats
    /// the loopback path converts natively, in the order `cpal` itself
    /// prefers them (float, then the common integer widths), with the
    /// remaining integer formats after. `None` for a format this cpal
    /// version does not list (non-exhaustive enum) — such a config is
    /// never handed to `build_capture_stream`.
    fn sample_format_preference(format: SampleFormat) -> Option<u32> {
        match format {
            SampleFormat::F32 => Some(0),
            SampleFormat::I16 => Some(1),
            SampleFormat::U16 => Some(2),
            SampleFormat::I32 => Some(3),
            SampleFormat::U8 => Some(4),
            SampleFormat::F64 => Some(5),
            SampleFormat::I64 => Some(6),
            SampleFormat::U32 => Some(7),
            SampleFormat::I8 => Some(8),
            SampleFormat::U64 => Some(9),
            _ => None,
        }
    }

    /// Searches a device's supported INPUT configs for the best
    /// capturable one: highest-format-precedence range (see
    /// [`sample_format_preference`]), materialized at 48 kHz clamped
    /// into the range. A device whose DEFAULT config is an exotic
    /// format (or one `build_input_stream` rejects) is then still
    /// usable — the older code took the default config blindly and
    /// failed the whole capture with "unsupported loopback sample
    /// format". `None` when the device enumerates no supported input
    /// config (callers keep their default-config fallback).
    fn preferred_input_config(device: &cpal::Device) -> Option<cpal::SupportedStreamConfig> {
        let configs = device.supported_input_configs().ok()?;
        let mut best: Option<(u32, cpal::SupportedStreamConfig)> = None;
        for range in configs {
            if range.channels() == 0 {
                continue;
            }
            let Some(rank) = sample_format_preference(range.sample_format()) else {
                continue;
            };
            if best
                .as_ref()
                .is_some_and(|(best_rank, _)| rank >= *best_rank)
            {
                continue;
            }
            let mut rate = 48_000u32;
            if rate < range.min_sample_rate().0 {
                rate = range.min_sample_rate().0;
            } else if rate > range.max_sample_rate().0 {
                rate = range.max_sample_rate().0;
            }
            if let Some(cfg) = range.try_with_sample_rate(cpal::SampleRate(rate)) {
                let is_best = rank == 0;
                best = Some((rank, cfg));
                if is_best {
                    break;
                }
            }
        }
        best.map(|(_, cfg)| cfg)
    }

    /// Every config worth trying to open capture on `device`, best
    /// first and deduped: the searched preferred input config, then
    /// the device defaults (output — the WASAPI loopback enumeration —
    /// and input). `start` falls through this list on build/play
    /// failure instead of giving up on the first rejected config.
    fn candidate_configs(device: &cpal::Device) -> Vec<cpal::SupportedStreamConfig> {
        let mut configs: Vec<cpal::SupportedStreamConfig> = Vec::new();
        let mut push = |cfg: Option<cpal::SupportedStreamConfig>| {
            if let Some(cfg) = cfg {
                if !configs.contains(&cfg) {
                    configs.push(cfg);
                }
            }
        };
        push(preferred_input_config(device));
        push(device.default_output_config().ok());
        push(device.default_input_config().ok());
        configs
    }

    /// All loopback candidate devices with their configs, best first.
    /// Windows has exactly one loopback target (the default output
    /// device opened as input); macOS may enumerate several matching
    /// virtual drivers — `start` tries each in turn.
    #[cfg(target_os = "windows")]
    fn candidate_devices(
        host: &cpal::Host,
    ) -> Vec<(cpal::Device, Vec<cpal::SupportedStreamConfig>)> {
        host.default_output_device()
            .map(|dev| {
                let configs = candidate_configs(&dev);
                (dev, configs)
            })
            .into_iter()
            .filter(|(_, configs)| !configs.is_empty())
            .collect()
    }

    #[cfg(target_os = "macos")]
    fn candidate_devices(
        host: &cpal::Host,
    ) -> Vec<(cpal::Device, Vec<cpal::SupportedStreamConfig>)> {
        let Ok(devices) = host.input_devices() else {
            return Vec::new();
        };
        let mut out = Vec::new();
        for dev in devices {
            let name = dev.name().unwrap_or_default().to_ascii_lowercase();
            if name.contains("blackhole")
                || name.contains("loopback")
                || name.contains("soundflower")
            {
                let configs = candidate_configs(&dev);
                if !configs.is_empty() {
                    out.push((dev, configs));
                }
            }
        }
        out
    }

    /// Builds a stream supporting every `cpal` sample format this
    /// version lists (F32/F64 pass through; the integer formats are
    /// normalized to [-1, 1] f32), pushing normalized f32 frames. A
    /// device whose only/default format is e.g. I32 or U8 previously
    /// failed the whole capture as "unsupported loopback sample
    /// format"; converting here (with the config search in
    /// `preferred_input_config` preferring the plain formats) keeps
    /// it usable.
    fn build_capture_stream(
        device: &cpal::Device,
        config: &cpal::SupportedStreamConfig,
        ring: Arc<Mutex<StereoRingBuffer>>,
        failed: Arc<AtomicBool>,
    ) -> Option<cpal::Stream> {
        let channels = config.channels() as usize;
        let stream_config: cpal::StreamConfig = config.clone().into();
        let err_fn = move |err: cpal::StreamError| {
            tracing::warn!("Audio loopback stream error: {err}");
            failed.store(true, Ordering::Relaxed);
        };

        macro_rules! converted_stream {
            ($ty:ty, $to_f32:expr) => {{
                let mut scratch: Vec<f32> = Vec::new();
                let to_f32 = $to_f32;
                device
                    .build_input_stream(
                        &stream_config,
                        move |data: &[$ty], _: &cpal::InputCallbackInfo| {
                            scratch.clear();
                            scratch.extend(data.iter().map(|&s| to_f32(s)));
                            push_from_callback(&ring, &scratch, channels);
                        },
                        err_fn,
                        None,
                    )
                    .ok()
            }};
        }

        match config.sample_format() {
            SampleFormat::F32 => device
                .build_input_stream(
                    &stream_config,
                    move |data: &[f32], _: &cpal::InputCallbackInfo| {
                        push_from_callback(&ring, data, channels);
                    },
                    err_fn,
                    None,
                )
                .ok(),
            SampleFormat::F64 => converted_stream!(f64, |s: f64| s as f32),
            SampleFormat::I8 => converted_stream!(i8, |s: i8| s as f32 / 128.0),
            SampleFormat::I16 => converted_stream!(i16, |s: i16| s as f32 / 32768.0),
            SampleFormat::I32 => {
                converted_stream!(i32, |s: i32| (s as f64 / 2_147_483_648.0) as f32)
            }
            SampleFormat::I64 => {
                converted_stream!(i64, |s: i64| (s as f64 / 9_223_372_036_854_775_808.0)
                    as f32)
            }
            SampleFormat::U8 => converted_stream!(u8, |s: u8| (s as f32 - 128.0) / 128.0),
            SampleFormat::U16 => {
                converted_stream!(u16, |s: u16| (s as f32 - 32768.0) / 32768.0)
            }
            SampleFormat::U32 => converted_stream!(u32, |s: u32| ((s as f64 - 2_147_483_648.0)
                / 2_147_483_648.0)
                as f32),
            SampleFormat::U64 => converted_stream!(u64, |s: u64| ((s as f64
                - 9_223_372_036_854_775_808.0)
                / 9_223_372_036_854_775_808.0)
                as f32),
            _ => None,
        }
    }

    #[cfg(test)]
    mod tests {
        use super::{async_start_failed, started_device_missing};
        use std::sync::atomic::AtomicBool;

        fn names(list: &[&str]) -> Vec<Option<String>> {
            list.iter().map(|s| Some(s.to_string())).collect()
        }

        #[test]
        fn started_device_missing_only_on_definite_absence() {
            // Started device still among candidates (even when it is
            // not the first — the fallback-start case that used to
            // restart-loop): not missing.
            assert!(!started_device_missing(
                Some("BlackHole 2ch"),
                &names(&["Loopback", "BlackHole 2ch"])
            ));
            // Started device gone, other candidates remain: missing.
            assert!(started_device_missing(
                Some("BlackHole 2ch"),
                &names(&["Loopback"])
            ));
            // Inconclusive comparisons never count as a change.
            assert!(!started_device_missing(None, &names(&["Loopback"])));
            assert!(!started_device_missing(Some("BlackHole 2ch"), &[]));
            assert!(!started_device_missing(
                Some("BlackHole 2ch"),
                &[None, None]
            ));
            // A failed name query beside a known different name is
            // still a definite absence of the started device.
            assert!(started_device_missing(
                Some("BlackHole 2ch"),
                &[None, Some("Loopback".into())]
            ));
        }

        #[test]
        fn async_start_failed_mirrors_the_failed_flag() {
            // The error callback is the only channel a failed WASAPI
            // `Start()` reports on (play only queues the command), so
            // the verdict is exactly the flag: set means this
            // candidate must fall through to the next one.
            assert!(async_start_failed(&AtomicBool::new(true)));
            assert!(!async_start_failed(&AtomicBool::new(false)));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SR: f32 = 48_000.0;

    fn sine(freq: f32, amp: f32, n: usize) -> Vec<f32> {
        (0..n)
            .map(|i| amp * (2.0 * PI * freq * i as f32 / SR).sin())
            .collect()
    }

    fn argmax(bands: &[f32]) -> usize {
        bands
            .iter()
            .enumerate()
            .max_by(|a, b| a.1.total_cmp(b.1))
            .map(|(i, _)| i)
            .unwrap()
    }

    /// Band index a frequency falls into for `n` log-spaced bands over 20 Hz..16 kHz.
    fn expected_band(freq: f32, n: usize) -> usize {
        let t = (freq / 20.0).ln() / (16000.0_f32 / 20.0).ln();
        ((t * n as f32).floor() as usize).min(n - 1)
    }

    fn stereo_snapshot(l: &[f32], r: &[f32]) -> ([f32; FFT_SIZE], [f32; FFT_SIZE]) {
        let mut ring = StereoRingBuffer::new();
        let inter: Vec<f32> = l.iter().zip(r).flat_map(|(a, b)| [*a, *b]).collect();
        ring.push_interleaved(&inter, 2);
        ring.snapshot_or_silence()
    }

    #[test]
    fn default_spectrum_frame_is_zeroed() {
        let frame = AudioSpectrumFrame::default();
        assert_eq!(frame.web_stereo_128.len(), 128);
        assert!(frame.web_stereo_128.iter().all(|&v| v == 0.0));
        assert!(frame.is_silent());
        // The 64-band fields count too: a frame nonzero ONLY there (and
        // nowhere else) is not silent.
        let mut only64 = AudioSpectrumFrame::default();
        only64.right_64[63] = 0.5;
        assert!(!only64.is_silent());
        let mut only64_left = AudioSpectrumFrame::default();
        only64_left.left_64[0] = 0.5;
        assert!(!only64_left.is_silent());
    }

    #[test]
    fn ring_keeps_latest_fft_size_samples_and_mono_is_duplicated() {
        let mut ring = StereoRingBuffer::new();
        let data: Vec<f32> = (0..FFT_SIZE + 100).map(|i| i as f32).collect();
        ring.push_interleaved(&data, 1);
        assert_eq!(ring.left.len(), FFT_SIZE);
        assert_eq!(ring.left.back().copied(), Some((FFT_SIZE + 99) as f32));
        assert_eq!(ring.left, ring.right);
        ring.push_interleaved(&[1.0], 0); // channels == 0 is a no-op
        assert_eq!(ring.left.len(), FFT_SIZE);
    }

    #[test]
    fn dominant_band_matches_sine_frequency() {
        for &freq in &[200.0_f32, 1000.0, 5000.0] {
            let pcm = sine(freq, 0.01, FFT_SIZE);
            let (l, r) = stereo_snapshot(&pcm, &pcm);
            let mut a = SpectrumAnalyzer::new(SR);
            let f = a.process_stereo_pcm(&l, &r, 1.0).clone();

            let got64 = argmax(&f.left_64);
            let exp64 = expected_band(freq, 64);
            assert!(
                got64.abs_diff(exp64) <= 1,
                "{freq} Hz: 64-band argmax {got64}, expected {exp64}"
            );
            let got32 = argmax(&f.left_32);
            assert!(got32.abs_diff(expected_band(freq, 32)) <= 1, "{freq} Hz 32");
            let got16 = argmax(&f.left_16);
            assert!(got16.abs_diff(expected_band(freq, 16)) <= 1, "{freq} Hz 16");
            assert!(f.left_64[got64] > 0.05);
            assert_eq!(f.left_64, f.right_64);
            assert_eq!(&f.web_stereo_128[..64], &f.left_64[..]);
            assert_eq!(&f.web_stereo_128[64..], &f.right_64[..]);
        }
    }

    #[test]
    fn stereo_channels_are_independent() {
        let tone = sine(1000.0, 0.01, FFT_SIZE);
        let zeros = vec![0.0; FFT_SIZE];
        let (l, r) = stereo_snapshot(&tone, &zeros);
        let mut a = SpectrumAnalyzer::new(SR);
        let f = a.process_stereo_pcm(&l, &r, 1.0).clone();
        assert!(f.left_64.iter().any(|&v| v > 0.05));
        assert!(f.right_64.iter().all(|&v| v == 0.0));
    }

    #[test]
    fn silence_watchdog_returns_zero_pcm_after_35ms() {
        let mut ring = StereoRingBuffer::new();
        ring.push_interleaved(&sine(1000.0, 0.5, FFT_SIZE * 2), 1);
        let t0 = ring.last_write;

        let (l, _) = ring.snapshot_or_silence_at(t0 + Duration::from_millis(20));
        assert!(l.iter().any(|&v| v != 0.0), "fresh data must pass through");

        let (l, r) = ring.snapshot_or_silence_at(t0 + Duration::from_millis(36));
        assert!(l.iter().all(|&v| v == 0.0) && r.iter().all(|&v| v == 0.0));
    }

    #[test]
    fn fresh_ring_reports_silence() {
        let ring = StereoRingBuffer::new();
        let (l, r) = ring.snapshot_or_silence();
        assert!(l.iter().all(|&v| v == 0.0) && r.iter().all(|&v| v == 0.0));
    }

    #[test]
    fn stale_ring_zeros_the_spectrum() {
        let ring = Arc::new(Mutex::new(StereoRingBuffer::new()));
        ring.lock()
            .push_interleaved(&sine(1000.0, 0.01, FFT_SIZE), 1);
        let t0 = ring.lock().last_write;
        let mut ticker = AudioTicker::new(Arc::clone(&ring), SR);

        // Live audio: spectrum is non-zero.
        let live = ticker.tick_at(t0 + Duration::from_millis(5), 1.0);
        assert!(!live.is_silent());

        // Capture callback stopped (WASAPI silence): watchdog feeds zeros, bands decay to 0.
        let mut now = t0 + Duration::from_millis(40);
        let mut prev_peak = live.left_64.iter().copied().fold(0.0, f32::max);
        let mut frame = live;
        for _ in 0..120 {
            now += Duration::from_nanos(16_666_667);
            frame = ticker.tick_at(now, 1.0);
            let peak = frame.left_64.iter().copied().fold(0.0, f32::max);
            assert!(peak <= prev_peak, "decay must be monotonic");
            prev_peak = peak;
        }
        assert!(frame.is_silent(), "spectrum must converge to exactly zero");
        assert!(frame.left_64.iter().all(|&v| v == 0.0));
        assert!(frame.right_64.iter().all(|&v| v == 0.0));
    }

    #[test]
    fn push_matches_a_per_sample_reference_for_any_chunk_size() {
        // Reference: the old one-sample-at-a-time ring.
        fn reference(chunks: &[(Vec<f32>, usize)]) -> (VecDeque<f32>, VecDeque<f32>) {
            let mut l: VecDeque<f32> = VecDeque::from(vec![0.0; FFT_SIZE]);
            let mut r = l.clone();
            for (data, ch) in chunks {
                for f in data.chunks_exact(*ch) {
                    l.pop_front();
                    r.pop_front();
                    l.push_back(f[0]);
                    r.push_back(if *ch >= 2 { f[1] } else { f[0] });
                }
            }
            (l, r)
        }
        let mut n = 0.0_f32;
        let mut chunks = Vec::new();
        for (len, ch) in [
            (7, 2),
            (100, 1),
            (5000, 2),
            (1, 1),
            (2048 * 3 + 2, 2),
            (13, 3),
        ] {
            let data: Vec<f32> = (0..len * ch)
                .map(|_| {
                    n += 1.0;
                    n
                })
                .collect();
            chunks.push((data, ch));
        }
        let mut ring = StereoRingBuffer::new();
        for (data, ch) in &chunks {
            ring.push_interleaved(data, *ch);
        }
        let (l, r) = reference(&chunks);
        assert_eq!(ring.left, l);
        assert_eq!(ring.right, r);
        assert_eq!(ring.left.len(), FFT_SIZE);
    }

    #[test]
    fn silence_path_matches_fft_of_zeros_and_then_stops_working() {
        let pcm = sine(1000.0, 0.01, FFT_SIZE);
        let (l, r) = stereo_snapshot(&pcm, &pcm);
        let zeros = [0.0_f32; FFT_SIZE];
        let mut fast = SpectrumAnalyzer::new(SR);
        let mut full = SpectrumAnalyzer::new(SR);
        let seed = fast.process_stereo_pcm(&l, &r, 1.0).clone();
        full.process_stereo_pcm(&l, &r, 1.0);
        assert!(!seed.is_silent());
        for _ in 0..200 {
            let a = fast.process_silence().clone();
            // Force the real FFT path with a denormal-sized, non-zero input.
            let mut tiny = zeros;
            tiny[0] = f32::MIN_POSITIVE;
            let b = full.process_stereo_pcm(&tiny, &tiny, 1.0).clone();
            assert_eq!(a.left_64, b.left_64);
            assert_eq!(a.right_16, b.right_16);
            assert_eq!(a.web_stereo_128, b.web_stereo_128);
        }
        assert!(fast.process_silence().is_silent());
        // All-zero input takes the same shortcut.
        let mut z = SpectrumAnalyzer::new(SR);
        assert!(z.process_stereo_pcm(&zeros, &zeros, 1.0).is_silent());
    }

    #[test]
    fn band_edges_are_ordered_and_cover_the_log_range() {
        for n in [16, 32, 64] {
            let edges = band_edges(n, SR);
            assert_eq!(edges.len(), n);
            let mut prev_start = 0;
            for &(a, b) in &edges {
                assert!(a >= 1 && b > a && b <= FFT_SIZE / 2);
                assert!(a >= prev_start);
                prev_start = a;
            }
            assert_eq!(edges[0].0, 1);
        }
    }

    #[test]
    fn sensitivity_gain_scales_output() {
        let pcm = sine(1000.0, 0.001, FFT_SIZE);
        let (l, r) = stereo_snapshot(&pcm, &pcm);
        let lo = SpectrumAnalyzer::new(SR)
            .process_stereo_pcm(&l, &r, 1.0)
            .left_64
            .iter()
            .copied()
            .fold(0.0, f32::max);
        let hi = SpectrumAnalyzer::new(SR)
            .process_stereo_pcm(&l, &r, 4.0)
            .left_64
            .iter()
            .copied()
            .fold(0.0, f32::max);
        assert!(hi > lo * 2.0);
    }

    #[test]
    fn stopping_worker_releases_capture_backend() {
        struct CaptureProbe(std::sync::mpsc::Sender<()>);
        impl LoopbackBackend for CaptureProbe {
            fn start(&mut self, _: Arc<Mutex<StereoRingBuffer>>) -> anyhow::Result<f32> {
                Ok(SR)
            }
        }
        impl Drop for CaptureProbe {
            fn drop(&mut self) {
                let _ = self.0.send(());
            }
        }
        let (released, receiver) = std::sync::mpsc::channel();
        let worker = spawn_audio_worker(
            move || Some(Box::new(CaptureProbe(released)) as Box<dyn LoopbackBackend>),
            Arc::new(ArcSwap::from_pointee(AudioSpectrumFrame::default())),
            Arc::new(AtomicU32::new(1.0_f32.to_bits())),
            Arc::new(AtomicBool::new(false)),
        )
        .unwrap();
        worker.stop();
        receiver
            .recv_timeout(Duration::from_secs(2))
            .expect("capture must be released on stop");
    }

    /// Backend that feeds synthetic PCM from its own thread until `seen` is set (or 5 s pass),
    /// then stops calling back, like WASAPI loopback when playback ends. Waiting for `seen`
    /// instead of a fixed 300 ms keeps a slow CI runner from missing the whole burst.
    struct BurstBackend(Arc<AtomicBool>);

    impl LoopbackBackend for BurstBackend {
        fn start(&mut self, ring: Arc<Mutex<StereoRingBuffer>>) -> anyhow::Result<f32> {
            let seen = Arc::clone(&self.0);
            std::thread::spawn(move || {
                let chunk = sine(1000.0, 0.01, 480);
                let end = Instant::now() + Duration::from_secs(5);
                while Instant::now() < end && !seen.load(Ordering::Acquire) {
                    ring.lock().push_interleaved(&chunk, 1);
                    std::thread::sleep(Duration::from_millis(10));
                }
            });
            Ok(SR)
        }
    }

    #[test]
    fn worker_publishes_then_watchdog_zeros_frame() {
        let latest = Arc::new(ArcSwap::from_pointee(AudioSpectrumFrame::default()));
        let seen = Arc::new(AtomicBool::new(false));
        let backend_seen = Arc::clone(&seen);
        let handle = spawn_audio_worker(
            move || {
                Some(Box::new(BurstBackend(Arc::clone(&backend_seen))) as Box<dyn LoopbackBackend>)
            },
            Arc::clone(&latest),
            Arc::new(AtomicU32::new(1.0_f32.to_bits())),
            Arc::new(AtomicBool::new(false)),
        )
        .unwrap();

        let wait_for = |pred: &dyn Fn(&AudioSpectrumFrame) -> bool| {
            let deadline = Instant::now() + Duration::from_secs(5);
            while Instant::now() < deadline {
                if pred(&latest.load()) {
                    return true;
                }
                std::thread::sleep(Duration::from_millis(2));
            }
            false
        };

        assert!(wait_for(&|f| !f.is_silent()), "live audio must publish");
        seen.store(true, Ordering::Release);
        assert!(
            wait_for(&|f| f.is_silent()),
            "frame must return to zeros without further callbacks"
        );
        handle.stop();
    }

    /// Counts how the worker drives a backend.
    #[derive(Default)]
    struct Counters {
        starts: std::sync::atomic::AtomicUsize,
        stops: std::sync::atomic::AtomicUsize,
        restart: AtomicBool,
        dropped: AtomicBool,
    }

    struct MockBackend {
        counters: Arc<Counters>,
        fail_starts: usize,
    }

    impl LoopbackBackend for MockBackend {
        fn start(&mut self, _ring: Arc<Mutex<StereoRingBuffer>>) -> anyhow::Result<f32> {
            if self.fail_starts > 0 {
                self.fail_starts -= 1;
                anyhow::bail!("device busy");
            }
            self.counters.starts.fetch_add(1, Ordering::SeqCst);
            Ok(44_100.0)
        }
        fn stop(&mut self) {
            self.counters.stops.fetch_add(1, Ordering::SeqCst);
        }
        fn needs_restart(&mut self) -> bool {
            self.counters.restart.swap(false, Ordering::SeqCst)
        }
    }

    impl Drop for MockBackend {
        fn drop(&mut self) {
            self.counters.dropped.store(true, Ordering::SeqCst);
        }
    }

    fn wait_for(what: &str, cond: impl Fn() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(10);
        while !cond() {
            assert!(Instant::now() < deadline, "timed out waiting for {what}");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    fn spawn_mock(
        counters: &Arc<Counters>,
        fail_starts: usize,
        paused: &Arc<AtomicBool>,
    ) -> AudioWorkerHandle {
        let c = Arc::clone(counters);
        spawn_audio_worker(
            move || {
                Some(Box::new(MockBackend {
                    counters: c,
                    fail_starts,
                }) as Box<dyn LoopbackBackend>)
            },
            Arc::default(),
            Arc::new(AtomicU32::new(1.0f32.to_bits())),
            Arc::clone(paused),
        )
        .unwrap()
    }

    #[test]
    fn worker_releases_the_device_while_paused_and_reopens_on_resume() {
        let counters = Arc::new(Counters::default());
        let paused = Arc::new(AtomicBool::new(false));
        let worker = spawn_mock(&counters, 0, &paused);
        wait_for("first start", || {
            counters.starts.load(Ordering::SeqCst) == 1
        });
        paused.store(true, Ordering::SeqCst);
        wait_for("device release", || {
            counters.stops.load(Ordering::SeqCst) == 1
        });
        assert_eq!(counters.starts.load(Ordering::SeqCst), 1);
        paused.store(false, Ordering::SeqCst);
        wait_for("restart on resume", || {
            counters.starts.load(Ordering::SeqCst) == 2
        });
        drop(worker);
    }

    #[test]
    fn worker_restarts_after_a_stream_error_or_device_change() {
        let counters = Arc::new(Counters::default());
        let paused = Arc::new(AtomicBool::new(false));
        let worker = spawn_mock(&counters, 0, &paused);
        wait_for("first start", || {
            counters.starts.load(Ordering::SeqCst) == 1
        });
        counters.restart.store(true, Ordering::SeqCst);
        wait_for("restart", || counters.starts.load(Ordering::SeqCst) == 2);
        assert!(counters.stops.load(Ordering::SeqCst) >= 1);
        drop(worker);
    }

    #[test]
    fn worker_retries_a_failed_start() {
        let counters = Arc::new(Counters::default());
        let paused = Arc::new(AtomicBool::new(false));
        let worker = spawn_mock(&counters, 1, &paused);
        wait_for("retry after failure", || {
            counters.starts.load(Ordering::SeqCst) == 1
        });
        drop(worker);
    }

    #[test]
    fn dropping_the_last_handle_stops_and_joins_the_worker() {
        let counters = Arc::new(Counters::default());
        let paused = Arc::new(AtomicBool::new(false));
        let worker = spawn_mock(&counters, 0, &paused);
        let clone = worker.clone();
        wait_for("start", || counters.starts.load(Ordering::SeqCst) == 1);
        drop(worker);
        std::thread::sleep(Duration::from_millis(100));
        assert!(
            !counters.dropped.load(Ordering::SeqCst),
            "a live clone keeps the worker running"
        );
        drop(clone);
        // Drop joined the thread: the backend was stopped and released already.
        assert!(counters.dropped.load(Ordering::SeqCst));
        assert!(counters.stops.load(Ordering::SeqCst) >= 1);
    }
}
