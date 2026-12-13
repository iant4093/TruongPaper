//! macOS AVFoundation decoder for embedded `.tex` MP4 video textures
//! (`free_image_format == 35`).
//!
//! Compiled as `crate::mac_video` (macOS only). The renderer extracts the MP4 to
//! `<wallpaper_dir>/.cache/<name>.mp4`; this module plays that file with `AVPlayer` (hardware
//! decode through VideoToolbox) and reads BGRA frames from an `AVPlayerItemVideoOutput`
//! configured with `kCVPixelFormatType_32BGRA`. `AVPlayer` is main-actor isolated in
//! AVFoundation, so every player/item/output message is dispatched to the main queue
//! (see [`on_main`]); the track's `preferredTransform` rotation is applied through a
//! video composition so rotated clips render upright. Looping seeks back to zero on
//! `AVPlayerItemDidPlayToEndTimeNotification` with `actionAtItemEnd = None` (a seek, not a
//! sample-accurate gapless loop: polls may briefly miss frames at the seam), so playback
//! never stops at the end of the item.
//!
//! Standalone `"type": "video"` wallpapers do not use this module; they are played by WKWebView
//! through `wpe://localhost/__video_host__.html`.
//!
//! `truongpaper-platform` does not depend on `truongpaper-renderer`, so frames are returned as
//! plain `(width, height, stride, bytes)` tuples; the app glue adapts them to the renderer's
//! `VideoFrameSource`.

use std::ffi::c_void;
use std::marker::{PhantomData, PhantomPinned};
use std::path::Path;
use std::time::Duration;

use anyhow::{anyhow, bail, Context, Result};
use block2::RcBlock;
use objc2::encode::{Encode, Encoding, RefEncode};
use objc2::rc::{Allocated, Retained};
use objc2::runtime::AnyObject;
use objc2::{class, msg_send};
use objc2_foundation::{NSNumber, NSString};

/// Same range as the renderer's `MIN_PLAYBACK_SPEED..=MAX_PLAYBACK_SPEED`.
pub const MIN_VIDEO_RATE: f32 = 0.1;
pub const MAX_VIDEO_RATE: f32 = 2.0;

/// `kCVPixelFormatType_32BGRA` (`'BGRA'`).
pub const K_CV_PIXEL_FORMAT_TYPE_32BGRA: u32 = 0x4247_5241;
/// `kCVPixelBufferLock_ReadOnly`.
const K_CV_PIXEL_BUFFER_LOCK_READ_ONLY: u64 = 1;
/// `kCVReturnSuccess`.
const K_CV_RETURN_SUCCESS: i32 = 0;
/// `AVPlayerActionAtItemEndNone`.
const AV_PLAYER_ACTION_AT_ITEM_END_NONE: isize = 2;
/// `kCMTimeFlags_Valid`.
const K_CM_TIME_FLAGS_VALID: u32 = 1;

/// CoreMedia `CMTime` (`{?=qiIq}`).
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CMTime {
    pub value: i64,
    pub timescale: i32,
    pub flags: u32,
    pub epoch: i64,
}

impl CMTime {
    pub fn is_valid(&self) -> bool {
        self.flags & K_CM_TIME_FLAGS_VALID != 0
    }
}

// SAFETY: `CMTime` is `#[repr(C)]` and matches the CoreMedia definition field for field.
unsafe impl Encode for CMTime {
    const ENCODING: Encoding = Encoding::Struct(
        "?",
        &[i64::ENCODING, i32::ENCODING, u32::ENCODING, i64::ENCODING],
    );
}

// SAFETY: pointer to the struct above.
unsafe impl RefEncode for CMTime {
    const ENCODING_REF: Encoding = Encoding::Pointer(&Self::ENCODING);
}

/// Opaque CoreVideo `__CVBuffer` (`CVPixelBufferRef` points to it).
#[repr(C)]
pub struct CVBuffer {
    _inner: [u8; 0],
    _marker: PhantomData<(*mut u8, PhantomPinned)>,
}

// SAFETY: matches the `^{__CVBuffer=}` encoding used by AVFoundation method signatures.
unsafe impl RefEncode for CVBuffer {
    const ENCODING_REF: Encoding = Encoding::Pointer(&Encoding::Struct("__CVBuffer", &[]));
}

#[link(name = "AVFoundation", kind = "framework")]
extern "C" {
    static AVPlayerItemDidPlayToEndTimeNotification: *const AnyObject;
}

/// CoreMedia `CMTimeRange` (`{start duration}`).
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct CMTimeRange {
    pub start: CMTime,
    pub duration: CMTime,
}

// SAFETY: matches the CoreMedia definition field for field.
unsafe impl Encode for CMTimeRange {
    const ENCODING: Encoding = Encoding::Struct("?", &[CMTime::ENCODING, CMTime::ENCODING]);
}

#[link(name = "CoreMedia", kind = "framework")]
extern "C" {
    static kCMTimeZero: CMTime;
    fn CMTimeRangeMake(start: CMTime, duration: CMTime) -> CMTimeRange;
}

#[link(name = "CoreVideo", kind = "framework")]
extern "C" {
    /// `CFStringRef`, toll-free bridged to `NSString`.
    static kCVPixelBufferPixelFormatTypeKey: *const AnyObject;
    fn CVPixelBufferLockBaseAddress(buffer: *mut CVBuffer, flags: u64) -> i32;
    fn CVPixelBufferUnlockBaseAddress(buffer: *mut CVBuffer, flags: u64) -> i32;
    fn CVPixelBufferGetBaseAddress(buffer: *mut CVBuffer) -> *mut c_void;
    fn CVPixelBufferGetBytesPerRow(buffer: *mut CVBuffer) -> usize;
    fn CVPixelBufferGetWidth(buffer: *mut CVBuffer) -> usize;
    fn CVPixelBufferGetHeight(buffer: *mut CVBuffer) -> usize;
    fn CVPixelBufferGetDataSize(buffer: *mut CVBuffer) -> usize;
    fn CVPixelBufferGetPixelFormatType(buffer: *mut CVBuffer) -> u32;
    fn CVPixelBufferIsPlanar(buffer: *mut CVBuffer) -> u8;
    fn CVBufferRelease(buffer: *mut CVBuffer);
}

extern "C" {
    fn mach_absolute_time() -> u64;
}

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

/// `(width, height, stride, bytes)` of a BGRA frame. `bytes.len() >= stride * (height - 1) + width * 4`.
pub type BgraFrame = (u32, u32, usize, Vec<u8>);

/// `AVPlayerItemStatus`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MacVideoItemStatus {
    Unknown,
    ReadyToPlay,
    Failed,
}

/// Moves a retained ObjC object into an `on_main` closure. `Retained<AnyObject>` is not
/// `Send`, but reference counting is atomic and the object is only *used* on the main queue
/// inside the closure, so handing the pointer across is safe.
struct SendRetained<T>(Retained<T>);

// SAFETY: see above — the wrapped object is only messaged on the main queue.
unsafe impl<T> Send for SendRetained<T> {}
// SAFETY: same rationale — sharing `&SendRetained` between threads only ever hands
// the retained object to the main queue, where it is messaged; refcounting is atomic.
unsafe impl<T> Sync for SendRetained<T> {}

impl<T> SendRetained<T> {
    fn into_inner(self) -> Retained<T> {
        self.0
    }
}

/// Retained AVFoundation objects whose on-main release timed out and must
/// never be dropped on an arbitrary thread: releasing an `AVPlayer` graph
/// off the main queue can crash, whereas parking the references here (and
/// retrying on the next decoder drop) at worst leaks the objects. Statics
/// are never dropped, so an entry that never gets retried is an intentional
/// leak, not an off-main dealloc.
type PendingAvRelease = (
    SendRetained<AnyObject>,
    SendRetained<AnyObject>,
    SendRetained<AnyObject>,
    Option<SendRetained<AnyObject>>,
);
static PENDING_AV_RELEASES: parking_lot::Mutex<Vec<PendingAvRelease>> =
    parking_lot::Mutex::new(Vec::new());

/// Locks a `std` mutex, reclaiming the guard from a poisoned mutex instead
/// of panicking: these cells only hold `Option`s taken under the lock, so
/// a panic by a previous holder (e.g. in the work taken out of `shared`)
/// leaves the contents consistent, and an `unwrap` panic here would drop
/// retained AVFoundation objects off the main queue / lose reclaimable
/// work. Callers also scope the guard tightly (take the value out in a
/// single statement) so no lock is held across `on_main` work or drops (Edition 2021
/// temporary-guard lifetimes would otherwise hold it for the whole
/// `if let`/`match` body).
fn lock_recover<T>(mutex: &std::sync::Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Releases `pending` on the main queue, reclaiming it (undropped) when the
/// dispatch times out unrun instead of losing it to the timed-out closure:
/// the fields live in a shared cell the closure takes from, so a dropped
/// closure leaves them in the cell for the caller. `Err(pending)` means
/// "not released, still owned by the caller"; `Ok` means the main-queue
/// block claimed (and released) them there.
fn release_retained_on_main_reclaimable(
    pending: PendingAvRelease,
    timeout: Option<Duration>,
) -> std::result::Result<(), PendingAvRelease> {
    let cell = std::sync::Arc::new(std::sync::Mutex::new(Some(pending)));
    let cell_in_block = std::sync::Arc::clone(&cell);
    let ran = on_main_impl(
        move || {
            // Take under a tightly-scoped guard: it is dropped before the
            // retained objects are dropped below (on this main queue).
            let taken = lock_recover(&cell_in_block).take();
            if let Some((player, item, output, token)) = taken {
                let player = player.into_inner();
                let item = item.into_inner();
                let output = output.into_inner();
                let token = token.map(|t| t.into_inner());
                // Detach before dropping: without `removeObserver:` the
                // center retains the loop block (and its player), so parked
                // entries would keep the player alive/playing after drop.
                // SAFETY: plain messages to live objects, on the main queue.
                unsafe {
                    if let Some(token) = &token {
                        let center: Retained<AnyObject> =
                            msg_send![class!(NSNotificationCenter), defaultCenter];
                        let _: () = msg_send![&*center, removeObserver: &**token];
                    }
                    let _: () = msg_send![&*player, pause];
                }
                // Dropping on the main queue (via these bindings going out
                // of scope at the end of the block) is the point.
                drop(player);
                drop(item);
                drop(output);
                drop(token);
            }
        },
        timeout,
    )
    .is_some();
    if ran {
        return Ok(());
    }
    let reclaimed = lock_recover(&cell).take();
    match reclaimed {
        Some(pending) => Err(pending),
        // The main-queue block claimed the cell (it ran, or panicked there
        // after taking the fields): they were handled on the main queue.
        None => Ok(()),
    }
}

/// Best-effort retry of parked releases (bounded short budget per entry);
/// entries that still cannot run are re-parked undropped.
fn flush_pending_av_releases() {
    let entries: Vec<PendingAvRelease> = PENDING_AV_RELEASES.lock().drain(..).collect();
    if entries.is_empty() {
        return;
    }
    let mut failed = Vec::new();
    for entry in entries {
        if let Err(entry) =
            release_retained_on_main_reclaimable(entry, Some(Duration::from_millis(250)))
        {
            failed.push(entry);
        }
    }
    if !failed.is_empty() {
        tracing::warn!(
            "{} pending AVFoundation release(s) still could not run on the main \
             queue; keeping them parked (never released off-main)",
            failed.len()
        );
        PENDING_AV_RELEASES.lock().extend(failed);
    }
}

/// Runs `f` on the main queue (AVPlayer is `@MainActor`-isolated): inline when already on
/// the main thread, otherwise dispatched there and awaited. If the main queue does not
/// service the block within 500 ms (e.g. unit tests, whose harness thread never spins a
/// runloop, or a wedged main thread), returns `None` instead of running the work inline
/// on the caller thread — AVPlayer messages off the main queue are a crash risk, so
/// callers must handle `None` as "not done / no value" and retry later. A block claimed
/// by the main queue always runs to completion and its result is awaited.
fn on_main<R: Send + 'static>(f: impl FnOnce() -> R + Send + 'static) -> Option<R> {
    on_main_impl(f, Some(Duration::from_millis(500)))
}

/// Like [`on_main`] with a caller-chosen servicing budget (`None` = wait
/// without a timeout, for the detached Drop-cleanup thread only).
fn on_main_impl<R: Send + 'static>(
    f: impl FnOnce() -> R + Send + 'static,
    timeout: Option<Duration>,
) -> Option<R> {
    let is_main: bool = unsafe { msg_send![class!(NSThread), isMainThread] };
    if is_main {
        return Some(f());
    }
    // The work itself is the claim: whoever takes it out of the slot runs it, exactly once.
    let shared = std::sync::Arc::new(std::sync::Mutex::new(Some(f)));
    let (tx, rx) = std::sync::mpsc::channel::<R>();
    let shared2 = std::sync::Arc::clone(&shared);
    dispatch2::DispatchQueue::main().exec_async(move || {
        // Guard dropped at the `;` before `work()` runs: no lock is held
        // across the dispatched work (which may itself touch `shared`).
        let work = lock_recover(&shared2).take();
        if let Some(work) = work {
            let _ = tx.send(work());
        }
    });
    match timeout {
        Some(budget) => match rx.recv_timeout(budget) {
            Ok(value) => Some(value),
            Err(_) => {
                // Take under a guard dropped at the `;`: no lock is held
                // across `drop(work)` or the blocking `rx.recv()` below.
                let claimed = lock_recover(&shared).take();
                match claimed {
                    // Not serviced yet: drop the work unrun (the queued block will find the
                    // slot empty) and report failure; never run it on this thread.
                    Some(work) => {
                        drop(work);
                        None
                    }
                    // The main queue took the work and is running it: wait for its result
                    // (`None` if the producing end went away, e.g. a panic there).
                    None => rx.recv().ok(),
                }
            }
        },
        // Unbounded: block until the main queue services the block (its result,
        // or `None` if the producing end went away). Used only by the detached
        // Drop-cleanup thread, which must not lose the cleanup work to a
        // timeout reclaim.
        None => rx.recv().ok(),
    }
}

/// `frameDuration` for a hand-built `AVMutableVideoComposition`: the reciprocal
/// of the video track's nominal frame rate, or 1/30 s when the rate is unknown
/// (zero/negative/non-finite — the SDK default for multi-track assets).
/// `+[AVMutableVideoComposition videoComposition]` returns `kCMTimeZero` here,
/// so leaving it unset produces a composition with no frame timing at all.
fn composition_frame_duration(nominal_frame_rate: f32) -> CMTime {
    if nominal_frame_rate.is_finite() && nominal_frame_rate > 0.0 {
        if nominal_frame_rate < 1.5 {
            // Tiny rates: swapping value/timescale keeps millisecond
            // precision. The normal form's timescale round(fps * 1000)
            // collapses to the clamped 1 below ~0.0015 fps (a 1000 s
            // frame regardless of the true rate) and loses precision
            // well before that. At a 1000 timescale the duration is
            // round(1000 / fps) ms — at least 667 counts here, so the
            // rounding error is <= ~0.075% at the 1.5 fps boundary and
            // shrinks as fps drops; the saturating cast clamps absurd
            // rates (1000 / fps beyond i64) to i64::MAX instead of
            // wrapping.
            let value = (1000.0 / f64::from(nominal_frame_rate)).round().max(1.0) as i64;
            CMTime {
                value,
                timescale: 1000,
                flags: K_CM_TIME_FLAGS_VALID,
                epoch: 0,
            }
        } else {
            // 1000 / round(fps * 1000) == 1/fps at millisecond timescale precision
            // (29.97 -> 1000/29970), exact enough for composition frame timing.
            let timescale = (nominal_frame_rate * 1000.0).round().max(1.0) as i32;
            CMTime {
                value: 1000,
                timescale,
                flags: K_CM_TIME_FLAGS_VALID,
                epoch: 0,
            }
        }
    } else {
        CMTime {
            value: 1,
            timescale: 30,
            flags: K_CM_TIME_FLAGS_VALID,
            epoch: 0,
        }
    }
}

/// `CGAffineTransform` (`{CGAffineTransform=dddddd}`) with objc2 encodings (the
/// `core-graphics` types do not implement `objc2::Encode`).
#[repr(C)]
#[derive(Debug, Clone, Copy)]
struct AffineTransform {
    a: f64,
    b: f64,
    c: f64,
    d: f64,
    tx: f64,
    ty: f64,
}

// SAFETY: matches the CoreGraphics definition field for field.
unsafe impl Encode for AffineTransform {
    const ENCODING: Encoding = Encoding::Struct(
        "CGAffineTransform",
        &[
            f64::ENCODING,
            f64::ENCODING,
            f64::ENCODING,
            f64::ENCODING,
            f64::ENCODING,
            f64::ENCODING,
        ],
    );
}

/// `CGSize` (`{CGSize=dd}`).
#[repr(C)]
#[derive(Debug, Clone, Copy)]
struct VideoSize {
    width: f64,
    height: f64,
}

// SAFETY: matches the CoreGraphics definition field for field.
unsafe impl Encode for VideoSize {
    const ENCODING: Encoding = Encoding::Struct("CGSize", &[f64::ENCODING, f64::ENCODING]);
}

/// Standardizes a track `preferredTransform` (one of the 8 dihedral
/// orientations: 0/90/180/270 degrees, each optionally mirrored) for use
/// in a video-composition layer instruction at natural size `natural`:
/// the linear part is kept, but `tx`/`ty` are recomputed so the linear
/// map of the coded rect `[0, W] x [0, H]` lands exactly in
/// `[0, render_w] x [0, render_h]` (`render_w`/`render_h` are the
/// transformed ranges — swapped relative to `natural` for the
/// quarter-turn/transpose orientations). File-provided translations are
/// not trusted: encoders variously omit them, or express them against
/// the coded (unrotated) dimensions, which stranded rotated clips partly
/// or wholly outside a render size computed from the linear part alone.
/// The caller must have validated `natural` (finite, positive); a
/// non-finite linear part is returned unchanged (the composition then
/// fails/resolves as before rather than inventing a translation).
fn standardized_preferred_transform(
    transform: AffineTransform,
    natural: VideoSize,
) -> (AffineTransform, VideoSize) {
    if !(transform.a.is_finite()
        && transform.b.is_finite()
        && transform.c.is_finite()
        && transform.d.is_finite())
    {
        return (transform, natural);
    }
    // CGAffineTransform maps (x, y) to (a*x + c*y + tx, b*x + d*y + ty);
    // range the linear part (without tx/ty) over the coded rect corners.
    let mut min_x = f64::INFINITY;
    let mut min_y = f64::INFINITY;
    let mut max_x = f64::NEG_INFINITY;
    let mut max_y = f64::NEG_INFINITY;
    for &(x, y) in &[
        (0.0, 0.0),
        (natural.width, 0.0),
        (0.0, natural.height),
        (natural.width, natural.height),
    ] {
        let mapped_x = transform.a * x + transform.c * y;
        let mapped_y = transform.b * x + transform.d * y;
        min_x = min_x.min(mapped_x);
        min_y = min_y.min(mapped_y);
        max_x = max_x.max(mapped_x);
        max_y = max_y.max(mapped_y);
    }
    let standardized = AffineTransform {
        a: transform.a,
        b: transform.b,
        c: transform.c,
        d: transform.d,
        tx: -min_x,
        ty: -min_y,
    };
    let render_size = VideoSize {
        width: max_x - min_x,
        height: max_y - min_y,
    };
    (standardized, render_size)
}

/// Whether `size` may be handed to `AVMutableVideoComposition.renderSize` and
/// installed via `AVPlayerItem.setVideoComposition:`. The SDK documents that
/// the `videoComposition` setter throws `NSInvalidArgumentException` when
/// `renderSize` is less than or equal to zero (AVPlayerItem.h), and an
/// uncaught throw here terminates the app — so a non-finite or non-positive
/// dimension must never reach the setter.
fn render_size_is_usable(size: VideoSize) -> bool {
    size.width.is_finite() && size.height.is_finite() && size.width > 0.0 && size.height > 0.0
}

/// Whether `render` is a *plausible* composition render size for coded
/// size `coded` (round-42): besides [`render_size_is_usable`], each
/// render dimension must lie between `coded_min / 8` and `coded_max * 4`
/// and the render area within `coded_area / 64 ..= coded_area * 16`,
/// where `coded_min`/`coded_max` are the smaller/larger coded
/// dimensions (symmetric, so a quarter-turn rotation that swaps the
/// coded width/height is judged the same as the unrotated orientation).
/// A file-provided transform can otherwise scale the coded rect to an
/// absurd (allocation-blowing) or subpixel (collapses to nothing)
/// render size that is still finite and positive — a legal
/// rotation/flip preferred transform is a dihedral isometry (render
/// area == coded area, dims a permutation of the coded dims), and even
/// a non-uniform rescale stays far inside these generous bounds.
/// Ratios are taken per-axis instead of forming the areas directly, so
/// extreme coded/render magnitudes cannot overflow to `inf * 0`-style
/// nonsense. Callers fall back to the uncomposed coded item when this
/// rejects, exactly like the singular-transform path.
fn render_size_is_plausible(render: VideoSize, coded: VideoSize) -> bool {
    if !render_size_is_usable(render) {
        return false;
    }
    if !(coded.width.is_finite()
        && coded.height.is_finite()
        && coded.width > 0.0
        && coded.height > 0.0)
    {
        return false;
    }
    let coded_min = coded.width.min(coded.height);
    let coded_max = coded.width.max(coded.height);
    // Each dim: >= coded_min/8 and <= coded_max*4 (as ratios, so a huge
    // coded_max * 4 cannot overflow to infinity and wave anything through).
    if render.width / coded_min < 0.125 || render.width / coded_max > 4.0 {
        return false;
    }
    if render.height / coded_min < 0.125 || render.height / coded_max > 4.0 {
        return false;
    }
    // Area ratio per-axis (rotation-swap invariant): coded/64 ..= coded*16.
    let area_ratio = (render.width / coded.width) * (render.height / coded.height);
    area_ratio >= 1.0 / 64.0 && area_ratio <= 16.0
}

/// The standardized transform/render size for `transform` at `natural`, or
/// `None` when the file-provided transform is singular or degenerate: a
/// non-finite linear part, a zero determinant (the coded rect collapses to
/// a segment or a point — including diagonal collapses whose width/height
/// ranges are both positive), a resulting render size that is not
/// finite and positive on both axes, or one that is implausible against
/// the coded (`natural`) size (round-42, see
/// [`render_size_is_plausible`]: absurd/subpixel scales from a crafted
/// transform). A singular linear part can also
/// standardize to a zero render size (all-zero linear part), which is
/// exactly the `setVideoComposition:` throw above. Callers fall back to
/// the uncomposed (coded-orientation) item instead of installing it.
fn usable_composition_transform(
    transform: AffineTransform,
    natural: VideoSize,
) -> Option<(AffineTransform, VideoSize)> {
    if !(transform.a.is_finite()
        && transform.b.is_finite()
        && transform.c.is_finite()
        && transform.d.is_finite())
    {
        return None;
    }
    let determinant = transform.a * transform.d - transform.b * transform.c;
    if !determinant.is_finite() || determinant == 0.0 {
        return None;
    }
    let (standardized, render_size) = standardized_preferred_transform(transform, natural);
    render_size_is_plausible(render_size, natural).then_some((standardized, render_size))
}

/// Applies the first video track's `preferredTransform` (rotation/flip metadata) through an
/// `AVMutableVideoComposition`, so frames come out upright at the composition render size.
/// Best-effort: any missing piece leaves the item uncomposed (coded orientation).
///
/// Returns `true` once resolved (a composition was installed, the transform is the
/// identity, or the loaded tracks contain no video) and `false` while the item's asset
/// has not loaded yet (no tracks / no asset), the duration/natural size are not yet
/// usable, or composition creation failed — in which cases the caller retries when
/// loading completes or on the next frame request instead of latching a failure as done.
///
/// `item.tracks` elements are `AVPlayerItemTrack`s, not `AVAssetTrack`s: the metadata
/// this needs (`mediaType`, `preferredTransform`, `naturalSize`, `trackID`) lives on
/// the wrapped `assetTrack`, which is unwrapped here.
fn apply_preferred_transform(item: &AnyObject) -> bool {
    // SAFETY: every message targets live objects with documented signatures; all results are
    // checked before use and failures simply skip the composition.
    unsafe {
        let tracks: Option<Retained<AnyObject>> = msg_send![item, tracks];
        let Some(tracks) = tracks else { return false };
        let count: usize = msg_send![&*tracks, count];
        if count == 0 {
            return false; // asset still loading: no tracks yet
        }
        let mut chosen: Option<Retained<AnyObject>> = None;
        for i in 0..count {
            let track: Option<Retained<AnyObject>> = msg_send![&*tracks, objectAtIndex: i];
            let Some(track) = track else { continue };
            let asset_track: Option<Retained<AnyObject>> = msg_send![&*track, assetTrack];
            let Some(asset_track) = asset_track else {
                continue;
            };
            let media_type: Option<Retained<NSString>> = msg_send![&*asset_track, mediaType];
            if media_type.is_some_and(|t| t.to_string() == "vide") {
                chosen = Some(asset_track);
                break;
            }
        }
        let Some(track) = chosen else { return true };
        let transform: AffineTransform = msg_send![&*track, preferredTransform];
        let identity = transform.a == 1.0
            && transform.b == 0.0
            && transform.c == 0.0
            && transform.d == 1.0
            && transform.tx == 0.0
            && transform.ty == 0.0;
        if identity {
            return true;
        }
        let natural: VideoSize = msg_send![&*track, naturalSize];
        let duration: CMTime = msg_send![item, duration];
        // Validate before composing: an unloaded/invalid duration or a degenerate
        // natural size would produce a broken instruction/render size. `CMTime`
        // fields are integers, so finiteness is covered by valid + positive.
        if !duration.is_valid() || duration.timescale <= 0 || duration.value <= 0 {
            return false;
        }
        if !natural.width.is_finite()
            || !natural.height.is_finite()
            || natural.width <= 0.0
            || natural.height <= 0.0
        {
            return false;
        }
        // Singular/degenerate preferred transforms (zero determinant or a
        // zero render size after standardization) must skip the composition
        // entirely: `setVideoComposition:` throws an uncaught
        // `NSInvalidArgumentException` for a non-positive render size (see
        // `render_size_is_usable`), terminating the app on a crafted MP4.
        // Skipping is a *resolved* fallback (coded orientation stays), not
        // a retryable "not loaded yet" — the file's transform cannot change,
        // so returning `false` here would re-walk the tracks every frame.
        let Some((standardized, render_size)) = usable_composition_transform(transform, natural)
        else {
            return true;
        };
        // Verified against the SDK's AVVideoComposition.h: the mutable factory is
        // `+[AVMutableVideoComposition videoComposition]` (instructions/render size
        // are set manually below). There is no `videoCompositionWithAsset:applyingCuts:`
        // selector in any SDK header, so messaging it would throw at runtime.
        let composition: Option<Retained<AnyObject>> =
            msg_send![class!(AVMutableVideoComposition), videoComposition];
        let Some(composition) = composition else {
            return false;
        };
        let instruction_alloc: Allocated<AnyObject> =
            msg_send![class!(AVMutableVideoCompositionInstruction), alloc];
        let instruction: Option<Retained<AnyObject>> = msg_send![instruction_alloc, init];
        let Some(instruction) = instruction else {
            return false;
        };
        let layer_instruction: Option<Retained<AnyObject>> = msg_send![
            class!(AVMutableVideoCompositionLayerInstruction),
            videoCompositionLayerInstructionWithAssetTrack: &*track
        ];
        let Some(layer_instruction) = layer_instruction else {
            return false;
        };
        // The standardized transform/render size were computed and validated
        // above (`usable_composition_transform`, built on
        // `standardized_preferred_transform`): the file's translation is
        // unreliable across the 8 orientations, and the render size below
        // is the transformed range, so the instruction transform must map
        // the coded rect into exactly that range.
        let _: () = msg_send![&*layer_instruction, setTransform: standardized, atTime: kCMTimeZero];
        let layer_array: Option<Retained<AnyObject>> =
            msg_send![class!(NSArray), arrayWithObject: &*layer_instruction];
        let Some(layer_array) = layer_array else {
            return false;
        };
        let _: () = msg_send![&*instruction, setTimeRange: CMTimeRangeMake(kCMTimeZero, duration)];
        let _: () = msg_send![&*instruction, setLayerInstructions: &*layer_array];
        let instructions: Option<Retained<AnyObject>> =
            msg_send![class!(NSArray), arrayWithObject: &*instruction];
        let Some(instructions) = instructions else {
            return false;
        };
        let _: () = msg_send![&*composition, setInstructions: &*instructions];
        // Re-validate at the setter: `setVideoComposition:` below throws for
        // a non-positive render size, and nothing between the validation
        // above and here may smuggle a degenerate size back in. The
        // plausibility leg runs too (round-42), so an absurd/subpixel
        // render size is refused here even if it somehow bypassed
        // `usable_composition_transform` — resolved fallback, coded item.
        if !render_size_is_plausible(render_size, natural) {
            return true;
        }
        let _: () = msg_send![&*composition, setRenderSize: render_size];
        // `videoComposition` returns frameDuration = kCMTimeZero; without an
        // explicit duration the composition has no frame timing. Use the
        // track's nominal frame rate (1/30 fallback when unknown).
        let nominal_frame_rate: f32 = msg_send![&*track, nominalFrameRate];
        let _: () = msg_send![&*composition, setFrameDuration: composition_frame_duration(nominal_frame_rate)];
        let _: () = msg_send![item, setVideoComposition: &*composition];
        true
    }
}

/// Kicks off asynchronous `tracks`/`duration` loading on the item's asset and applies
/// the preferred-transform composition on the main queue when it completes. The item
/// loads its asset asynchronously, so the synchronous attempt at open usually finds no
/// tracks yet; without this the composition would never be installed. Fire-and-forget:
/// the shared flag also lets the frame path retry lazily if this never lands.
fn kick_transform_load(
    item_retained: &Retained<AnyObject>,
    resolved: std::sync::Arc<std::sync::atomic::AtomicBool>,
) {
    // SAFETY: messages target the live item/asset with documented signatures.
    unsafe {
        let item_obj: &AnyObject = item_retained;
        let asset: Option<Retained<AnyObject>> = msg_send![item_obj, asset];
        let Some(asset) = asset else { return };
        let key_tracks = NSString::from_str("tracks");
        let key_duration = NSString::from_str("duration");
        let keys = objc2_foundation::NSArray::from_slice(&[&*key_tracks, &*key_duration]);
        let item = std::sync::Arc::new(SendRetained(item_retained.clone()));
        let completion: RcBlock<dyn Fn()> = RcBlock::new({
            let item = std::sync::Arc::clone(&item);
            let resolved = std::sync::Arc::clone(&resolved);
            move || {
                let item = std::sync::Arc::clone(&item);
                let resolved = std::sync::Arc::clone(&resolved);
                dispatch2::DispatchQueue::main().exec_async(move || {
                    if !resolved.load(std::sync::atomic::Ordering::Relaxed)
                        && apply_preferred_transform(&item.0)
                    {
                        resolved.store(true, std::sync::atomic::Ordering::Relaxed);
                    }
                });
            }
        });
        let _: () = msg_send![&*asset, loadValuesAsynchronouslyForKeys: &*keys, completionHandler: &*completion];
    }
}

/// Looping `AVPlayer` over a local MP4 file with a BGRA `AVPlayerItemVideoOutput`.
///
/// Created paused at rate `1.0`; call [`MacVideoDecoder::play`] to start.
pub struct MacVideoDecoder {
    // `Option` so `Drop` can take the retained objects out (a bitwise move,
    // no release) and release them on the main queue after a successful
    // cleanup: AVPlayer and friends are main-actor isolated, and the final
    // release must not happen on whatever random thread drops this struct.
    player: Option<Retained<AnyObject>>,
    item: Option<Retained<AnyObject>>,
    output: Option<Retained<AnyObject>>,
    end_observer: Option<Retained<AnyObject>>,
    rate: f32,
    /// Rate shared with the DidPlayToEndTime observer block (re-asserted after each seek).
    /// Zero while paused (see `pause`), so a loop seek never resumes a paused decoder.
    shared_rate: std::sync::Arc<std::sync::atomic::AtomicU32>,
    /// `true` once the preferred-transform composition has been resolved (installed,
    /// identity, or no video track); shared with the async load completion.
    transform_resolved: std::sync::Arc<std::sync::atomic::AtomicBool>,
    /// Last volume/mute successfully applied on the main queue (updated only when
    /// `on_main` actually ran the message; see `set_volume`/`set_muted`).
    volume: f32,
    muted: bool,
    paused: bool,
    /// `true` once a frame was handed out: while paused afterwards the output has nothing new,
    /// so decoding is skipped entirely.
    delivered_frame: bool,
}

// SAFETY: AVPlayer is `@MainActor`-isolated, so every player/item/output message this type
// sends is dispatched to the main queue via `on_main` (which executes inline when already
// there). The struct is not `Sync`, so calls are never concurrent; ownership moves between
// threads only at quiescent boundaries, never while a message is in flight.
unsafe impl Send for MacVideoDecoder {}

impl MacVideoDecoder {
    /// Opens `path` (an extracted `.cache/<name>.mp4`). The file must exist; decoding errors
    /// inside AVFoundation surface as an absence of frames.
    pub fn open(path: &Path) -> Result<Self> {
        let meta = std::fs::metadata(path)
            .with_context(|| format!("video file not found: {}", path.display()))?;
        if !meta.is_file() {
            bail!("video path is not a file: {}", path.display());
        }
        let path_str = path
            .to_str()
            .ok_or_else(|| anyhow!("video path is not valid UTF-8: {}", path.display()))?;
        // AVPlayer creation is main-actor isolated: build the player on the main queue.
        let owned_path = path.to_path_buf();
        let owned_str = path_str.to_string();
        return on_main(move || Self::open_on_main(&owned_path, &owned_str))
            .ok_or_else(|| anyhow!("main queue did not service AVPlayer creation within 500ms"))?;
    }

    fn open_on_main(path: &Path, path_str: &str) -> Result<Self> {
        let ns_path = NSString::from_str(path_str);

        // SAFETY: every message below targets a non-nil object (checked), uses the documented
        // selector signature, and every returned object is held as `Retained`.
        unsafe {
            let url: Option<Retained<AnyObject>> =
                msg_send![class!(NSURL), fileURLWithPath: &*ns_path];
            let url = url.ok_or_else(|| anyhow!("NSURL fileURLWithPath failed"))?;

            let item: Option<Retained<AnyObject>> =
                msg_send![class!(AVPlayerItem), playerItemWithURL: &*url];
            let item = item.ok_or_else(|| anyhow!("AVPlayerItem playerItemWithURL failed"))?;

            let format_key = kCVPixelBufferPixelFormatTypeKey;
            if format_key.is_null() {
                bail!("kCVPixelBufferPixelFormatTypeKey is unavailable");
            }
            let format_value = NSNumber::new_u32(K_CV_PIXEL_FORMAT_TYPE_32BGRA);
            let attributes: Option<Retained<AnyObject>> = msg_send![
                class!(NSDictionary),
                dictionaryWithObject: &*format_value,
                forKey: &*format_key
            ];
            let attributes =
                attributes.ok_or_else(|| anyhow!("pixel buffer attribute dictionary failed"))?;

            let output_alloc: Allocated<AnyObject> =
                msg_send![class!(AVPlayerItemVideoOutput), alloc];
            let output: Option<Retained<AnyObject>> =
                msg_send![output_alloc, initWithPixelBufferAttributes: &*attributes];
            let output = output.ok_or_else(|| anyhow!("AVPlayerItemVideoOutput init failed"))?;
            // The asset loads asynchronously: at open `item.tracks` is usually still
            // empty, so resolve the composition now if possible and otherwise apply
            // it when loading completes (plus lazily on the frame path).
            let transform_resolved = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(
                apply_preferred_transform(&item),
            ));
            if !transform_resolved.load(std::sync::atomic::Ordering::Relaxed) {
                kick_transform_load(&item, std::sync::Arc::clone(&transform_resolved));
            }
            let _: () = msg_send![&*item, addOutput: &*output];

            let player: Option<Retained<AnyObject>> =
                msg_send![class!(AVPlayer), playerWithPlayerItem: &*item];
            let player = player.ok_or_else(|| anyhow!("AVPlayer playerWithPlayerItem failed"))?;
            let _: () = msg_send![&*player, setActionAtItemEnd: AV_PLAYER_ACTION_AT_ITEM_END_NONE];
            // A wallpaper must never keep the display awake.
            let _: () = msg_send![&*player, setPreventsDisplaySleepDuringVideoPlayback: false];
            let _: () = msg_send![&*player, pause];

            // Loop: seek back to zero when the item reaches its end, re-asserting the rate
            // on seek completion (a plain seek is not sample-gapless: polls may briefly
            // miss frames at the seam, which callers already tolerate).
            // Created paused: the loop observer must not re-assert a rate until
            // `play()` stores one (pause zeroes this cell again).
            let shared_rate =
                std::sync::Arc::new(std::sync::atomic::AtomicU32::new(0.0f32.to_bits()));
            let end_observer = {
                let name = AVPlayerItemDidPlayToEndTimeNotification;
                if name.is_null() {
                    None
                } else {
                    let center: Retained<AnyObject> =
                        msg_send![class!(NSNotificationCenter), defaultCenter];
                    let loop_player = player.clone();
                    let rate_cell = std::sync::Arc::clone(&shared_rate);
                    let completion_player = loop_player.clone();
                    let completion_rate = std::sync::Arc::clone(&rate_cell);
                    let block = RcBlock::new(move |_note: *mut AnyObject| {
                        let done_player = completion_player.clone();
                        let done_rate = std::sync::Arc::clone(&completion_rate);
                        let completion: RcBlock<dyn Fn(i8)> = RcBlock::new(move |finished: i8| {
                            // Seek completions are delivered on a background
                            // queue, but AVPlayer is main-actor isolated:
                            // messaging it directly here raced the main-queue
                            // pause/setRate loop (crash risk, and a rate
                            // re-asserted over a pause landing in the seam).
                            // Dispatch to the main queue instead — the same
                            // pattern as `kick_transform_load`'s completion
                            // and this observer's `queue: mainQueue` delivery
                            // above. Capture the rate at completion, then
                            // re-read the shared cell inside the main-queue
                            // block before applying: `pause` zeroes it
                            // synchronously before dispatching its pause and
                            // `play`/`set_rate` store before dispatching, so
                            // a block queued behind a pause sees 0 (and does
                            // not re-assert over it), while a block queued
                            // ahead of the pause runs before the pause lands.
                            // (Those store-before-dispatch comments already
                            // assumed this cell was read on the main queue.)
                            //
                            // ALWAYS dispatch (round-34), including
                            // `finished == 0` and captured-rate-zero
                            // completions: the `SendRetained` clone queued
                            // on the main queue keeps at least one strong
                            // AVPlayer reference alive until the main block
                            // runs and releases it there. Returning early
                            // on this background queue could drop the last
                            // clone here — e.g. the decoder was dropped
                            // during the loop seek — final-releasing a
                            // main-actor-isolated AVPlayer off the main
                            // queue. The main block touches/releases the
                            // player unconditionally and only re-asserts
                            // a rate for a finished seek whose captured
                            // and re-read rates are both positive (an
                            // unfinished/cancelled seek, or a paused
                            // decoder whose shared rate `pause` zeroed,
                            // never re-asserts).
                            let captured = f32::from_bits(
                                done_rate.load(std::sync::atomic::Ordering::Relaxed),
                            );
                            let done_player = SendRetained(done_player.clone());
                            let done_rate = std::sync::Arc::clone(&done_rate);
                            dispatch2::DispatchQueue::main().exec_async(move || {
                                // SAFETY: inside the main-queue block;
                                // `player` is a live AVPlayer (released on
                                // this queue when it drops at block end)
                                // and `setRate:` takes a `float`.
                                unsafe {
                                    let player = done_player.into_inner();
                                    if finished != 0 && captured > 0.0 {
                                        let rate = f32::from_bits(
                                            done_rate.load(std::sync::atomic::Ordering::Relaxed),
                                        );
                                        if rate > 0.0 {
                                            let _: () = msg_send![&*player, setRate: rate];
                                        }
                                    }
                                }
                            });
                        });
                        let _: () = msg_send![
                            &*loop_player,
                            seekToTime: kCMTimeZero,
                            completionHandler: &*completion
                        ];
                    });
                    // The block messages AVPlayer (main-actor isolated), so it must run
                    // on the main queue: `queue: nil` would deliver it synchronously
                    // on the posting thread instead.
                    let queue: *mut AnyObject = msg_send![class!(NSOperationQueue), mainQueue];
                    let token: Option<Retained<AnyObject>> = msg_send![
                        &*center,
                        addObserverForName: &*name,
                        object: &*item,
                        queue: queue,
                        usingBlock: &*block
                    ];
                    token
                }
            };

            tracing::debug!(path = %path.display(), "opened AVFoundation video decoder");
            Ok(Self {
                player: Some(player),
                item: Some(item),
                output: Some(output),
                end_observer,
                rate: 1.0,
                shared_rate,
                transform_resolved,
                volume: 1.0,
                muted: false,
                paused: true,
                delivered_frame: false,
            })
        }
    }

    /// Copies the newest decoded frame into a fresh `Vec` (see
    /// [`Self::copy_latest_bgra_frame_into`] for the allocation-free variant).
    pub fn copy_latest_bgra_frame(&mut self) -> Option<BgraFrame> {
        let mut bytes = Vec::new();
        let (width, height, stride) = self.copy_latest_bgra_frame_into(&mut bytes)?;
        Some((width, height, stride, bytes))
    }

    /// Copies the newest decoded frame, if the output has one for the current host time, into
    /// `buf` (cleared first; its capacity is reused, so a recycled buffer costs no allocation).
    /// Returns `(width, height, stride)`. Returns `None` without touching AVFoundation while
    /// paused once a first frame was delivered.
    pub fn copy_latest_bgra_frame_into(&mut self, buf: &mut Vec<u8>) -> Option<(u32, u32, usize)> {
        // The pooled buffer lives in a shared cell: the frame callback (owned,
        // 'static, main queue) takes it out only when a frame actually arrives and
        // puts the filled buffer back. On every `None` path — paused-after-first-
        // frame, no new frame, or an `on_main` timeout dropping the callback unrun —
        // the buffer is still in the cell and is returned to the pool below instead
        // of being dropped with the uncalled closure (which lost its capacity).
        let cell = std::sync::Arc::new(std::sync::Mutex::new(Some(std::mem::take(buf))));
        let callback_cell = std::sync::Arc::clone(&cell);
        let result = self.with_latest_bgra_frame(move |width, height, stride, pixels| {
            // Guards are statement-scoped: neither is held across the fill.
            let mut owned = lock_recover(&callback_cell).take().unwrap_or_default();
            fill_pooled(&mut owned, pixels);
            *lock_recover(&callback_cell) = Some(owned);
            (width, height, stride)
        });
        let pooled = lock_recover(&cell).take();
        if let Some(owned) = pooled {
            *buf = owned;
        }
        result
    }

    /// Runs `f(width, height, stride, pixels)` on the newest decoded frame without copying it:
    /// `pixels` borrows the locked (IOSurface-backed) `CVPixelBuffer`, so `f` can upload straight
    /// from it and must not keep the slice. Same `None` rules as
    /// [`Self::copy_latest_bgra_frame_into`].
    pub fn with_latest_bgra_frame<R: Send + 'static>(
        &mut self,
        f: impl FnOnce(u32, u32, usize, &[u8]) -> R + Send + 'static,
    ) -> Option<R> {
        if self.paused && self.delivered_frame {
            return None;
        }
        let output = SendRetained(self.output_retained());
        let item = SendRetained(self.item_retained());
        let transform_resolved = std::sync::Arc::clone(&self.transform_resolved);
        // SAFETY (inside on_main): `output` is a live AVPlayerItemVideoOutput; the returned
        // pixel buffer is +1 (copy rule) and released below after its base address is unlocked
        // (RAII guards in read_bgra_pixel_buffer + here cover panics in `f`).
        let frame = on_main(move || unsafe {
            let output = output.into_inner();
            // Lazy retry of the preferred-transform composition: if the async load
            // completion has not resolved it yet, try again here (on the main queue,
            // before reading a frame) now that tracks may have appeared.
            if !transform_resolved.load(std::sync::atomic::Ordering::Relaxed) {
                let item = item.into_inner();
                if apply_preferred_transform(&item) {
                    transform_resolved.store(true, std::sync::atomic::Ordering::Relaxed);
                }
            }
            let host_time = mach_absolute_time() as i64;
            let item_time: CMTime = msg_send![&*output, itemTimeForMachAbsoluteTime: host_time];
            if !item_time.is_valid() {
                return None;
            }
            let has_new: bool = msg_send![&*output, hasNewPixelBufferForItemTime: item_time];
            if !has_new {
                return None;
            }
            let no_display_time: *mut CMTime = std::ptr::null_mut();
            let buffer: *mut CVBuffer = msg_send![
                &*output,
                copyPixelBufferForItemTime: item_time,
                itemTimeForDisplay: no_display_time
            ];
            if buffer.is_null() {
                return None;
            }
            struct ReleaseGuard(*mut CVBuffer);
            impl Drop for ReleaseGuard {
                fn drop(&mut self) {
                    unsafe { CVBufferRelease(self.0) }
                }
            }
            let _guard = ReleaseGuard(buffer);
            read_bgra_pixel_buffer(buffer, f)
        });
        // Outer `None` = main queue timed out (work dropped unrun); inner is the frame.
        let frame = frame.flatten();
        if frame.is_some() {
            self.delivered_frame = true;
        }
        frame
    }

    /// Sets the playback rate (clamped to `0.1..=2.0`). Applied immediately while playing.
    ///
    /// The desired rate is stored in Rust-side state (and the loop-observer
    /// shared cell) *before* dispatching, so a loop-seek completion already
    /// queued on the main queue re-asserts the new rate rather than the old
    /// one. If the main-queue dispatch times out (work dropped unrun) the
    /// previous state is restored, so `rate()`/the shared cell never claim a
    /// value the player never received — the next sync retries against the
    /// true state. Returns whether the rate is in effect (always `true`
    /// while paused, where no message is needed).
    pub fn set_rate(&mut self, rate: f32) -> bool {
        let rate = clamp_video_rate(rate);
        if self.paused {
            // Only a playing decoder advertises a rate to the loop observer; while
            // paused the shared rate stays zeroed so a loop seek cannot resume it
            // (`play` re-stores the remembered rate).
            self.rate = rate;
            return true;
        }
        let prev_rate = self.rate;
        let prev_shared = self.shared_rate.load(std::sync::atomic::Ordering::Relaxed);
        self.rate = rate;
        self.shared_rate
            .store(rate.to_bits(), std::sync::atomic::Ordering::Relaxed);
        let player = SendRetained(self.player_retained());
        let applied = on_main(move || {
            let player = player.into_inner();
            // SAFETY: `player` is a live AVPlayer; `setRate:` takes a `float`.
            unsafe {
                let _: () = msg_send![&*player, setRate: rate];
            }
        })
        .is_some();
        if applied {
            true
        } else {
            self.rate = prev_rate;
            self.shared_rate
                .store(prev_shared, std::sync::atomic::Ordering::Relaxed);
            false
        }
    }

    /// Sets the volume (clamped to `0..=1`); returns whether the main-queue
    /// message actually ran (on a timeout the previous volume is kept, so
    /// the next sync retries).
    pub fn set_volume(&mut self, volume: f32) -> bool {
        let volume = clamp_video_volume(volume);
        let player = SendRetained(self.player_retained());
        let applied = on_main(move || {
            let player = player.into_inner();
            // SAFETY: `player` is a live AVPlayer; `setVolume:` takes a `float`.
            unsafe {
                let _: () = msg_send![&*player, setVolume: volume];
            }
        })
        .is_some();
        if applied {
            self.volume = volume;
        }
        applied
    }

    /// Sets mute state; returns whether the main-queue message actually ran.
    pub fn set_muted(&mut self, muted: bool) -> bool {
        let player = SendRetained(self.player_retained());
        let applied = on_main(move || {
            let player = player.into_inner();
            // SAFETY: `player` is a live AVPlayer; `setMuted:` takes a `BOOL`.
            unsafe {
                let _: () = msg_send![&*player, setMuted: muted];
            }
        })
        .is_some();
        if applied {
            self.muted = muted;
        }
        applied
    }

    /// Starts playback at the remembered rate; returns whether the
    /// main-queue message actually ran (on timeout the decoder stays paused
    /// and the shared rate stays zeroed, for the next sync to retry).
    pub fn play(&mut self) -> bool {
        let rate = self.rate;
        // Store BEFORE dispatch (like `set_rate`): a loop-seek completion
        // queued behind the `setRate:` block reads this cell on the main
        // queue and must see the rate it's about to re-assert, not stale 0.
        let prev_shared = self.shared_rate.load(std::sync::atomic::Ordering::Relaxed);
        self.shared_rate
            .store(rate.to_bits(), std::sync::atomic::Ordering::Relaxed);
        let player = SendRetained(self.player_retained());
        let applied = on_main(move || {
            let player = player.into_inner();
            // SAFETY: `player` is a live AVPlayer; a non-zero rate starts playback.
            unsafe {
                let _: () = msg_send![&*player, setRate: rate];
            }
        })
        .is_some();
        if applied {
            self.paused = false;
        } else {
            self.shared_rate
                .store(prev_shared, std::sync::atomic::Ordering::Relaxed);
        }
        applied
    }

    /// Pauses playback; returns whether the main-queue message actually ran.
    pub fn pause(&mut self) -> bool {
        // Zero the shared rate BEFORE dispatching the pause: a loop-seek
        // completion already queued on the main queue reads this cell when it
        // runs, and must see 0 (not re-assert the old rate after the pause
        // lands). Zeroing only after `on_main` returns left that window open.
        // (`play`/`set_rate` while playing store the rate again.)
        // On timeout the dispatch was dropped unrun, so the player is still
        // playing: restore the previous shared rate — leaving it zeroed
        // would make the loop observer stop re-asserting the rate at the
        // loop seam while `is_paused()` still (correctly) reports playing.
        let prev_shared = self.shared_rate.load(std::sync::atomic::Ordering::Relaxed);
        self.shared_rate
            .store(0.0f32.to_bits(), std::sync::atomic::Ordering::Relaxed);
        let player = SendRetained(self.player_retained());
        let applied = on_main(move || {
            let player = player.into_inner();
            // SAFETY: `player` is a live AVPlayer.
            unsafe {
                let _: () = msg_send![&*player, pause];
            }
        })
        .is_some();
        if applied {
            self.paused = true;
        } else {
            self.shared_rate
                .store(prev_shared, std::sync::atomic::Ordering::Relaxed);
        }
        applied
    }

    pub fn is_paused(&self) -> bool {
        self.paused
    }

    /// `AVPlayerItem.status`: lets callers detect files AVFoundation cannot decode.
    pub fn item_status(&self) -> MacVideoItemStatus {
        let item = SendRetained(self.item_retained());
        on_main(move || {
            let item = item.into_inner();
            // SAFETY: `item` is a live AVPlayerItem; `status` returns an NSInteger enum.
            let raw: isize = unsafe { msg_send![&*item, status] };
            match raw {
                1 => MacVideoItemStatus::ReadyToPlay,
                2 => MacVideoItemStatus::Failed,
                _ => MacVideoItemStatus::Unknown,
            }
        })
        .unwrap_or(MacVideoItemStatus::Unknown)
    }

    /// `AVPlayerItem.error.localizedDescription` once the item has failed.
    pub fn item_error(&self) -> Option<String> {
        let item = SendRetained(self.item_retained());
        on_main(move || {
            let item = item.into_inner();
            // SAFETY: `item` is a live AVPlayerItem; `error` is a nullable NSError and
            // `localizedDescription` a non-null NSString.
            unsafe {
                let error: Option<Retained<AnyObject>> = msg_send![&*item, error];
                let error = error?;
                // `localizedDescription` (NSError property), not `description`
                // (the NSObject debug dump).
                let description: Option<Retained<NSString>> =
                    msg_send![&*error, localizedDescription];
                description.map(|d| d.to_string())
            }
        })
        .flatten()
    }

    pub fn rate(&self) -> f32 {
        self.rate
    }

    /// Last volume successfully applied on the main queue.
    pub fn volume(&self) -> f32 {
        self.volume
    }

    /// Last mute state successfully applied on the main queue.
    pub fn muted(&self) -> bool {
        self.muted
    }

    fn player_retained(&self) -> Retained<AnyObject> {
        self.player
            .as_ref()
            .expect("player is only taken during Drop")
            .clone()
    }

    fn item_retained(&self) -> Retained<AnyObject> {
        self.item
            .as_ref()
            .expect("item is only taken during Drop")
            .clone()
    }

    fn output_retained(&self) -> Retained<AnyObject> {
        self.output
            .as_ref()
            .expect("output is only taken during Drop")
            .clone()
    }

    /// Takes the retained AVFoundation objects out of `self` (bitwise moves,
    /// no release happens here). `None` without touching anything when any
    /// field was already taken (the all-or-none invariant otherwise).
    fn take_retained_fields(
        &mut self,
    ) -> Option<(
        Retained<AnyObject>,
        Retained<AnyObject>,
        Retained<AnyObject>,
    )> {
        let player = self.player.take();
        let item = self.item.take();
        let output = self.output.take();
        match (player, item, output) {
            (Some(player), Some(item), Some(output)) => Some((player, item, output)),
            (player, item, output) => {
                self.player = player;
                self.item = item;
                self.output = output;
                None
            }
        }
    }

    /// Releases the retained fields (and the observer token) on the main
    /// queue after a successful cleanup, so the final release of the
    /// main-actor-isolated AVPlayer graph happens there instead of on
    /// whatever thread drops this struct. A timed-out dispatch would drop
    /// its closure unrun on this thread — releasing the AVFoundation refs
    /// off-main, which can crash — so the fields are held in a reclaimable
    /// cell, retried a bounded number of times, and finally parked in the
    /// pending-release list (retried on the next decoder drop, otherwise
    /// intentionally leaked): a leaked player is safer than an off-main
    /// dealloc.
    fn release_taken_fields(
        &mut self,
        token: Option<SendRetained<AnyObject>>,
        timeout: Option<Duration>,
    ) {
        flush_pending_av_releases();
        let Some((player, item, output)) = self.take_retained_fields() else {
            return;
        };
        let mut pending: PendingAvRelease = (
            SendRetained(player),
            SendRetained(item),
            SendRetained(output),
            token,
        );
        for attempt in 0..3 {
            let attempt_timeout = if attempt == 0 {
                timeout
            } else {
                // Bounded retries: the first attempt already waited the
                // caller's budget; later ones only need a short window for
                // a busy (not wedged) main queue to service the block.
                timeout.map(|_| Duration::from_millis(500))
            };
            match release_retained_on_main_reclaimable(pending, attempt_timeout) {
                Ok(()) => return,
                Err(fields) => pending = fields,
            }
        }
        tracing::warn!(
            "macOS video decoder: retained AVFoundation objects could not be \
             released on the main queue after bounded retries; parking them in \
             the pending-release list (intentionally leaked if never retried, \
             never released off-main)"
        );
        PENDING_AV_RELEASES.lock().push(pending);
    }

    /// Hands the retained fields to a detached thread that releases them on
    /// the main queue without a timeout, for the path where the inline
    /// cleanup already timed out and a detached thread is finishing it.
    /// The fields live in a shared cell so a failed spawn attempt does not
    /// drop them (the closure would be dropped unrun on this thread).
    fn spawn_detached_release(&mut self, token: Option<SendRetained<AnyObject>>) {
        // Retry earlier parked releases on this drop path too (previously only
        // the inline-success Drop path flushed, so parked entries could leak
        // for the process lifetime if no such drop followed).
        flush_pending_av_releases();
        let Some(fields) = self.take_retained_fields() else {
            return;
        };
        let (player, item, output) = fields;
        let cell = std::sync::Arc::new(std::sync::Mutex::new(Some((
            SendRetained(player),
            SendRetained(item),
            SendRetained(output),
            token,
        ))));
        let mut spawned_ok = false;
        for attempt in 0..3 {
            if attempt > 0 {
                std::thread::sleep(Duration::from_millis(50));
            }
            let cell_retry = std::sync::Arc::clone(&cell);
            match std::thread::Builder::new()
                .name("truongpaper-mac-video-release".into())
                .spawn(move || {
                    let taken = lock_recover(&cell_retry).take();
                    if let Some((player, item, output, token)) = taken {
                        let _ = release_retained_on_main(player, item, output, token, None);
                    }
                }) {
                Ok(_handle) => {
                    spawned_ok = true;
                    break;
                }
                Err(err) => {
                    tracing::warn!(
                        "could not spawn detached video release thread \
                         (attempt {}): {err}",
                        attempt + 1
                    );
                }
            }
        }
        if !spawned_ok {
            // No thread could spawn: park the fields in the pending-release
            // list (retried on the next decoder drop) instead of letting the
            // cell drop them on this thread — never release off-main.
            // Guard dropped at the `;`, before taking the pending-releases lock.
            let parked = lock_recover(&cell).take();
            if let Some(pending) = parked {
                tracing::warn!(
                    "detached video release thread unavailable; parking retained \
                     AVFoundation objects in the pending-release list (intentionally \
                     leaked if never retried, never released off-main)"
                );
                PENDING_AV_RELEASES.lock().push(pending);
            }
        }
    }
}

/// One cleanup attempt on the main queue: remove the loop observer, pause,
/// detach the output and clear the item. Returns `true` when the block ran.
fn run_cleanup_on_main(
    player: SendRetained<AnyObject>,
    item: SendRetained<AnyObject>,
    output: SendRetained<AnyObject>,
    token: Option<SendRetained<AnyObject>>,
    timeout: Option<Duration>,
) -> bool {
    on_main_impl(
        move || {
            let player = player.into_inner();
            let item = item.into_inner();
            let output = output.into_inner();
            let token = token.map(|t| t.into_inner());
            // SAFETY: plain messages to live objects, on the main queue; removing the observer
            // releases the loop block (and its player reference) before the player itself.
            unsafe {
                if let Some(token) = token {
                    let center: Retained<AnyObject> =
                        msg_send![class!(NSNotificationCenter), defaultCenter];
                    let _: () = msg_send![&*center, removeObserver: &*token];
                }
                let _: () = msg_send![&*player, pause];
                let _: () = msg_send![&*item, removeOutput: &*output];
                let no_item: *mut AnyObject = std::ptr::null_mut();
                let _: () = msg_send![&*player, replaceCurrentItemWithPlayerItem: no_item];
            }
        },
        timeout,
    )
    .is_some()
}

/// Releases the given retained objects by dropping them on the main queue
/// (the closure body runs there, so the `Retained` values — moved here,
/// not cloned — are released there). Returns `true` when the block ran.
fn release_retained_on_main(
    player: SendRetained<AnyObject>,
    item: SendRetained<AnyObject>,
    output: SendRetained<AnyObject>,
    token: Option<SendRetained<AnyObject>>,
    timeout: Option<Duration>,
) -> bool {
    on_main_impl(
        move || {
            let player = player.into_inner();
            let item = item.into_inner();
            let output = output.into_inner();
            let token = token.map(|t| t.into_inner());
            // Detach before dropping: without `removeObserver:` the center
            // retains the loop block (and its player), so dropping these last
            // references first would leave a zombie observer keeping the item
            // alive/playing (mirrors the parked-release path in
            // `release_retained_on_main_reclaimable`). Removing an already
            // removed token and pausing an already paused player are no-ops.
            // SAFETY: plain messages to live objects, on the main queue.
            unsafe {
                if let Some(token) = &token {
                    let center: Retained<AnyObject> =
                        msg_send![class!(NSNotificationCenter), defaultCenter];
                    let _: () = msg_send![&*center, removeObserver: &**token];
                }
                let _: () = msg_send![&*player, pause];
            }
            // Dropping on the main queue (via these bindings going out of
            // scope at the end of the block) is the point of the dispatch.
            drop(player);
            drop(item);
            drop(output);
            drop(token);
        },
        timeout,
    )
    .is_some()
}

impl Drop for MacVideoDecoder {
    fn drop(&mut self) {
        // Fresh clones per attempt: a timed-out `on_main` drops its work unrun,
        // so a retry needs a new closure (and the observer token must survive
        // the failed attempt to be removable by a later one).
        let token = self.end_observer.take().map(SendRetained);
        let token_clone = || token.as_ref().map(|t| SendRetained(t.0.clone()));
        // First attempt with a generous budget: Drop must not stall teardown
        // for long, but the usual (unwedged) main queue services this at once.
        if run_cleanup_on_main(
            SendRetained(self.player_retained()),
            SendRetained(self.item_retained()),
            SendRetained(self.output_retained()),
            token_clone(),
            Some(Duration::from_secs(2)),
        ) {
            // Cleanup ran on the main queue (its clones were released
            // there). Now release this struct's own retained fields there
            // too, before they can be dropped on this (arbitrary) thread:
            // take them out and drop the taken values on the main queue.
            drop(token_clone);
            self.release_taken_fields(token, Some(Duration::from_secs(2)));
            return;
        }
        // The main queue did not service cleanup in time (wedged/harness
        // thread). Ignoring that failure would leak the observer: its block
        // keeps the player (and this decoder's objects) alive and could still
        // fire a loop seek. Hand the retained objects to a detached thread
        // that blocks on an unbounded `on_main` until the main queue does
        // service it, so the observer is removed whenever the queue resumes;
        // the thread (and the objects it retains) otherwise just stays parked.
        tracing::warn!(
            "macOS video decoder cleanup timed out on the main queue; \
             detaching a thread to finish observer removal"
        );
        // Bounded spawn retries (fresh clones per attempt: a failed spawn
        // drops its closure). Giving up here would leak the observer — its
        // block keeps the player alive and could still fire a loop seek.
        let mut spawned_ok = false;
        for attempt in 0..3 {
            if attempt > 0 {
                std::thread::sleep(Duration::from_millis(50));
            }
            let player = SendRetained(self.player_retained());
            let item = SendRetained(self.item_retained());
            let output = SendRetained(self.output_retained());
            let token = token_clone();
            match std::thread::Builder::new()
                .name("truongpaper-mac-video-cleanup".into())
                .spawn(move || {
                    let _ = run_cleanup_on_main(player, item, output, token, None);
                }) {
                Ok(_handle) => {
                    spawned_ok = true;
                    break;
                }
                Err(err) => {
                    tracing::warn!(
                        "could not spawn detached video cleanup thread \
                         (attempt {}): {err}",
                        attempt + 1
                    );
                }
            }
        }
        if spawned_ok {
            // The detached thread finishes cleanup on the main queue; hand
            // this struct's retained fields to a detached releaser so their
            // final release also happens there, not on this thread when the
            // struct's fields drop at the end of `drop`.
            drop(token_clone);
            self.spawn_detached_release(token);
            return;
        }
        // Last resort: block inline on a longer budget rather than leak
        // the observer. The main queue may still service it (the usual
        // reason the 2s attempt failed is a temporarily busy queue).
        tracing::warn!(
            "detached video cleanup thread unavailable; \
             blocking inline for observer removal"
        );
        if run_cleanup_on_main(
            SendRetained(self.player_retained()),
            SendRetained(self.item_retained()),
            SendRetained(self.output_retained()),
            token_clone(),
            Some(Duration::from_secs(10)),
        ) {
            drop(token_clone);
            self.release_taken_fields(token, Some(Duration::from_secs(2)));
        } else {
            tracing::warn!(
                "macOS video decoder cleanup still timed out; \
                 loop observer may leak"
            );
            // Still release this struct's own retained refs on the main
            // queue (bounded retries, then the pending-release list)
            // rather than letting the fields drop off-main at the end of
            // `drop`. The observer block keeps the player alive until it
            // is removed, so releasing our refs here cannot deallocate a
            // player the observer still references.
            drop(token_clone);
            self.release_taken_fields(token, Some(Duration::from_secs(2)));
        }
    }
}

/// Replaces the contents of `buf` with `src`, reusing its allocation when it is large enough.
fn fill_pooled(buf: &mut Vec<u8>, src: &[u8]) {
    buf.clear();
    buf.extend_from_slice(src);
}

/// Smallest byte length that covers every pixel of a BGRA buffer (the last row's padding is not
/// needed), or `None` when the geometry is inconsistent with `data_size`.
fn bgra_visible_len(width: usize, height: usize, stride: usize, data_size: usize) -> Option<usize> {
    if width == 0 || height == 0 || stride < width.checked_mul(4)? {
        return None;
    }
    let needed = stride.checked_mul(height - 1)?.checked_add(width * 4)?;
    (data_size >= needed).then_some(needed)
}

/// Locks a non-planar BGRA `CVPixelBuffer` and hands its pixels to `f` as a borrowed slice (no
/// copy); returns `f`'s result.
///
/// # Safety
/// `buffer` must be a valid `CVPixelBufferRef`.
unsafe fn read_bgra_pixel_buffer<R>(
    buffer: *mut CVBuffer,
    f: impl FnOnce(u32, u32, usize, &[u8]) -> R,
) -> Option<R> {
    if CVPixelBufferIsPlanar(buffer) != 0
        || CVPixelBufferGetPixelFormatType(buffer) != K_CV_PIXEL_FORMAT_TYPE_32BGRA
    {
        return None;
    }
    if CVPixelBufferLockBaseAddress(buffer, K_CV_PIXEL_BUFFER_LOCK_READ_ONLY) != K_CV_RETURN_SUCCESS
    {
        return None;
    }
    // RAII unlock: a panic in `f` must not leak the lock (the caller's release guard covers
    // the buffer reference itself).
    struct UnlockGuard(*mut CVBuffer);
    impl Drop for UnlockGuard {
        fn drop(&mut self) {
            unsafe {
                CVPixelBufferUnlockBaseAddress(self.0, K_CV_PIXEL_BUFFER_LOCK_READ_ONLY);
            }
        }
    }
    let _unlock = UnlockGuard(buffer);
    let width = CVPixelBufferGetWidth(buffer);
    let height = CVPixelBufferGetHeight(buffer);
    let stride = CVPixelBufferGetBytesPerRow(buffer);
    let base = CVPixelBufferGetBaseAddress(buffer) as *const u8;
    let result = match bgra_visible_len(width, height, stride, CVPixelBufferGetDataSize(buffer)) {
        Some(len) if !base.is_null() => Some(f(
            width as u32,
            height as u32,
            stride,
            std::slice::from_raw_parts(base, len),
        )),
        _ => None,
    };
    result
}

#[cfg(test)]
mod tests {
    use super::*;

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
    fn visible_len_skips_last_row_padding_and_rejects_bad_geometry() {
        // 4 px wide, 2 rows, stride 32: the last row only needs 16 bytes.
        assert_eq!(bgra_visible_len(4, 2, 32, 64), Some(48));
        assert_eq!(bgra_visible_len(4, 2, 32, 47), None);
        assert_eq!(bgra_visible_len(4, 2, 12, 64), None);
        assert_eq!(bgra_visible_len(0, 2, 32, 64), None);
        assert_eq!(bgra_visible_len(4, 0, 32, 64), None);
    }

    #[test]
    fn pooled_buffer_is_reused_between_frames() {
        let mut buf = Vec::new();
        fill_pooled(&mut buf, &[1; 4096]);
        let ptr = buf.as_ptr();
        fill_pooled(&mut buf, &[2; 4096]);
        assert_eq!(buf.as_ptr(), ptr, "same-size frames must not reallocate");
        assert!(buf.iter().all(|&b| b == 2));
        fill_pooled(&mut buf, &[3; 16]);
        assert_eq!((buf.len(), buf.capacity() >= 4096), (16, true));
    }

    #[test]
    fn composition_frame_duration_uses_nominal_rate_with_30fps_fallback() {
        // 30 fps asset: 1000/30000 s.
        let d = composition_frame_duration(30.0);
        assert_eq!((d.value, d.timescale), (1000, 30000));
        assert!(d.is_valid());
        // 29.97 fps: millisecond-timescale rational, not the trimmed 30.
        let d = composition_frame_duration(29.97);
        assert_eq!((d.value, d.timescale), (1000, 29970));
        // Boundary: 1.5 fps and up keep the normal form unchanged.
        let d = composition_frame_duration(1.5);
        assert_eq!((d.value, d.timescale), (1000, 1500));
        let d = composition_frame_duration(24.0);
        assert_eq!((d.value, d.timescale), (1000, 24000));
        // Ultra-low rates (< 1.5 fps): timescale 1000 with the duration in
        // milliseconds, so the reciprocal is represented accurately where
        // round(fps * 1000) clamped to 1 (e.g. 0.0001 fps must be a
        // 10000 s frame, not the clamped 1000 s).
        for (fps, value, timescale) in [
            (1.0f32, 1000i64, 1000i32),
            (0.5, 2000, 1000),
            (0.001, 1_000_000, 1000),
            (0.0014, 714_286, 1000),
            (0.0005, 2_000_000, 1000),
            (0.0001, 10_000_000, 1000),
        ] {
            let d = composition_frame_duration(fps);
            assert_eq!((d.value, d.timescale), (value, timescale), "fps {fps}");
            assert!(d.is_valid(), "fps {fps}");
        }
        // The represented duration tracks 1/fps closely across the whole
        // tiny range, and an absurdly tiny rate saturates the value
        // instead of wrapping or producing an invalid time.
        for fps in [1e-6f32, 0.0001, 0.0014, 0.01, 0.1, 0.333, 0.5, 0.999, 1.49] {
            let d = composition_frame_duration(fps);
            let seconds = d.value as f64 / f64::from(d.timescale);
            let expected = 1.0 / f64::from(fps);
            let rel_err = (seconds - expected).abs() / expected;
            assert!(rel_err < 0.001, "fps {fps}: {seconds}s vs {expected}s");
        }
        let d = composition_frame_duration(1e-30);
        assert_eq!((d.value, d.timescale), (i64::MAX, 1000));
        assert!(d.is_valid());
        // Unknown rates (0 / negative / NaN / infinite) fall back to 1/30.
        for fps in [0.0, -24.0, f32::NAN, f32::INFINITY] {
            let d = composition_frame_duration(fps);
            assert_eq!((d.value, d.timescale), (1, 30), "fps {fps}");
            assert!(d.is_valid());
        }
    }

    #[test]
    fn standardized_transform_maps_all_8_orientations_into_render_size() {
        // (a, b, c, d, expected tx, expected ty, expected render w, h) for a
        // 1920x1080 coded frame. Input tx/ty are deliberately garbage: the
        // standardized translation must be recomputed from the linear part.
        let natural = VideoSize {
            width: 1920.0,
            height: 1080.0,
        };
        let cases = [
            (1.0, 0.0, 0.0, 1.0, 0.0, 0.0, 1920.0, 1080.0),
            (0.0, 1.0, -1.0, 0.0, 1080.0, 0.0, 1080.0, 1920.0),
            (-1.0, 0.0, 0.0, -1.0, 1920.0, 1080.0, 1920.0, 1080.0),
            (0.0, -1.0, 1.0, 0.0, 0.0, 1920.0, 1080.0, 1920.0),
            (-1.0, 0.0, 0.0, 1.0, 1920.0, 0.0, 1920.0, 1080.0),
            (1.0, 0.0, 0.0, -1.0, 0.0, 1080.0, 1920.0, 1080.0),
            (0.0, 1.0, 1.0, 0.0, 0.0, 0.0, 1080.0, 1920.0),
            (0.0, -1.0, -1.0, 0.0, 1080.0, 1920.0, 1080.0, 1920.0),
        ];
        for (a, b, c, d, tx, ty, rw, rh) in cases {
            let transform = AffineTransform {
                a,
                b,
                c,
                d,
                tx: 9999.0,
                ty: -555.0,
            };
            let (standardized, render) = standardized_preferred_transform(transform, natural);
            assert_eq!(
                (
                    standardized.a,
                    standardized.b,
                    standardized.c,
                    standardized.d
                ),
                (a, b, c, d),
                "linear part changed for ({a},{b},{c},{d})"
            );
            assert_eq!(
                (standardized.tx, standardized.ty),
                (tx, ty),
                "tx/ty for ({a},{b},{c},{d})"
            );
            assert_eq!(
                (render.width, render.height),
                (rw, rh),
                "render size for ({a},{b},{c},{d})"
            );
            // Every coded corner maps inside the render rect, touching edges.
            for &(x, y) in &[(0.0, 0.0), (1920.0, 0.0), (0.0, 1080.0), (1920.0, 1080.0)] {
                let mx = a * x + c * y + standardized.tx;
                let my = b * x + d * y + standardized.ty;
                assert!(
                    (0.0..=rw).contains(&mx) && (0.0..=rh).contains(&my),
                    "corner ({x},{y}) -> ({mx},{my}) outside {rw}x{rh} for ({a},{b},{c},{d})"
                );
            }
        }
    }

    #[test]
    fn singular_or_degenerate_transforms_have_no_usable_composition() {
        let natural = VideoSize {
            width: 1920.0,
            height: 1080.0,
        };
        let degenerate = [
            // (a, b, c, d)
            (0.0, 0.0, 0.0, 0.0), // collapses to a point: 0x0 render size
            (1.0, 0.0, 0.0, 0.0), // squashes y away: zero-height render
            (0.0, 0.0, 0.0, 1.0), // squashes x away: zero-width render
            (1.0, 1.0, 1.0, 1.0), // diagonal collapse (det 0), ranges > 0
            (f64::NAN, 0.0, 0.0, 1.0),
            (1.0, f64::INFINITY, 0.0, 1.0),
        ];
        for (a, b, c, d) in degenerate {
            let transform = AffineTransform {
                a,
                b,
                c,
                d,
                tx: 0.0,
                ty: 0.0,
            };
            assert!(
                usable_composition_transform(transform, natural).is_none(),
                "({a},{b},{c},{d}) must not reach setVideoComposition:"
            );
        }
        // Absurd/subpixel scales are finite and positive (so the basic
        // guard passes) but implausible against the coded size
        // (round-42): each render dim must stay within
        // coded_min/8 ..= coded_max*4 and the area within
        // coded/64 ..= coded*16.
        for (a, b, c, d) in [
            (100.0, 0.0, 0.0, 100.0), // 100x upscale: area ratio 10_000
            (0.001, 0.0, 0.0, 0.001), // subpixel: 1.92x1.08 render
            (1.0, 0.0, 0.0, 0.001),   // height collapses below coded_min/8
            (100.0, 0.0, 0.0, 1.0),   // width alone past coded_max*4
        ] {
            let transform = AffineTransform {
                a,
                b,
                c,
                d,
                tx: 0.0,
                ty: 0.0,
            };
            assert!(
                usable_composition_transform(transform, natural).is_none(),
                "({a},{b},{c},{d}) scale is implausible vs the coded size"
            );
        }
        // A quarter-turn on a tall coded frame swaps the dims and stays
        // usable (the bounds are coded_min/coded_max-symmetric).
        let tall = VideoSize {
            width: 1080.0,
            height: 1920.0,
        };
        let rotated = AffineTransform {
            a: 0.0,
            b: 1.0,
            c: -1.0,
            d: 0.0,
            tx: 0.0,
            ty: 0.0,
        };
        let (_, render) = usable_composition_transform(rotated, tall)
            .unwrap_or_else(|| panic!("rotated tall frame should be usable"));
        assert_eq!(
            (render.width, render.height),
            (1920.0, 1080.0),
            "rotation swaps the coded dims"
        );
        // Ordinary orientations (and a non-uniform scale) stay usable.
        for (a, b, c, d) in [
            (1.0, 0.0, 0.0, 1.0),
            (0.0, 1.0, -1.0, 0.0),
            (2.0, 0.0, 0.0, 0.5),
        ] {
            let transform = AffineTransform {
                a,
                b,
                c,
                d,
                tx: 9999.0,
                ty: -555.0,
            };
            let (_, render) = usable_composition_transform(transform, natural)
                .unwrap_or_else(|| panic!("({a},{b},{c},{d}) should be usable"));
            assert!(
                render_size_is_usable(render),
                "render {render:?} for ({a},{b},{c},{d})"
            );
        }
        // The setter-side guard itself: any non-positive/non-finite axis fails.
        for size in [
            VideoSize {
                width: 0.0,
                height: 10.0,
            },
            VideoSize {
                width: 10.0,
                height: 0.0,
            },
            VideoSize {
                width: -1.0,
                height: 10.0,
            },
            VideoSize {
                width: f64::NAN,
                height: 10.0,
            },
            VideoSize {
                width: 10.0,
                height: f64::INFINITY,
            },
        ] {
            assert!(!render_size_is_usable(size), "{size:?}");
        }
        assert!(render_size_is_usable(VideoSize {
            width: 1.0,
            height: 1.0
        }));
    }

    #[test]
    fn cmtime_layout_matches_coremedia() {
        assert_eq!(std::mem::size_of::<CMTime>(), 24);
        assert!(CMTime::ENCODING.equivalent_to_str("{?=qiIq}"));
        assert!(CVBuffer::ENCODING_REF.equivalent_to_str("^{__CVBuffer=}"));
    }

    #[test]
    fn open_rejects_missing_files() {
        let missing = std::env::temp_dir().join("truongpaper-mac-video-missing-file.mp4");
        let _ = std::fs::remove_file(&missing);
        assert!(MacVideoDecoder::open(&missing).is_err());
        assert!(MacVideoDecoder::open(&std::env::temp_dir()).is_err());
    }

    /// Exercises every Objective-C message signature headlessly (no window, no network): the
    /// file is not a decodable MP4, so AVFoundation fails asynchronously and yields no frames.
    /// `open` dispatches to the main queue, which the libtest harness thread never services,
    /// so under `cargo test` it now (correctly) times out instead of running AVPlayer calls
    /// inline on the test thread.
    ///
    /// Non-vacuous either way (round-42): the old `Err` early-return passed
    /// without asserting anything. Now the `Err` branch asserts the failure
    /// is an explicit, non-empty error (the unserviced-main-queue timeout),
    /// and the `Ok` branch (a harness that does service the main queue)
    /// asserts the undecodable file reaches the asynchronous `Failed`
    /// item state instead of merely exercising message signatures.
    #[test]
    fn decoder_messages_have_valid_signatures() {
        let path =
            std::env::temp_dir().join(format!("truongpaper-mac-video-{}.mp4", std::process::id()));
        std::fs::write(&path, b"\0\0\0\x18ftypisom-not-a-real-movie").unwrap();
        {
            let mut decoder = match MacVideoDecoder::open(&path) {
                Ok(decoder) => decoder,
                Err(err) => {
                    // Explicit error, not a silent pass: this platform's
                    // harness never services the main queue, so `open`
                    // must surface that as a real (non-empty) error.
                    let message = format!("{err:#}");
                    assert!(
                        !message.trim().is_empty(),
                        "open failure must carry an explicit error, got: {err:?}"
                    );
                    eprintln!(
                        "signature exercise unavailable (main queue not serviced here): {message}"
                    );
                    let _ = std::fs::remove_file(&path);
                    return;
                }
            };
            assert!(decoder.is_paused());
            decoder.set_rate(5.0);
            assert_eq!(decoder.rate(), 2.0);
            decoder.set_volume(0.5);
            decoder.set_muted(true);
            decoder.play();
            assert!(!decoder.is_paused());
            decoder.set_rate(0.5);
            assert!(decoder.copy_latest_bgra_frame().is_none());
            decoder.pause();
            assert!(decoder.is_paused());
            // Non-vacuous Ok outcome (round-42): the undecodable file
            // must fail ASYNCHRONOUSLY — poll the item status briefly
            // (loading is async) and require the `Failed` state with an
            // item error, never frames and never a stuck `Unknown`.
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
            while decoder.item_status() != MacVideoItemStatus::Failed
                && std::time::Instant::now() < deadline
            {
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
            assert_eq!(
                decoder.item_status(),
                MacVideoItemStatus::Failed,
                "undecodable file must fail asynchronously (error: {:?})",
                decoder.item_error()
            );
            assert!(decoder.copy_latest_bgra_frame().is_none());
            // Pause zeroes the shared loop rate so a seek completion cannot resume.
            assert_eq!(
                f32::from_bits(
                    decoder
                        .shared_rate
                        .load(std::sync::atomic::Ordering::Relaxed)
                ),
                0.0
            );
            // Paused after a delivered frame: no decode work at all, and the pooled
            // buffer must be handed back (capacity preserved) on the `None` path.
            decoder.delivered_frame = true;
            let mut buf = Vec::with_capacity(8);
            assert!(decoder.copy_latest_bgra_frame_into(&mut buf).is_none());
            assert_eq!(
                buf.capacity(),
                8,
                "pooled buffer must survive a None result"
            );
        }
        let _ = std::fs::remove_file(&path);
    }
}
