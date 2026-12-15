//! Windows Media Foundation decoder for embedded `.tex` MP4 video textures
//! (`free_image_format == 35`).
//!
//! Compiled as `crate::win_video` (Windows only); the counterpart of `crate::mac_video`. The
//! renderer extracts the MP4 to `<wallpaper_dir>/.cache/<name>.mp4`; this module plays that file
//! with `IMFMediaEngine` in frame-server mode, the Media Foundation equivalent of `AVPlayer`:
//! hardware decode (D3D11VA through a DXGI device manager), audio output, gapless looping
//! (`SetLoop`), playback rate and volume all come from the engine.
//!
//! Each decoder owns a dedicated `truongpaper-video` thread (COM MTA) with its own D3D11 device.
//! The thread polls `OnVideoStreamTick`, and for every new presentation frame it calls
//! `TransferVideoFrame` into a `B8G8R8A8` render target, copies it to a staging texture, maps it
//! and stores tightly packed BGRA rows (alpha forced to 255) as the latest frame. The render
//! thread takes that frame without decoding anything itself; buffers rotate between the two
//! threads, so steady-state playback does not allocate.
//!
//! Opening is asynchronous like `AVPlayerItem`: [`WinVideoDecoder::open`] fails only when the file
//! is missing or Media Foundation / the engine cannot be created. A file the installed codecs
//! cannot decode (for example HEVC without the Store "HEVC Video Extensions") reports
//! [`WinVideoStatus::Failed`], logs a warning and never produces frames, so the scene keeps its
//! placeholder texture.
//!
//! `truongpaper-platform` does not depend on `truongpaper-renderer`, so frames are returned as
//! plain `(width, height, stride, bytes)` tuples; the app glue adapts them to the renderer's
//! `VideoFrameSource`.

use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender, SyncSender};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, Context, Result};
use parking_lot::Mutex;
use windows::core::{Interface, BSTR, HRESULT, PCWSTR};
use windows::Win32::Foundation::{HMODULE, RECT, S_FALSE, S_OK};
use windows::Win32::Graphics::Direct3D::{
    D3D_DRIVER_TYPE, D3D_DRIVER_TYPE_HARDWARE, D3D_DRIVER_TYPE_WARP,
};
use windows::Win32::Graphics::Direct3D11::{
    D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext, ID3D11Multithread, ID3D11Texture2D,
    D3D11_BIND_RENDER_TARGET, D3D11_CPU_ACCESS_READ, D3D11_CREATE_DEVICE_BGRA_SUPPORT,
    D3D11_CREATE_DEVICE_FLAG, D3D11_CREATE_DEVICE_VIDEO_SUPPORT, D3D11_MAPPED_SUBRESOURCE,
    D3D11_MAP_READ, D3D11_SDK_VERSION, D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT,
    D3D11_USAGE_STAGING,
};
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC};
use windows::Win32::Media::MediaFoundation::{
    CLSID_MFMediaEngineClassFactory, IMFAttributes, IMFDXGIDeviceManager, IMFMediaEngine,
    IMFMediaEngineClassFactory, IMFMediaEngineNotify, IMFMediaEngineNotify_Impl,
    MFCreateAttributes, MFCreateDXGIDeviceManager, MFShutdown, MFStartup, MFARGB, MFSTARTUP_FULL,
    MF_MEDIA_ENGINE_CALLBACK, MF_MEDIA_ENGINE_DXGI_MANAGER, MF_MEDIA_ENGINE_EVENT_ERROR,
    MF_MEDIA_ENGINE_EVENT_FORMATCHANGE, MF_MEDIA_ENGINE_EVENT_LOADEDMETADATA,
    MF_MEDIA_ENGINE_EVENT_RESOURCELOST, MF_MEDIA_ENGINE_VIDEO_OUTPUT_FORMAT, MF_VERSION,
};
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoUninitialize, CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED,
};

/// Same range as the renderer's `MIN_PLAYBACK_SPEED..=MAX_PLAYBACK_SPEED`.
pub const MIN_VIDEO_RATE: f32 = 0.1;
pub const MAX_VIDEO_RATE: f32 = 2.0;

/// Poll interval for `OnVideoStreamTick` while playing (well under one frame at 120 fps).
const PLAYING_POLL: Duration = Duration::from_millis(4);
/// Poll interval while paused after a first frame, or after a failure (only commands matter).
const IDLE_POLL: Duration = Duration::from_millis(100);
/// Consecutive `next_frame` errors before the decoder latches `Failed` (before that,
/// retries back off exponentially instead of spinning/log-spamming at poll rate).
const MAX_FRAME_ERRORS: u32 = 30;
/// Upper bound for engine creation in [`WinVideoDecoder::open`] (D3D11 device + engine).
const OPEN_TIMEOUT: Duration = Duration::from_secs(10);
/// Upper bound for joining the decode thread in `Drop`: a thread stuck inside
/// Media Foundation is detached rather than stalling process teardown forever.
const JOIN_TIMEOUT: Duration = Duration::from_secs(2);

/// Clamps a playback rate to `0.1..=2.0`; non-finite values fall back to `1.0`.
pub fn clamp_video_rate(rate: f32) -> f32 {
    if rate.is_finite() {
        rate.clamp(MIN_VIDEO_RATE, MAX_VIDEO_RATE)
    } else {
        1.0
    }
}

/// Clamps a volume to `0..=1`; NaN becomes `0.0`.
pub fn clamp_video_volume(volume: f32) -> f32 {
    if volume.is_nan() {
        0.0
    } else {
        volume.clamp(0.0, 1.0)
    }
}

/// Builds the `SetSource` BSTR directly from the path's wide units
/// (`OsStrExt::encode_wide`), with NO lossy UTF-8 conversion in between:
/// `to_string_lossy` replaces unpaired surrogates in a Windows filename
/// with U+FFFD, so Media Foundation would open a different (missing)
/// file than the one that exists on disk.
fn wide_path_bstr(path: &Path) -> BSTR {
    use std::os::windows::ffi::OsStrExt;
    let wide: Vec<u16> = path.as_os_str().encode_wide().collect();
    BSTR::from_wide(&wide)
}

/// Backoff before the next `RESOURCELOST` recreation attempt: 100ms,
/// doubling per failed attempt, capped at 5s. A transient TDR usually
/// clears within the first retries; the cap keeps a permanently failing
/// recreation from spinning device creation at poll rate.
fn resource_lost_retry_delay(attempt: u32) -> Duration {
    let shift = attempt.saturating_sub(1).min(6);
    Duration::from_millis((100u64 << shift).min(5_000))
}

/// `(width, height, stride, bytes)` of a BGRA frame. Rows are tightly packed (`stride == width * 4`).
pub type BgraFrame = (u32, u32, usize, Vec<u8>);

/// Load state of the media engine (the `AVPlayerItem.status` equivalent).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WinVideoStatus {
    /// Source set, metadata not loaded yet.
    Loading,
    /// Metadata loaded and a video stream is present.
    Ready {
        width: u32,
        height: u32,
        has_audio: bool,
    },
    /// The file cannot be played (missing codec, corrupt file, no video stream, ...).
    Failed(String),
}

/// Latest decoded frame shared between the decode thread and the render thread.
struct FrameSlot {
    width: u32,
    height: u32,
    data: Vec<u8>,
    /// `true` until the render thread takes the frame.
    fresh: bool,
}

struct Shared {
    slot: Mutex<FrameSlot>,
    status: Mutex<WinVideoStatus>,
    /// Last playback rate whose *default* rate was successfully applied
    /// on the decode thread (`SetPlaybackRate` + `SetDefaultPlaybackRate`
    /// both succeeded). `rate()` reports this — the rate that survives the
    /// engine's internal restart at each loop — not the last requested
    /// rate, which an async command may not have applied (or may have
    /// failed to make the default).
    applied_rate: Mutex<f32>,
}

enum Command {
    Play,
    Pause,
    Rate(f32),
    Volume(f32),
    Muted(bool),
    Shutdown,
}

/// Looping `IMFMediaEngine` over a local MP4 file producing BGRA frames.
///
/// Created paused at rate `1.0`; call [`WinVideoDecoder::play`] to start. All Media Foundation
/// objects live on the decoder's own thread, so the handle itself is `Send`.
pub struct WinVideoDecoder {
    shared: Arc<Shared>,
    commands: Sender<Command>,
    thread: Option<JoinHandle<()>>,
    paused: bool,
}

impl WinVideoDecoder {
    /// Opens `path` (an extracted `.cache/<name>.mp4`). The file must exist; decoding errors
    /// surface asynchronously as [`WinVideoStatus::Failed`] and an absence of frames.
    pub fn open(path: &Path) -> Result<Self> {
        let meta = std::fs::metadata(path)
            .with_context(|| format!("video file not found: {}", path.display()))?;
        if !meta.is_file() {
            bail!("video path is not a file: {}", path.display());
        }
        let shared = Arc::new(Shared {
            slot: Mutex::new(FrameSlot {
                width: 0,
                height: 0,
                data: Vec::new(),
                fresh: false,
            }),
            status: Mutex::new(WinVideoStatus::Loading),
            applied_rate: Mutex::new(1.0),
        });
        let (commands, command_rx) = mpsc::channel();
        let (ready_tx, ready_rx) = mpsc::sync_channel(1);
        let thread_shared = Arc::clone(&shared);
        let thread_path = path.to_path_buf();
        let thread = std::thread::Builder::new()
            .name("truongpaper-video".into())
            .spawn(move || video_thread(thread_path, thread_shared, command_rx, ready_tx))
            .context("spawn video decode thread")?;
        match ready_rx.recv_timeout(OPEN_TIMEOUT) {
            Ok(Ok(())) => {}
            Ok(Err(err)) => {
                // Bounded join (the errored thread is unwinding, but an
                // unbounded `join()` here would hang `open` forever if it
                // wedged in teardown): wait up to JOIN_TIMEOUT, then detach.
                join_thread_bounded(thread, JOIN_TIMEOUT, "video decode thread (open failed)");
                return Err(err);
            }
            Err(_) => {
                // The thread is stuck inside Media Foundation; detach it rather than block.
                let _ = commands.send(Command::Shutdown);
                bail!("Media Foundation engine creation timed out");
            }
        }
        tracing::debug!(path = %path.display(), "opened Media Foundation video decoder");
        Ok(Self {
            shared,
            commands,
            thread: Some(thread),
            paused: true,
        })
    }

    /// Copies the newest decoded frame into a fresh `Vec` (see
    /// [`Self::copy_latest_bgra_frame_into`] for the allocation-free variant).
    pub fn copy_latest_bgra_frame(&mut self) -> Option<BgraFrame> {
        let mut bytes = Vec::new();
        let (width, height, stride) = self.copy_latest_bgra_frame_into(&mut bytes)?;
        Some((width, height, stride, bytes))
    }

    /// Moves the newest frame decoded since the last call into `buf` and returns
    /// `(width, height, stride)`. `buf`'s previous allocation is handed to the decode thread for
    /// a later frame, so a recycled buffer costs no allocation. Returns `None` when no new frame
    /// was decoded (always the case while paused after the first frame).
    pub fn copy_latest_bgra_frame_into(&mut self, buf: &mut Vec<u8>) -> Option<(u32, u32, usize)> {
        let mut slot = self.shared.slot.lock();
        if !slot.fresh {
            return None;
        }
        slot.fresh = false;
        std::mem::swap(buf, &mut slot.data);
        Some((slot.width, slot.height, slot.width as usize * 4))
    }

    /// Requests a playback rate (clamped to `0.1..=2.0`). Applied
    /// asynchronously on the decode thread; [`Self::rate`] reports the
    /// last rate fully applied there (playback + default), which is the
    /// initial `1.0` until the first successful application.
    pub fn set_rate(&mut self, rate: f32) {
        let _ = self.commands.send(Command::Rate(clamp_video_rate(rate)));
    }

    pub fn set_volume(&mut self, volume: f32) {
        let _ = self
            .commands
            .send(Command::Volume(clamp_video_volume(volume)));
    }

    pub fn set_muted(&mut self, muted: bool) {
        let _ = self.commands.send(Command::Muted(muted));
    }

    pub fn play(&mut self) {
        self.paused = false;
        let _ = self.commands.send(Command::Play);
    }

    pub fn pause(&mut self) {
        self.paused = true;
        let _ = self.commands.send(Command::Pause);
    }

    pub fn is_paused(&self) -> bool {
        self.paused
    }

    /// The last playback rate successfully applied as the engine default
    /// on the decode thread (see [`Shared::applied_rate`]); `1.0` until
    /// the first `Rate` command fully applies.
    pub fn rate(&self) -> f32 {
        *self.shared.applied_rate.lock()
    }

    /// Current load state; lets callers detect files Media Foundation cannot decode.
    pub fn status(&self) -> WinVideoStatus {
        self.shared.status.lock().clone()
    }
}

/// Joins `thread`, waiting at most `timeout`: a thread stuck inside Media
/// Foundation is detached (dropping the handle) rather than blocking the
/// caller — `open` error paths and `Drop` included — forever.
fn join_thread_bounded(thread: JoinHandle<()>, timeout: Duration, what: &str) {
    let deadline = Instant::now() + timeout;
    loop {
        if thread.is_finished() {
            let _ = thread.join();
            return;
        }
        if Instant::now() >= deadline {
            tracing::warn!("{what} did not exit within {timeout:?}; detaching it");
            return;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
}

impl Drop for WinVideoDecoder {
    fn drop(&mut self) {
        let _ = self.commands.send(Command::Shutdown);
        if let Some(thread) = self.thread.take() {
            // Bounded join (see `join_thread_bounded`): the decode loop polls
            // commands at IDLE_POLL cadence, so a healthy thread exits almost
            // immediately.
            join_thread_bounded(thread, JOIN_TIMEOUT, "video decode thread");
        }
    }
}

/// Copies `height` rows of `width` BGRA pixels from `src` (row pitch `pitch`) into `dst` as
/// tightly packed rows and forces every alpha byte to 255 (video is opaque; some drivers leave
/// the X channel of `B8G8R8X8`-style output undefined). Returns `false` when `src` is too short.
fn copy_rows_opaque(
    dst: &mut Vec<u8>,
    src: &[u8],
    width: usize,
    height: usize,
    pitch: usize,
) -> bool {
    let row = width * 4;
    if width == 0 || height == 0 || pitch < row {
        return false;
    }
    let needed = pitch * (height - 1) + row;
    if src.len() < needed {
        return false;
    }
    dst.clear();
    dst.reserve(row * height);
    for y in 0..height {
        let start = y * pitch;
        dst.extend_from_slice(&src[start..start + row]);
    }
    for alpha in dst.iter_mut().skip(3).step_by(4) {
        *alpha = 255;
    }
    true
}

// ---------------------------------------------------------------------------------------------
// Decode thread
// ---------------------------------------------------------------------------------------------

/// `(generation, event, param1, param2)` from
/// `IMFMediaEngineNotify::EventNotify`. The generation tags every
/// event with the engine incarnation that produced it (round-46):
/// each recreation attempt takes a fresh sequence number, its notify
/// callback stamps that number on every event, and the run loop
/// discards events whose tag is not the active engine's — stale
/// events queued by a dead engine during/after its `Shutdown` (or
/// during the recreation attempt itself, before the fresh engine's
/// `SetSource`) can no longer be misread as the fresh engine's.
type EngineEvent = (u64, u32, usize, u32);

#[windows_core::implement(IMFMediaEngineNotify)]
struct EngineNotify {
    events: Mutex<Sender<EngineEvent>>,
    /// Generation of the engine incarnation this callback belongs
    /// to, captured at creation: events from a shut-down engine keep
    /// its (superseded) generation even if they arrive late.
    generation: u64,
}

impl IMFMediaEngineNotify_Impl for EngineNotify_Impl {
    fn EventNotify(&self, event: u32, param1: usize, param2: u32) -> windows::core::Result<()> {
        let _ = self
            .events
            .lock()
            .send((self.generation, event, param1, param2));
        Ok(())
    }
}

/// Balances `CoInitializeEx` on drop.
struct ComGuard;

impl Drop for ComGuard {
    fn drop(&mut self) {
        // SAFETY: paired with a successful `CoInitializeEx` on this thread.
        unsafe { CoUninitialize() };
    }
}

/// Balances `MFStartup` on drop.
struct MfGuard;

impl Drop for MfGuard {
    fn drop(&mut self) {
        // SAFETY: paired with a successful `MFStartup` on this thread.
        let _ = unsafe { MFShutdown() };
    }
}

/// COM + Media Foundation guards. Field declaration order is drop order in
/// Rust, so `mf` is declared first: `MFShutdown` must run before
/// `CoUninitialize` (a `(ComGuard, MfGuard)` tuple would drop COM first).
struct MediaFoundationGuards {
    _mf: MfGuard,
    _com: ComGuard,
}

/// Starts COM (MTA) and Media Foundation on the current thread.
fn start_media_foundation() -> Result<MediaFoundationGuards> {
    // SAFETY: plain COM/MF initialization calls; the guards undo them in reverse order.
    unsafe {
        CoInitializeEx(None, COINIT_MULTITHREADED)
            .ok()
            .context("CoInitializeEx")?;
        let com = ComGuard;
        MFStartup(MF_VERSION, MFSTARTUP_FULL).context("MFStartup")?;
        Ok(MediaFoundationGuards {
            _mf: MfGuard,
            _com: com,
        })
    }
}

fn video_thread(
    path: PathBuf,
    shared: Arc<Shared>,
    commands: Receiver<Command>,
    ready: SyncSender<Result<()>>,
) {
    // Declared first so they drop last, after the engine shut down.
    let _guards = match start_media_foundation() {
        Ok(guards) => guards,
        Err(err) => {
            let _ = ready.send(Err(err));
            return;
        }
    };
    let (events_tx, events_rx) = mpsc::channel();
    // SAFETY: COM and Media Foundation are initialized on this thread for the engine's lifetime.
    let engine = match unsafe { Engine::create(&path, events_tx) } {
        Ok(engine) => engine,
        Err(err) => {
            let _ = ready.send(Err(err));
            return;
        }
    };
    let _ = ready.send(Ok(()));
    engine.run(&path, &shared, &commands, &events_rx);
}

struct RenderTargets {
    width: u32,
    height: u32,
    target: ID3D11Texture2D,
    staging: ID3D11Texture2D,
}

struct Engine {
    engine: IMFMediaEngine,
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    manager: IMFDXGIDeviceManager,
    /// DXGI device-manager reset token handed to `MFCreateDXGIDeviceManager`
    /// at creation. Kept (instead of dropped after the initial
    /// `ResetDevice`) so a `RESOURCELOST` recreation can `ResetDevice` the
    /// same manager onto a fresh D3D11 device with the original token.
    reset_token: u32,
    /// Clone of the event channel sender given to the notify callback, so
    /// a recreated engine's callback reports into the same channel the run
    /// loop is draining.
    events: Sender<EngineEvent>,
    /// Generation of the currently active engine incarnation: events
    /// tagged with any other generation are stale (from a shut-down
    /// or failed-recreation engine) and discarded by the run loop.
    generation: u64,
    /// Sequence counter for recreation attempts (round-46): each
    /// attempt takes the next value as its generation, whether it
    /// succeeds or fails, so a failed attempt's late events can
    /// never collide with a later attempt's generation. Only a
    /// successful attempt's generation becomes `generation`.
    next_generation: u64,
    targets: Option<RenderTargets>,
    /// A format-change (or frame tick) reported a video stream whose
    /// native size could not yet be read (zero/failed query). While set,
    /// the run loop re-queries the size on subsequent frames/iterations
    /// until it is nonzero, instead of latching `Failed` forever on the
    /// first failed query (which no later event may ever revisit).
    video_size_pending: bool,
}

/// Creates a D3D11 device suitable for the media engine (video decode + BGRA render targets).
///
/// # Safety
/// COM must be initialized on the calling thread.
unsafe fn create_device() -> Result<(ID3D11Device, ID3D11DeviceContext)> {
    let attempts: [(D3D_DRIVER_TYPE, D3D11_CREATE_DEVICE_FLAG); 3] = [
        (
            D3D_DRIVER_TYPE_HARDWARE,
            D3D11_CREATE_DEVICE_VIDEO_SUPPORT | D3D11_CREATE_DEVICE_BGRA_SUPPORT,
        ),
        (
            D3D_DRIVER_TYPE_WARP,
            D3D11_CREATE_DEVICE_VIDEO_SUPPORT | D3D11_CREATE_DEVICE_BGRA_SUPPORT,
        ),
        (D3D_DRIVER_TYPE_WARP, D3D11_CREATE_DEVICE_BGRA_SUPPORT),
    ];
    let mut last_err = None;
    for (driver, flags) in attempts {
        let mut device = None;
        let mut context = None;
        match D3D11CreateDevice(
            None,
            driver,
            HMODULE::default(),
            flags,
            None,
            D3D11_SDK_VERSION,
            Some(&mut device),
            None,
            Some(&mut context),
        ) {
            Ok(()) => {
                if let (Some(device), Some(context)) = (device, context) {
                    return Ok((device, context));
                }
            }
            Err(err) => last_err = Some(err),
        }
    }
    Err(match last_err {
        Some(err) => anyhow!(err).context("D3D11CreateDevice"),
        None => anyhow!("D3D11CreateDevice returned no device"),
    })
}

impl Engine {
    /// # Safety
    /// COM and Media Foundation must be initialized on the calling thread, and every method of
    /// the returned engine must be called from that thread.
    unsafe fn create(path: &Path, events: Sender<EngineEvent>) -> Result<Self> {
        let (device, context) = create_device()?;
        // The engine uses the device from Media Foundation worker threads.
        // Returns the previous protection state, not an error.
        let _ = device
            .cast::<ID3D11Multithread>()
            .context("ID3D11Multithread")?
            .SetMultithreadProtected(true);

        let mut reset_token = 0u32;
        let mut manager: Option<IMFDXGIDeviceManager> = None;
        MFCreateDXGIDeviceManager(&mut reset_token, &mut manager)
            .context("MFCreateDXGIDeviceManager")?;
        let manager = manager.ok_or_else(|| anyhow!("MFCreateDXGIDeviceManager returned null"))?;
        manager
            .ResetDevice(&device, reset_token)
            .context("IMFDXGIDeviceManager::ResetDevice")?;

        let notify: IMFMediaEngineNotify = EngineNotify {
            events: Mutex::new(events.clone()),
            generation: 0,
        }
        .into();
        let mut attributes: Option<IMFAttributes> = None;
        MFCreateAttributes(&mut attributes, 3).context("MFCreateAttributes")?;
        let attributes = attributes.ok_or_else(|| anyhow!("MFCreateAttributes returned null"))?;
        attributes.SetUnknown(&MF_MEDIA_ENGINE_CALLBACK, &notify)?;
        attributes.SetUnknown(&MF_MEDIA_ENGINE_DXGI_MANAGER, &manager)?;
        attributes.SetUINT32(
            &MF_MEDIA_ENGINE_VIDEO_OUTPUT_FORMAT,
            DXGI_FORMAT_B8G8R8A8_UNORM.0 as u32,
        )?;

        let factory: IMFMediaEngineClassFactory =
            CoCreateInstance(&CLSID_MFMediaEngineClassFactory, None, CLSCTX_INPROC_SERVER)
                .context("CoCreateInstance(MFMediaEngineClassFactory)")?;
        let engine = factory
            .CreateInstance(0, &attributes)
            .context("IMFMediaEngineClassFactory::CreateInstance")?;

        let configure = || -> windows::core::Result<()> {
            engine.SetAutoPlay(false)?;
            engine.SetLoop(true)?;
            // Muted until the host makes this monitor the scene's sound owner.
            engine.SetMuted(true)?;
            engine.SetSource(&wide_path_bstr(path))
        };
        if let Err(err) = configure() {
            let _ = engine.Shutdown();
            return Err(anyhow!(err).context("configure media engine"));
        }
        Ok(Self {
            engine,
            device,
            context,
            manager,
            reset_token,
            events,
            generation: 0,
            next_generation: 1,
            targets: None,
            video_size_pending: false,
        })
    }

    /// Recreates the D3D11 device and media engine after
    /// `MF_MEDIA_ENGINE_EVENT_RESOURCELOST` (the GPU device was lost, e.g.
    /// a driver TDR reset): the old device/engine are dead, so the run
    /// loop's frame transfers would only fail until the strike latch froze
    /// the last frame forever. Creates a fresh device, resets the existing
    /// DXGI device manager onto it with the original reset token kept from
    /// creation, and builds a fresh engine (looping, autoplay off — the
    /// caller reapplies mute/volume/rate and resumes playback). The new
    /// engine starts muted at rate 1 like [`Engine::create`].
    ///
    /// # Safety
    /// COM and Media Foundation must be initialized on the calling thread,
    /// and every method of the returned engine must be called from that
    /// thread (same contract as [`Engine::create`]).
    unsafe fn recreate_after_resource_lost(
        &mut self,
        path: &Path,
        events: &Receiver<EngineEvent>,
    ) -> Result<()> {
        // Generation-tagged recreation (round-46): this attempt takes
        // the next sequence number as its generation up front, win or
        // fail. The fresh engine's notify callback stamps its events
        // with it, and only a successful attempt promotes it to the
        // active `generation` the run loop accepts — so stale events
        // from the dead (or a failed-attempt) engine are discarded by
        // tag whenever they arrive, including after `SetSource`.
        let attempt_generation = self.next_generation;
        self.next_generation = self.next_generation.wrapping_add(1);
        // Release the dead engine (and its callback/device references)
        // before replacing the device it was bound to.
        let _ = self.engine.Shutdown();
        // Post-shutdown drain (round-45): events the dead engine
        // queued *during/after* `Shutdown` (its worker threads racing
        // the shutdown) are stale like the pre-recreation snapshot,
        // but the caller's pre-recreation drain ran before this
        // `Shutdown`, so it cannot see them. Discard them here — after
        // `Shutdown`, before the fresh engine exists (its events
        // cannot have been queued yet: `SetSource` has not run), so
        // no fresh-engine RESOURCELOST/ERROR/Ready is lost.
        let mut post_shutdown_events: usize = 0;
        while events.try_recv().is_ok() {
            post_shutdown_events += 1;
        }
        if post_shutdown_events > 0 {
            tracing::debug!(
                "embedded video {} discarding {post_shutdown_events} \
                 post-shutdown engine event(s) from the lost device",
                path.display()
            );
        }
        self.targets = None;
        let (device, context) = create_device()?;
        let _ = device
            .cast::<ID3D11Multithread>()
            .context("ID3D11Multithread")?
            .SetMultithreadProtected(true);
        self.manager
            .ResetDevice(&device, self.reset_token)
            .context("IMFDXGIDeviceManager::ResetDevice after RESOURCELOST")?;

        let notify: IMFMediaEngineNotify = EngineNotify {
            events: Mutex::new(self.events.clone()),
            generation: attempt_generation,
        }
        .into();
        let mut attributes: Option<IMFAttributes> = None;
        MFCreateAttributes(&mut attributes, 3).context("MFCreateAttributes")?;
        let attributes = attributes.ok_or_else(|| anyhow!("MFCreateAttributes returned null"))?;
        attributes.SetUnknown(&MF_MEDIA_ENGINE_CALLBACK, &notify)?;
        attributes.SetUnknown(&MF_MEDIA_ENGINE_DXGI_MANAGER, &self.manager)?;
        attributes.SetUINT32(
            &MF_MEDIA_ENGINE_VIDEO_OUTPUT_FORMAT,
            DXGI_FORMAT_B8G8R8A8_UNORM.0 as u32,
        )?;

        let factory: IMFMediaEngineClassFactory =
            CoCreateInstance(&CLSID_MFMediaEngineClassFactory, None, CLSCTX_INPROC_SERVER)
                .context("CoCreateInstance(MFMediaEngineClassFactory)")?;
        let engine = factory
            .CreateInstance(0, &attributes)
            .context("IMFMediaEngineClassFactory::CreateInstance")?;

        let configure = || -> windows::core::Result<()> {
            engine.SetAutoPlay(false)?;
            engine.SetLoop(true)?;
            engine.SetMuted(true)?;
            // Drain again right before `SetSource` (round-46): events
            // queued since the post-shutdown drain — from the dead
            // engine's worker threads racing through the device
            // recreation above — are all pre-source and stale; no
            // fresh-engine event can be lost here because the fresh
            // source has not been set yet. Events arriving after this
            // drain from the dead/failed engines carry a superseded
            // generation tag and are discarded by the run loop.
            let mut pre_source_events: usize = 0;
            while events.try_recv().is_ok() {
                pre_source_events += 1;
            }
            if pre_source_events > 0 {
                tracing::debug!(
                    "embedded video {} discarding {pre_source_events} \
                     pre-source engine event(s) from before SetSource on \
                     the recreated engine",
                    path.display()
                );
            }
            engine.SetSource(&wide_path_bstr(path))
        };
        if let Err(err) = configure() {
            let _ = engine.Shutdown();
            return Err(anyhow!(err).context("configure recreated media engine"));
        }
        // Only a successful recreation promotes this attempt's
        // generation to the active one (see above).
        self.generation = attempt_generation;
        self.engine = engine;
        self.device = device;
        self.context = context;
        self.targets = None;
        self.video_size_pending = false;
        Ok(())
    }

    fn run(
        mut self,
        path: &Path,
        shared: &Shared,
        commands: &Receiver<Command>,
        events: &Receiver<EngineEvent>,
    ) {
        let mut paused = true;
        let mut delivered = false;
        let mut failed = false;
        let mut frame_errors: u32 = 0;
        let mut backoff_until: Option<Instant> = None;
        // Last mute/volume applied to the engine (created muted at the
        // default volume in `Engine::create`): reapplied to a recreated
        // engine after RESOURCELOST so recovery preserves the mix.
        let mut muted = true;
        let mut volume = 1.0f32;
        // Last rate requested via a `Rate` command (like mute/volume
        // above): reapplied to a recreated engine, including a rate
        // requested while a `RESOURCELOST` recreation was retrying
        // (its `apply` against the dead engine could not take effect).
        let mut requested_rate = 1.0f32;
        // `RESOURCELOST` recreation retry state: the old engine is shut
        // down as soon as recreation is first attempted, so a failed
        // recreation must not latch `Failed` — a transient TDR often
        // clears within a few retries. While pending, the loop wakes at
        // `resource_lost_retry_at` and retries with backoff instead
        // (a further `RESOURCELOST` from the dead engine does not
        // shorten the backoff — see the reset guard at the event drain).
        let mut resource_lost_pending = false;
        let mut resource_lost_attempts: u32 = 0;
        let mut resource_lost_retry_at: Option<Instant> = None;
        let mut back: Vec<u8> = Vec::new();
        loop {
            let timeout = if resource_lost_pending {
                match resource_lost_retry_at {
                    Some(until) => until
                        .saturating_duration_since(Instant::now())
                        .max(PLAYING_POLL),
                    None => PLAYING_POLL,
                }
            } else if failed || (paused && delivered) {
                IDLE_POLL
            } else if let Some(until) = backoff_until {
                until
                    .saturating_duration_since(Instant::now())
                    .max(PLAYING_POLL)
            } else {
                PLAYING_POLL
            };
            let mut next = match commands.recv_timeout(timeout) {
                Ok(cmd) => Some(cmd),
                Err(RecvTimeoutError::Timeout) => None,
                Err(RecvTimeoutError::Disconnected) => break,
            };
            while let Some(cmd) = next {
                match &cmd {
                    Command::Muted(m) => muted = *m,
                    Command::Volume(v) => volume = *v,
                    Command::Rate(r) => requested_rate = *r,
                    _ => {}
                }
                if !self.apply(cmd, &mut paused, shared) {
                    return;
                }
                next = commands.try_recv().ok();
            }

            while let Ok((generation, event, param1, param2)) = events.try_recv() {
                // Generation filter (round-46): an event not tagged
                // with the active engine's generation came from a
                // shut-down or failed-recreation engine (queued
                // during/after its shutdown, or during a recreation
                // attempt) and must not be read as the fresh engine's
                // — in particular a stale RESOURCELOST/ERROR must not
                // retrigger recreation or fail the new engine. This
                // also covers events the pre-recreation snapshot and
                // the pre-`SetSource` drain cannot see because they
                // were queued before those drains ran but delivered
                // to the channel after them (tagged, so discarded
                // whenever they surface).
                if generation != self.generation {
                    continue;
                }
                if event == MF_MEDIA_ENGINE_EVENT_RESOURCELOST.0 as u32 {
                    // The D3D11 device behind the engine is dead (GPU TDR):
                    // frame transfers would fail until the strike latch
                    // froze the last frame for the decoder's lifetime.
                    // Mark recreation pending and attempt it just below
                    // (after this drain): a failed recreation does NOT
                    // latch `Failed` — the old engine is already shut
                    // down by the attempt, so the loop keeps retrying
                    // recreation with backoff on subsequent ticks until
                    // it succeeds, instead of freezing forever on a
                    // transient TDR. Stop draining here: events still
                    // queued are from the dead engine.
                    //
                    // The retry-state reset runs only on the transition
                    // into pending (round-54): a further RESOURCELOST
                    // from the dead engine while a recreation is already
                    // pending/retrying is a stale event for this purpose
                    // — resetting `resource_lost_attempts`/`retry_at`
                    // there defeated the exponential backoff (a dead
                    // engine spamming tick-events kept every retry due
                    // immediately at attempt 1's delay). Already-pending
                    // retries keep their backoff schedule.
                    if !resource_lost_pending {
                        resource_lost_pending = true;
                        resource_lost_attempts = 0;
                        resource_lost_retry_at = Some(Instant::now());
                    }
                    break;
                }
                if resource_lost_pending {
                    // Stale event from the dead engine while recreation is
                    // pending/retrying (see above): only a fresh
                    // RESOURCELOST (handled first) matters; anything else
                    // would query the shut-down engine and overwrite the
                    // retrying status.
                    continue;
                }
                if let Some(status) = self.status_for_event(event, param1, param2) {
                    if let WinVideoStatus::Failed(reason) = &status {
                        if !failed {
                            tracing::warn!(
                                "embedded video {} stays on its placeholder: {reason}",
                                path.display()
                            );
                        }
                        failed = true;
                    } else if matches!(status, WinVideoStatus::Ready { .. }) {
                        // A later Ready clears the Failed latch (and frame-error
                        // backoff): the failure was transient (e.g. a format
                        // change mid-load), not terminal.
                        failed = false;
                        frame_errors = 0;
                        backoff_until = None;
                    }
                    *shared.status.lock() = status;
                }
            }
            // `RESOURCELOST` recreation attempt: due immediately on the
            // event above, and again on each tick once the backoff
            // expires after a failure. Success recreates device+engine
            // (manager reset onto the new device with the kept token),
            // resets the strike latch/backoff, and reapplies
            // mute/volume/rate before resuming. Failure schedules the
            // next attempt with backoff and reports `Failed` (retrying)
            // — never a terminal latch, since the old engine is already
            // shut down and a transient TDR clears on a later attempt.
            if resource_lost_pending
                && resource_lost_retry_at.is_some_and(|until| Instant::now() >= until)
            {
                // Snapshot the pre-recreation event queue (round-37):
                // drain (counting) every event queued *now* — all of
                // them were produced by the dead engine (the fresh one
                // does not exist yet) and are stale. Events arriving
                // after this snapshot, including fresh-engine events
                // queued between its `SetSource` and the recreation
                // returning, stay queued for the next loop iteration:
                // a fresh RESOURCELOST/ERROR there must retrigger
                // recreation / fail the new engine, not be discarded
                // by an unconditional post-recreation drain of the
                // untagged channel. The count is kept for tracing so
                // the snapshot itself is observable. The recreation
                // drains once more after its internal `Shutdown`
                // (round-45), catching events queued during shutdown
                // — still before the fresh engine can queue any.
                let mut pre_recreation_events: usize = 0;
                while events.try_recv().is_ok() {
                    pre_recreation_events += 1;
                }
                if pre_recreation_events > 0 {
                    tracing::debug!(
                        "embedded video {} discarding {pre_recreation_events} \
                         pre-recreation engine event(s) from the lost device",
                        path.display()
                    );
                }
                // The engine being replaced ran at whatever rate was last
                // applied; a fresh engine starts at the default 1.0 (see
                // `recreate_after_resource_lost`). Reset `applied_rate`
                // to that default at recreation start: a rate requested
                // during the outage applied against the dead engine and
                // failed, leaving the stale pre-loss rate reported by
                // `rate()` — and a requested 1.0 then matched the stale
                // comparison below, skipping the reapply entirely.
                *shared.applied_rate.lock() = 1.0;
                // SAFETY: engine recreation on its own thread.
                match unsafe { self.recreate_after_resource_lost(path, events) } {
                    Ok(()) => {
                        // Pre-recreation events were drained at the
                        // snapshot above (round-37), again inside the
                        // recreation post-`Shutdown` (round-45) and
                        // right before `SetSource` (round-46), and
                        // generation-tagged (round-46): nothing is
                        // drained here. Events queued by the fresh
                        // engine between its `SetSource` (inside the
                        // recreation) and now stay queued and process
                        // normally next iteration — a fresh
                        // RESOURCELOST re-triggers recreation instead
                        // of being discarded as if it were stale, and a
                        // fresh ERROR/Ready describes the new engine,
                        // while any stale-generation event queued in
                        // the same window is filtered by tag above.
                        resource_lost_pending = false;
                        resource_lost_attempts = 0;
                        resource_lost_retry_at = None;
                        failed = false;
                        frame_errors = 0;
                        backoff_until = None;
                        // The fresh engine must re-report its size
                        // (metadata event, or the size re-query pending
                        // path) before it can be `Ready` again.
                        self.video_size_pending = true;
                        *shared.status.lock() = WinVideoStatus::Loading;
                        let _ = self.apply(Command::Muted(muted), &mut paused, shared);
                        let _ = self.apply(Command::Volume(volume), &mut paused, shared);
                        // Reapply only a rate the fresh engine is not
                        // already at: `applied_rate` was reset to the
                        // fresh-engine default (1.0) at recreation start,
                        // so this comparison forces the reapply whenever
                        // the requested rate differs from the default.
                        let applied_rate = *shared.applied_rate.lock();
                        if requested_rate != applied_rate {
                            let _ = self.apply(Command::Rate(requested_rate), &mut paused, shared);
                        }
                        if !paused {
                            // SAFETY: engine call on its own thread.
                            if let Err(err) = unsafe { self.engine.Play() } {
                                tracing::debug!(
                                    "resuming recreated media engine for {}: {err}",
                                    path.display()
                                );
                            }
                        }
                        tracing::warn!(
                            "embedded video {} lost its D3D11 device \
                             (MF_MEDIA_ENGINE_EVENT_RESOURCELOST); recreated \
                             device and media engine",
                            path.display()
                        );
                    }
                    Err(err) => {
                        resource_lost_attempts = resource_lost_attempts.saturating_add(1);
                        let delay = resource_lost_retry_delay(resource_lost_attempts);
                        resource_lost_retry_at = Some(Instant::now() + delay);
                        if resource_lost_attempts == 1 {
                            tracing::warn!(
                                "embedded video {} stays on its placeholder: \
                                 D3D11 device lost and recreation failed: \
                                 {err:#}; retrying recreation in {delay:?}",
                                path.display()
                            );
                        } else {
                            tracing::debug!(
                                "embedded video {} recreation attempt {} failed: \
                                 {err:#}; retrying in {delay:?}",
                                path.display(),
                                resource_lost_attempts
                            );
                        }
                        failed = true;
                        self.video_size_pending = false;
                        *shared.status.lock() = WinVideoStatus::Failed(format!(
                            "D3D11 device lost (RESOURCELOST) and media engine \
                             recreation failed: {err:#}; retrying"
                        ));
                    }
                }
            }
            if resource_lost_pending {
                // Recreation pending (backing off or just failed): the
                // engine is dead, so no size query/frame transfer this
                // tick — wake at the retry time and try again.
                continue;
            }
            // Size re-query path: a format change whose size query came
            // back zero/failed set `video_size_pending` (no later event
            // may revisit it). Retry the size query here, on subsequent
            // iterations/frames, until it is nonzero: success clears the
            // Failed latch/backoff and reports Ready (like a Ready event
            // above); still-zero while Failed keeps retrying on the idle
            // poll instead of latching Failed forever.
            if self.video_size_pending {
                if let Some(status) = self.ready_status_if_sized() {
                    self.video_size_pending = false;
                    failed = false;
                    frame_errors = 0;
                    backoff_until = None;
                    *shared.status.lock() = status;
                } else if failed {
                    continue;
                }
            }
            if failed {
                continue;
            }
            if backoff_until.is_some_and(|until| Instant::now() < until) {
                continue;
            }

            // SAFETY: the engine and device live on this thread (see `Engine::create`).
            match unsafe { self.next_frame(&mut back) } {
                Ok(Some((width, height))) => {
                    frame_errors = 0;
                    backoff_until = None;
                    let mut slot = shared.slot.lock();
                    std::mem::swap(&mut slot.data, &mut back);
                    slot.width = width;
                    slot.height = height;
                    slot.fresh = true;
                    delivered = true;
                }
                // No new frame (`S_FALSE` tick): neither success nor failure for
                // backoff purposes — leave the error streak/backoff untouched.
                Ok(None) => {}
                Err(err) => {
                    frame_errors += 1;
                    if frame_errors >= MAX_FRAME_ERRORS {
                        if !failed {
                            tracing::warn!(
                                "embedded video {} stays on its placeholder: video frame \
                                 transfer failed {frame_errors}x in a row: {err}",
                                path.display()
                            );
                            *shared.status.lock() = WinVideoStatus::Failed(format!(
                                "video frame transfer failed repeatedly: {err}"
                            ));
                        }
                        failed = true;
                        backoff_until = None;
                    } else {
                        // Exponential backoff (25ms .. 400ms) instead of spinning
                        // at poll rate on a persistent error.
                        let shift = (frame_errors - 1).min(4);
                        backoff_until =
                            Some(Instant::now() + Duration::from_millis(25u64 << shift));
                        tracing::debug!("video frame transfer for {}: {err}", path.display());
                    }
                }
            }
        }
    }

    /// Applies one command. Returns `false` on [`Command::Shutdown`].
    fn apply(&mut self, cmd: Command, paused: &mut bool, shared: &Shared) -> bool {
        // SAFETY: engine methods called on its own thread.
        let result = unsafe {
            match cmd {
                Command::Play => {
                    *paused = false;
                    self.engine.Play()
                }
                Command::Pause => {
                    *paused = true;
                    self.engine.Pause()
                }
                Command::Rate(rate) => {
                    match self.engine.SetPlaybackRate(f64::from(rate)) {
                        Err(err) => Err(err),
                        Ok(()) => {
                            // Set the default rate too, so the rate
                            // survives the engine's internal restart at
                            // each loop. Retried boundedly: a transient
                            // failure must not silently lose the rate at
                            // the next loop restart, and a persistent one
                            // is propagated (warned here, returned to the
                            // generic handler) with the previously applied
                            // default left reported by `rate()`.
                            let mut default_result =
                                self.engine.SetDefaultPlaybackRate(f64::from(rate));
                            let mut attempt = 1;
                            while default_result.is_err() && attempt < 3 {
                                std::thread::sleep(Duration::from_millis(10));
                                attempt += 1;
                                default_result =
                                    self.engine.SetDefaultPlaybackRate(f64::from(rate));
                            }
                            match default_result {
                                Ok(()) => {
                                    *shared.applied_rate.lock() = rate;
                                    Ok(())
                                }
                                Err(err) => {
                                    tracing::warn!(
                                        "media engine default playback rate {rate} \
                                         failed after {attempt} attempt(s) ({err}); \
                                         applied default rate remains {} and the \
                                         requested rate will not survive the next loop",
                                        *shared.applied_rate.lock()
                                    );
                                    Err(err)
                                }
                            }
                        }
                    }
                }
                Command::Volume(volume) => self.engine.SetVolume(f64::from(volume)),
                Command::Muted(muted) => self.engine.SetMuted(muted),
                Command::Shutdown => return false,
            }
        };
        if let Err(err) = result {
            tracing::debug!("media engine command failed: {err}");
        }
        true
    }

    /// `Ready` when the engine currently reports a video stream with a
    /// nonzero native size, else `None` (no video yet, or the size query
    /// failed / reported zero — a transient the caller retries).
    fn ready_status_if_sized(&self) -> Option<WinVideoStatus> {
        // SAFETY: engine queries on its own thread.
        unsafe {
            if !self.engine.HasVideo().as_bool() {
                return None;
            }
            let (mut width, mut height) = (0u32, 0u32);
            if self
                .engine
                .GetNativeVideoSize(Some(&mut width), Some(&mut height))
                .is_err()
                || width == 0
                || height == 0
            {
                return None;
            }
            Some(WinVideoStatus::Ready {
                width,
                height,
                has_audio: self.engine.HasAudio().as_bool(),
            })
        }
    }

    fn status_for_event(
        &mut self,
        event: u32,
        param1: usize,
        param2: u32,
    ) -> Option<WinVideoStatus> {
        if event == MF_MEDIA_ENGINE_EVENT_RESOURCELOST.0 as u32 {
            // Handled by the run loop (device/engine recreation), never as
            // a status: the dead device would otherwise fall through here
            // and freeze the last frame behind the strike latch forever.
            return None;
        }
        if event == MF_MEDIA_ENGINE_EVENT_ERROR.0 as u32 {
            // Terminal engine error: no size re-query may resurrect it.
            self.video_size_pending = false;
            let hr = HRESULT(param2 as i32);
            return Some(WinVideoStatus::Failed(format!(
                "Media Foundation error {} ({}, hr {:#010x}); HEVC/VP9 clips need the matching \
                 Microsoft Store video extension",
                media_engine_error_name(param1),
                hr.message(),
                param2
            )));
        }
        let is_loaded_metadata = event == MF_MEDIA_ENGINE_EVENT_LOADEDMETADATA.0 as u32;
        let is_format_change = event == MF_MEDIA_ENGINE_EVENT_FORMATCHANGE.0 as u32;
        if is_loaded_metadata || is_format_change {
            // SAFETY: engine queries on its own thread.
            unsafe {
                if !self.engine.HasVideo().as_bool() {
                    // Loaded metadata with no video stream is terminal. A format
                    // change reporting no video (audio-only switch mid-stream, or
                    // a transient state before the video format settles) is not:
                    // stay in the current state, mark the size pending so the
                    // run loop re-queries it on subsequent frames until a
                    // video stream with a nonzero size appears.
                    if is_loaded_metadata {
                        self.video_size_pending = false;
                        return Some(WinVideoStatus::Failed(
                            "no decodable video stream".to_string(),
                        ));
                    }
                    self.video_size_pending = true;
                    return None;
                }
            }
            // A failed/zero size query is not Ready and must not latch:
            // stay in the current state and mark the size pending so the
            // run loop re-queries on subsequent frames until nonzero,
            // instead of reporting a bogus 0x0 frame or waiting forever
            // for a later format-change event that may never come.
            if let Some(ready) = self.ready_status_if_sized() {
                self.video_size_pending = false;
                return Some(ready);
            }
            self.video_size_pending = true;
            return None;
        }
        None
    }

    /// Transfers the next presentation frame, if the engine has one, into `out` (tightly packed
    /// BGRA). Returns its size.
    ///
    /// # Safety
    /// Must run on the engine's thread.
    unsafe fn next_frame(&mut self, out: &mut Vec<u8>) -> Result<Option<(u32, u32)>> {
        let mut pts = 0i64;
        // Raw vtable call: the safe wrapper maps `S_FALSE` ("no new frame") to `Ok` as well.
        let hr = (Interface::vtable(&self.engine).OnVideoStreamTick)(
            Interface::as_raw(&self.engine),
            &mut pts,
        );
        if hr != S_OK {
            // `S_FALSE` is the documented "no new frame" tick. Any other
            // HRESULT is a real failure and must count toward the caller's
            // backoff/Failed latch instead of looking like an idle tick.
            if hr == S_FALSE {
                return Ok(None);
            }
            return Err(anyhow::Error::from(windows::core::Error::from_hresult(hr)))
                .context("OnVideoStreamTick");
        }
        let (mut width, mut height) = (0u32, 0u32);
        let size_query = self
            .engine
            .GetNativeVideoSize(Some(&mut width), Some(&mut height));
        if size_query.is_err() || width == 0 || height == 0 {
            // Failed/zero size on a frame tick: mark the size pending so
            // the run loop re-queries it on subsequent iterations until
            // nonzero (see `video_size_pending`) instead of this error
            // streak latching Failed forever once it hits the cap.
            self.video_size_pending = true;
        }
        size_query?;
        if width == 0 || height == 0 {
            // A tick that produced a frame but reports a zero native size is
            // a transfer failure, not an idle tick: count it toward the
            // caller's error streak/backoff/Failed latch instead of returning
            // `Ok(None)` (which left the streak untouched and spun forever).
            bail!("GetNativeVideoSize reported {width}x{height} after a video tick");
        }
        let (target, staging) = {
            let targets = self.ensure_targets(width, height)?;
            (targets.target.clone(), targets.staging.clone())
        };
        let rect = RECT {
            left: 0,
            top: 0,
            right: width as i32,
            bottom: height as i32,
        };
        let border = MFARGB {
            rgbBlue: 0,
            rgbGreen: 0,
            rgbRed: 0,
            rgbAlpha: 255,
        };
        self.engine
            .TransferVideoFrame(&target, None, &rect, Some(&border))
            .context("TransferVideoFrame")?;
        self.context.CopyResource(&staging, &target);
        let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
        self.context
            .Map(&staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
            .context("Map staging texture")?;
        let pitch = mapped.RowPitch as usize;
        let row = width as usize * 4;
        let copied = if mapped.pData.is_null() || pitch < row {
            false
        } else {
            let len = pitch * (height as usize - 1) + row;
            let src = std::slice::from_raw_parts(mapped.pData as *const u8, len);
            copy_rows_opaque(out, src, width as usize, height as usize, pitch)
        };
        self.context.Unmap(&staging, 0);
        if copied {
            Ok(Some((width, height)))
        } else {
            // Null/short staging data (null `pData`, pitch < row, truncated
            // copy) is a failed frame transfer: erroring here feeds the
            // caller's backoff/latch, whereas `Ok(None)` bypassed it forever.
            bail!("staging texture copy failed for {width}x{height} frame (pitch {pitch})")
        }
    }

    /// (Re)creates the render target and staging textures for `width x height`.
    unsafe fn ensure_targets(&mut self, width: u32, height: u32) -> Result<&RenderTargets> {
        let stale = !matches!(&self.targets, Some(t) if t.width == width && t.height == height);
        if stale {
            let mut desc = D3D11_TEXTURE2D_DESC {
                Width: width,
                Height: height,
                MipLevels: 1,
                ArraySize: 1,
                Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                SampleDesc: DXGI_SAMPLE_DESC {
                    Count: 1,
                    Quality: 0,
                },
                Usage: D3D11_USAGE_DEFAULT,
                BindFlags: D3D11_BIND_RENDER_TARGET.0 as u32,
                CPUAccessFlags: 0,
                MiscFlags: 0,
            };
            let mut target = None;
            self.device
                .CreateTexture2D(&desc, None, Some(&mut target))
                .context("create video render target")?;
            desc.Usage = D3D11_USAGE_STAGING;
            desc.BindFlags = 0;
            desc.CPUAccessFlags = D3D11_CPU_ACCESS_READ.0 as u32;
            let mut staging = None;
            self.device
                .CreateTexture2D(&desc, None, Some(&mut staging))
                .context("create video staging texture")?;
            self.targets = Some(RenderTargets {
                width,
                height,
                target: target.ok_or_else(|| anyhow!("null render target"))?,
                staging: staging.ok_or_else(|| anyhow!("null staging texture"))?,
            });
        }
        self.targets
            .as_ref()
            .ok_or_else(|| anyhow!("video render targets missing"))
    }
}

impl Drop for Engine {
    fn drop(&mut self) {
        // SAFETY: on the engine's thread; `Shutdown` releases the callback and the device.
        let _ = unsafe { self.engine.Shutdown() };
    }
}

/// `MF_MEDIA_ENGINE_ERR` names.
fn media_engine_error_name(code: usize) -> &'static str {
    match code {
        1 => "MF_MEDIA_ENGINE_ERR_ABORTED",
        2 => "MF_MEDIA_ENGINE_ERR_NETWORK",
        3 => "MF_MEDIA_ENGINE_ERR_DECODE",
        4 => "MF_MEDIA_ENGINE_ERR_SRC_NOT_SUPPORTED",
        5 => "MF_MEDIA_ENGINE_ERR_ENCRYPTED",
        _ => "MF_MEDIA_ENGINE_ERR_UNKNOWN",
    }
}

// ---------------------------------------------------------------------------------------------
// Test clip writer
// ---------------------------------------------------------------------------------------------

/// Encodes a small H.264 MP4 with Media Foundation's sink writer: the top half is red and the
/// bottom half blue, with a white bar that moves one step per frame. Used by the
/// `win_video_probe` example and the ignored decode test. Fails when the H.264 encoder MFT is
/// unavailable (Windows "N" editions without the Media Feature Pack, Server without the Media
/// Foundation feature).
#[doc(hidden)]
pub fn write_test_clip_h264(path: &Path, width: u32, height: u32, frames: u32) -> Result<()> {
    use windows::Win32::Media::MediaFoundation::{
        MFCreateMediaType, MFCreateMemoryBuffer, MFCreateSample, MFCreateSinkWriterFromURL,
        MFMediaType_Video, MFVideoFormat_H264, MFVideoFormat_RGB32, MFVideoInterlace_Progressive,
        MF_MT_AVG_BITRATE, MF_MT_DEFAULT_STRIDE, MF_MT_FRAME_RATE, MF_MT_FRAME_SIZE,
        MF_MT_INTERLACE_MODE, MF_MT_MAJOR_TYPE, MF_MT_PIXEL_ASPECT_RATIO, MF_MT_SUBTYPE,
    };
    if width == 0 || height == 0 || (width | height) & 1 != 0 {
        bail!("test clip size must be even and non-zero");
    }
    const FPS: u32 = 30;
    const FRAME_DURATION: i64 = 10_000_000 / FPS as i64;
    let size = (u64::from(width) << 32) | u64::from(height);
    let rate = (u64::from(FPS) << 32) | 1;
    let aspect = (1u64 << 32) | 1;
    let stride = width * 4;
    // Wide units direct from the OsStr (see `wide_path_bstr`): a lossy
    // conversion would corrupt unpaired-surrogate filenames.
    let wide: Vec<u16> = {
        use std::os::windows::ffi::OsStrExt;
        path.as_os_str()
            .encode_wide()
            .chain(std::iter::once(0))
            .collect()
    };

    let _guards = start_media_foundation()?;
    // SAFETY: MF is initialized on this thread; every buffer pointer is used within Lock/Unlock.
    unsafe {
        let writer = MFCreateSinkWriterFromURL(PCWSTR(wide.as_ptr()), None, None)
            .context("MFCreateSinkWriterFromURL")?;

        let output = MFCreateMediaType()?;
        output.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
        output.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_H264)?;
        output.SetUINT32(&MF_MT_AVG_BITRATE, 2_000_000)?;
        output.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
        output.SetUINT64(&MF_MT_FRAME_SIZE, size)?;
        output.SetUINT64(&MF_MT_FRAME_RATE, rate)?;
        output.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, aspect)?;
        let stream = writer.AddStream(&output).context("H.264 output stream")?;

        let input = MFCreateMediaType()?;
        input.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
        input.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_RGB32)?;
        input.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
        input.SetUINT64(&MF_MT_FRAME_SIZE, size)?;
        input.SetUINT64(&MF_MT_FRAME_RATE, rate)?;
        input.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, aspect)?;
        // Positive stride: top-down rows.
        input.SetUINT32(&MF_MT_DEFAULT_STRIDE, stride)?;
        writer
            .SetInputMediaType(stream, &input, None)
            .context("RGB32 -> H.264 input type (is the H.264 encoder installed?)")?;
        writer.BeginWriting().context("BeginWriting")?;

        let len = stride * height;
        let (w, h) = (width as usize, height as usize);
        for frame in 0..frames {
            let buffer = MFCreateMemoryBuffer(len)?;
            let mut ptr: *mut u8 = std::ptr::null_mut();
            buffer.Lock(&mut ptr, None, None)?;
            if ptr.is_null() {
                bail!("MFCreateMemoryBuffer lock returned a null pointer");
            }
            let pixels = std::slice::from_raw_parts_mut(ptr, len as usize);
            let bar = (frame as usize * 8) % w;
            for y in 0..h {
                for x in 0..w {
                    let px = &mut pixels[(y * w + x) * 4..][..4];
                    let bgra = if x >= bar && x < bar + 8 {
                        [255, 255, 255, 255]
                    } else if y < h / 2 {
                        [0, 0, 255, 255]
                    } else {
                        [255, 0, 0, 255]
                    };
                    px.copy_from_slice(&bgra);
                }
            }
            buffer.Unlock()?;
            buffer.SetCurrentLength(len)?;
            let sample = MFCreateSample()?;
            sample.AddBuffer(&buffer)?;
            sample.SetSampleTime(i64::from(frame) * FRAME_DURATION)?;
            sample.SetSampleDuration(FRAME_DURATION)?;
            writer.WriteSample(stream, &sample).context("WriteSample")?;
        }
        writer.Finalize().context("Finalize")?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;

    #[test]
    fn rate_and_volume_clamps() {
        assert_eq!(clamp_video_rate(0.01), 0.1);
        assert_eq!(clamp_video_rate(2.0), 2.0);
        assert_eq!(clamp_video_rate(10.0), 2.0);
        assert_eq!(clamp_video_rate(f32::NAN), 1.0);
        assert_eq!(clamp_video_volume(-1.0), 0.0);
        assert_eq!(clamp_video_volume(0.3), 0.3);
        assert_eq!(clamp_video_volume(2.0), 1.0);
        assert_eq!(clamp_video_volume(f32::NAN), 0.0);
    }

    #[test]
    fn row_copy_drops_padding_and_forces_alpha() {
        // 2 px wide, 2 rows, pitch 12: 4 bytes of padding per row, none needed after the last.
        let src = [
            1, 2, 3, 0, 4, 5, 6, 7, 9, 9, 9, 9, //
            10, 11, 12, 13, 14, 15, 16, 0,
        ];
        let mut dst = Vec::new();
        assert!(copy_rows_opaque(&mut dst, &src, 2, 2, 12));
        assert_eq!(
            dst,
            [1, 2, 3, 255, 4, 5, 6, 255, 10, 11, 12, 255, 14, 15, 16, 255]
        );
        assert!(!copy_rows_opaque(&mut dst, &src[..19], 2, 2, 12));
        assert!(!copy_rows_opaque(&mut dst, &src, 2, 2, 7));
        assert!(!copy_rows_opaque(&mut dst, &src, 0, 2, 12));
        assert!(!copy_rows_opaque(&mut dst, &src, 2, 0, 12));
    }

    #[test]
    fn resource_lost_event_has_the_vendored_value() {
        // MF_MEDIA_ENGINE_EVENT_RESOURCELOST is 1012 in the vendored
        // Media Foundation headers: the run loop matches this event to
        // recreate the D3D11 device/engine instead of freezing the last
        // frame behind the transfer-strike latch.
        assert_eq!(MF_MEDIA_ENGINE_EVENT_RESOURCELOST.0, 1012);
    }

    #[test]
    fn open_rejects_missing_files() {
        let missing = std::env::temp_dir().join("truongpaper-win-video-missing-file.mp4");
        let _ = std::fs::remove_file(&missing);
        assert!(WinVideoDecoder::open(&missing).is_err());
        assert!(WinVideoDecoder::open(&std::env::temp_dir()).is_err());
    }

    /// A file Media Foundation cannot parse must fail asynchronously, never crash, and never
    /// produce frames. Hosts without Media Foundation fail in `open` instead, which is also fine.
    ///
    /// Non-vacuous either way (round-42, mirroring the macOS decoder test):
    /// the old `if let Ok(..)` passed silently when `open` failed, so the
    /// `Err` branch now asserts an explicit, non-empty error instead of
    /// skipping every assertion below.
    #[test]
    fn undecodable_file_fails_without_frames() {
        let path =
            std::env::temp_dir().join(format!("truongpaper-win-video-{}.mp4", std::process::id()));
        std::fs::write(&path, b"\0\0\0\x18ftypisom-not-a-real-movie").unwrap();
        let mut decoder = match WinVideoDecoder::open(&path) {
            Ok(decoder) => decoder,
            Err(err) => {
                let message = format!("{err:#}");
                assert!(
                    !message.trim().is_empty(),
                    "open failure must carry an explicit error, got: {err:?}"
                );
                eprintln!("Media Foundation unavailable here: {message}");
                let _ = std::fs::remove_file(&path);
                return;
            }
        };
        {
            assert!(decoder.is_paused());
            decoder.set_rate(5.0);
            // `rate()` reports the default rate applied on the decode
            // thread, so poll briefly for the async command to land.
            let rate_deadline = Instant::now() + Duration::from_secs(5);
            while decoder.rate() != 2.0 && Instant::now() < rate_deadline {
                std::thread::sleep(Duration::from_millis(20));
            }
            assert_eq!(decoder.rate(), 2.0);
            decoder.set_volume(0.5);
            decoder.set_muted(true);
            decoder.play();
            assert!(!decoder.is_paused());
            let deadline = Instant::now() + Duration::from_secs(10);
            while decoder.status() == WinVideoStatus::Loading && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(20));
            }
            assert!(
                matches!(decoder.status(), WinVideoStatus::Failed(_)),
                "status {:?}",
                decoder.status()
            );
            assert!(decoder.copy_latest_bgra_frame().is_none());
            decoder.pause();
            assert!(decoder.is_paused());
        }
        let _ = std::fs::remove_file(&path);
    }

    /// Encodes a 320x240 H.264 clip and decodes 10 frames through the media engine. Ignored by
    /// default because it needs the Media Foundation H.264 encoder and a D3D11 device; run with
    /// `cargo test -p truongpaper-platform -- --ignored win_video`.
    #[test]
    #[ignore]
    fn decodes_generated_h264_clip() {
        let path = std::env::temp_dir().join(format!(
            "truongpaper-win-video-h264-{}.mp4",
            std::process::id()
        ));
        if let Err(err) = write_test_clip_h264(&path, 320, 240, 60) {
            // Encoder failure must fail loudly (round-44), not silently
            // skip: this test is `#[ignore]`d and only runs when invoked
            // manually (`--ignored`), so a host without the Media
            // Foundation H.264 encoder should report a clear failure
            // here instead of a green pass that decoded nothing. The
            // error is asserted non-empty first so an empty/contextless
            // encoder error is itself a failure with context.
            let msg = format!("{err:#}");
            assert!(
                !msg.trim().is_empty(),
                "H.264 test-clip encoder failed with an empty error: {err:?}"
            );
            panic!(
                "cannot encode an H.264 test clip here (Media Foundation \
                 H.264 encoder unavailable or failed): {msg} \
                 — run this ignored test only on a host with the encoder"
            );
        }
        let result = (|| -> Result<()> {
            let mut decoder = WinVideoDecoder::open(&path)?;
            decoder.set_muted(true);
            decoder.play();
            let deadline = Instant::now() + Duration::from_secs(10);
            let mut frames = 0;
            let mut buf = Vec::new();
            while frames < 10 && Instant::now() < deadline {
                if let Some((w, h, stride)) = decoder.copy_latest_bgra_frame_into(&mut buf) {
                    assert_eq!((w, h, stride), (320, 240, 1280));
                    assert_eq!(buf.len(), 1280 * 240);
                    // Top half red, bottom half blue (BGRA), sampled away from the moving bar.
                    let px = |x: usize, y: usize| &buf[(y * 320 + x) * 4..][..4];
                    let (top, bottom) = (px(300, 40), px(300, 200));
                    assert!(top[2] > 180 && top[0] < 80 && top[3] == 255, "top {top:?}");
                    assert!(bottom[0] > 180 && bottom[2] < 80, "bottom {bottom:?}");
                    frames += 1;
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            if frames < 10 {
                bail!(
                    "only {frames} frames decoded, status {:?}",
                    decoder.status()
                );
            }
            Ok(())
        })();
        let _ = std::fs::remove_file(&path);
        result.unwrap();
    }
}
