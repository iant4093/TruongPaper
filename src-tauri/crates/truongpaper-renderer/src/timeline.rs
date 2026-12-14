//! Keyframe property animations (the editor's "timeline" animations).
//!
//! A scene property can carry an `"animation"` next to its `"value"`:
//!
//! ```json
//! "alpha": { "value": 1.0, "animation": {
//!     "c0": [ { "frame": 0, "value": 0, "back": {..}, "front": {..} }, ... ],
//!     "options": { "fps": 30, "length": 150, "mode": "single", "startpaused": true } } }
//! ```
//!
//! `c0`, `c1`, `c2` are the x/y/z channels (scalars use `c0` only). While an animation exists the
//! property's live value is the animation sample, not `value` (Wallpaper Engine shows `value` only
//! in the editor). Semantics implemented here:
//! - `mode`: `"loop"` wraps, `"mirror"` ping-pongs, `"single"` plays once and holds the last key,
//!   `"timeofday"` maps the local time of day onto the timeline length.
//! - `startpaused`: the animation waits for a script `play()`, so it holds frame 0
//!   (see [`Timeline::play`] / [`Timeline::pause`] / [`Timeline::set_frame`]).
//! - Between keys the value follows a cubic Bezier through each key's `front` / `back` handle.
//!   In WE's stored form a handle's `x` spans half a segment (front control at
//!   `0.5 * front_x`, back control at `1 + 0.5 * back_x`) and its `y` is a value offset
//!   from its key. A disabled handle is stored as `(0, 0)` at its key, so the control
//!   point is the key point itself. The curve parameter is solved numerically for the
//!   segment's time fraction. A key flagged `step` holds the previous key's value until
//!   its own frame, then jumps.
//! - `wraploop`: a looping segment blends the last key back into the first across the wrap.
//! - `relative` (timeline option or per-key): key values are offsets from the property's bound
//!   base value, applied by [`Timeline::sample_with_base`].
use crate::json::Value;

#[derive(Debug, Clone, Copy, PartialEq)]
struct Key {
    frame: f32,
    value: f32,
    front_x: f32,
    front_y: f32,
    front_enabled: bool,
    back_x: f32,
    back_y: f32,
    back_enabled: bool,
    relative: bool,
    /// `step` key: the segment ending here holds the previous value until this frame.
    step: bool,
}

/// Play/pause clock state (interior mutability so the `&self` sampling API can
/// support script `play()`/`pause()`/`setFrame()` after a `startpaused` load).
#[derive(Debug, Clone, Copy, PartialEq)]
struct PlayState {
    playing: bool,
    /// Once play/pause/set_frame has been called, sampling is stateful-clock based
    /// instead of a pure function of the seconds argument.
    stateful: bool,
    /// Effective seconds currently shown while paused (frozen). `None`
    /// until a sample (or a pause/set with a value) establishes one: a
    /// finite `0.0` default made `pause()` before the first TimeOfDay
    /// sample freeze at midnight instead of falling back to the sampled
    /// wall-clock frame.
    frozen: Option<f32>,
    /// Exact integer frame index shown while paused (when the paused
    /// frame was integral): the paused TimeOfDay path reads this
    /// verbatim instead of recomputing `frozen_seconds * fps` in f32,
    /// whose roundtrip through seconds drifts for large frames.
    frozen_frame: Option<i64>,
    /// True while `frozen_frame` is the exact frame recorded by the
    /// last `set_frame`/`pause` and no PLAYING sample has consumed
    /// or advanced past it: `pause()` then preserves it verbatim
    /// instead of recomputing from the f32 offset seconds.
    frozen_frame_held_exact: bool,
    /// Accumulated effective seconds while playing, in f64: the
    /// f32 field lost precision on every sample's roundtrip (each
    /// `offset as f64 + delta` was cast back to f32), so a long
    /// playing timeline drifted off its exact accumulated time.
    offset: f64,
    /// Last `seconds` argument seen (NaN before the first sample).
    last: f32,
    /// Last frame actually shown by a playing TimeOfDay sample (NaN before
    /// the first): `pause()` freezes there instead of recomputing from the
    /// system clock, which need not be the host wall clock the sample used.
    last_wall_frame: f32,
}

/// Exact integer frame index for an integral frame value, else `None`
/// (fractional frames keep the seconds roundtrip, which is exact
/// enough below the magnitudes where the roundtrip drifts). The value
/// is capped at `cap64` (the timeline length for TimeOfDay holds) and
/// indices at/above 2^63 return `None` instead of saturating to
/// `i64::MAX` (which reads back as 2^63 in f64 and poisoned the held
/// frame): the seconds fallback then clamps to the length itself.
fn exact_frame_index(frame64: f64, cap64: f64) -> Option<i64> {
    if !frame64.is_finite() || frame64.fract() != 0.0 {
        return None;
    }
    let capped = frame64.clamp(0.0, cap64);
    if capped.is_finite()
        && capped.fract() == 0.0
        && capped < 9_223_372_036_854_775_808.0
        && capped >= -9_223_372_036_854_775_808.0
    {
        Some(capped as i64)
    } else {
        None
    }
}

impl Key {
    /// A channel with no keys: samples as NaN so consumers keep that slot's current value
    /// instead of shifting a later channel into it.
    fn missing() -> Self {
        Self {
            frame: 0.0,
            value: f32::NAN,
            front_x: 0.0,
            front_y: 0.0,
            front_enabled: false,
            back_x: 0.0,
            back_y: 0.0,
            back_enabled: false,
            relative: false,
            step: false,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TimelineMode {
    Loop,
    Mirror,
    Single,
    TimeOfDay,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Timeline {
    channels: Vec<Vec<Key>>,
    pub fps: f32,
    /// Length in frames.
    pub length: f32,
    pub mode: TimelineMode,
    pub start_paused: bool,
    /// Key values are offsets from the bound base value (see [`Timeline::sample_with_base`]).
    pub relative: bool,
    /// Loop mode blends the last key back into the first instead of jumping.
    pub wrap_loop: bool,
    play_state: std::cell::Cell<PlayState>,
}

fn handle_parts(v: Option<&Value>) -> (bool, f32, f32) {
    match v {
        // A present handle without an `enabled` flag counts as enabled (older files).
        Some(h) => {
            let enabled = h.get("enabled").and_then(Value::as_bool).unwrap_or(true);
            if !enabled {
                // Disabled handle coordinates are never read by the
                // sampler, so an overflowing x/y (finite f64, infinite
                // f32) must not invalidate the whole key: sanitise them
                // to 0 independently of key validity. (Enabled handles
                // keep the overflow, and the key filter below drops
                // those keys as before.)
                (false, 0.0, 0.0)
            } else {
                (
                    true,
                    h.get("x").and_then(Value::as_f64).unwrap_or(0.0) as f32,
                    h.get("y").and_then(Value::as_f64).unwrap_or(0.0) as f32,
                )
            }
        }
        None => (false, 0.0, 0.0),
    }
}

fn bool_option(v: Option<&Value>, key: &str) -> bool {
    v.and_then(|o| o.get(key))
        .and_then(Value::as_bool)
        .unwrap_or(false)
}

/// Most keys retained per channel at parse: a crafted animation with
/// millions of key entries otherwise materialised unbounded key
/// vecs (and paid a linear segment scan per sample). Excess valid
/// keys are truncated in authored order at the cap, consistent with
/// the scene-wide frame budgets elsewhere (cf. the 2M total-frame cap
/// in the puppet parser).
pub const MAX_TIMELINE_KEYS_PER_CHANNEL: usize = 1_000_000;

impl Timeline {
    /// Parses the `animation` object of a bound property; `None` when it has no usable keys.
    pub fn parse(anim: &Value) -> Option<Self> {
        let mut parsed: Vec<Option<Vec<Key>>> = Vec::new();
        for c in ["c0", "c1", "c2", "c3"] {
            let keys: Option<Vec<Key>> = anim.get(c).and_then(Value::as_array).map(|arr| {
                arr.iter()
                    .filter_map(|k| {
                        let (front_enabled, front_x, front_y) = handle_parts(k.get("front"));
                        let (back_enabled, back_x, back_y) = handle_parts(k.get("back"));
                        Some(Key {
                            frame: k.get("frame")?.as_f64()? as f32,
                            value: k.get("value")?.as_f64()? as f32,
                            front_x,
                            front_y,
                            front_enabled,
                            back_x,
                            back_y,
                            back_enabled,
                            relative: k.get("relative").and_then(Value::as_bool).unwrap_or(false),
                            step: k.get("step").and_then(Value::as_bool).unwrap_or(false),
                        })
                    })
                    .filter(|k| {
                        k.frame.is_finite()
                            && k.value.is_finite()
                            && k.front_x.is_finite()
                            && k.front_y.is_finite()
                            && k.back_x.is_finite()
                            && k.back_y.is_finite()
                    })
                    .take(MAX_TIMELINE_KEYS_PER_CHANNEL)
                    .collect()
            });
            match keys {
                Some(mut keys) if !keys.is_empty() => {
                    keys.sort_by(|a, b| a.frame.total_cmp(&b.frame));
                    parsed.push(Some(keys));
                }
                // A missing/empty channel does not end the parse: later channels keep
                // their slots (padded with a NaN channel below).
                _ => parsed.push(None),
            }
        }
        while parsed.last().is_some_and(Option::is_none) {
            parsed.pop();
        }
        if parsed.is_empty() {
            return None;
        }
        let channels: Vec<Vec<Key>> = parsed
            .into_iter()
            .map(|c| c.unwrap_or_else(|| vec![Key::missing()]))
            .collect();
        let opts = anim.get("options");
        let num = |k: &str| {
            opts.and_then(|o| o.get(k))
                .and_then(Value::as_f64)
                .map(|v| v as f32)
                .filter(|v| v.is_finite() && *v > 0.0)
        };
        let last_key = channels
            .iter()
            .filter_map(|c| c.last())
            .map(|k| k.frame)
            .fold(0.0f32, f32::max);
        let mode_raw = opts
            .and_then(|o| o.get("mode"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_ascii_lowercase();
        let mode_norm: String = mode_raw
            .chars()
            .filter(|c| c.is_ascii_alphanumeric())
            .collect();
        let mode = match mode_norm.as_str() {
            "single" => TimelineMode::Single,
            "mirror" => TimelineMode::Mirror,
            _ if mode_norm.contains("time") && mode_norm.contains("day") => TimelineMode::TimeOfDay,
            _ if mode_norm == "timeofday" || mode_norm == "daytime" => TimelineMode::TimeOfDay,
            _ => TimelineMode::Loop,
        };
        let relative = bool_option(opts, "relative") || bool_option(Some(anim), "relative");
        let wrap_loop = bool_option(opts, "wraploop") || bool_option(Some(anim), "wraploop");
        let explicit_length = num("length");
        let length = explicit_length.unwrap_or_else(|| last_key.max(1.0));
        let start_paused = opts
            .and_then(|o| o.get("startpaused"))
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let mut channels = channels;
        // WE wraploop load fix-up (only with an explicit length, which defines the
        // wrap point): drop keys past the length, make the key at the length carry
        // the first key's value, and give that synthetic/overwritten end key a back
        // handle of `-first.front` so the wrap segment is continuous.
        // The wraploop fix-up rewrites keys around the wrap point, which only exists
        // in Loop mode; Single/Mirror/TimeOfDay timelines keep their keys untouched.
        if wrap_loop && mode == TimelineMode::Loop {
            if let Some(len) = explicit_length {
                for keys in &mut channels {
                    if keys.first().is_none_or(|k| k.value.is_nan()) {
                        continue;
                    }
                    let original = keys.clone();
                    keys.retain(|k| k.frame <= len);
                    if keys.is_empty() {
                        *keys = original;
                        continue;
                    }
                    let first = keys[0];
                    // The length key is a full clone of the first key (front handles,
                    // step flag and all), adjusted in place — copying only value/back
                    // left the overwritten key's own front handle/step/frame data.
                    let mut end_key = first;
                    end_key.frame = len;
                    end_key.value = first.value;
                    end_key.back_x = -first.front_x;
                    end_key.back_y = -first.front_y;
                    end_key.back_enabled = first.front_enabled;
                    // Every duplicate key sitting at the length takes the
                    // end-key value (overwriting only the last left the
                    // earlier duplicates holding stale values at the
                    // wrap point, which sampling then picked up first).
                    let mut replaced = false;
                    for last in keys.iter_mut() {
                        if last.frame == len {
                            *last = end_key;
                            replaced = true;
                        }
                    }
                    if !replaced {
                        keys.push(end_key);
                    }
                }
            }
        }
        Some(Self {
            channels,
            fps: num("fps").unwrap_or(30.0),
            length,
            mode,
            start_paused,
            relative,
            wrap_loop,
            play_state: std::cell::Cell::new(PlayState {
                playing: !start_paused,
                stateful: false,
                // A start-paused timeline holds frame 0 before any
                // sample: record that frozen frame at construction so
                // a non-finite `set_frame` on the never-sampled
                // timeline holds 0 instead of falling through to the
                // TimeOfDay wall-clock branch (which froze at *now*).
                frozen: if start_paused && length.is_finite() && length > 0.0 {
                    Some(0.0)
                } else {
                    None
                },
                frozen_frame: if start_paused && length.is_finite() && length > 0.0 {
                    Some(0)
                } else {
                    None
                },
                frozen_frame_held_exact: start_paused && length.is_finite() && length > 0.0,
                offset: 0.0,
                last: f32::NAN,
                last_wall_frame: f32::NAN,
            }),
        })
    }

    /// Timeline frame shown `seconds` after the scene started.
    pub fn frame_at(&self, seconds: f32) -> f32 {
        self.frame_at_wall(seconds, None)
    }

    /// Starts (or resumes) playback — the script `play()` counterpart for a
    /// `startpaused` timeline. Resuming continues from the frozen frame; callers
    /// are expected to sample regularly (as `step_animations` does each frame).
    pub fn play(&self) {
        let mut s = self.play_state.get();
        // Already playing (and not a start-paused timeline): a no-op.
        // Flipping `stateful` here made the first sample baseline at
        // the frozen frame (0) instead of the absolute scene seconds
        // the legacy non-stateful mapping uses — `play()` on a
        // never-sampled playing timeline jumped playback to frame 0.
        if s.playing && !self.start_paused {
            return;
        }
        s.stateful = true;
        s.playing = true;
        self.play_state.set(s);
    }

    /// Freezes playback at the currently shown frame (script `pause()`).
    pub fn pause(&self) {
        let mut s = self.play_state.get();
        s.stateful = true;
        // Already paused (an earlier `pause()`, a `set_frame()`, or a
        // start-paused timeline): the shown frame is the recorded frozen one.
        // Recomputing it from the wall clock (the TimeOfDay branch below) would
        // jump the held frame to *now* instead of holding what is on screen.
        if !s.playing {
            // Invalidate the sample baseline: the next playing sample
            // re-baselines at the frozen frame (a paused sample in between
            // re-records `last`, so regular paused sampling still resumes
            // by delta, but a long unsampled pause adds no jump).
            s.last = f32::NAN;
            self.play_state.set(s);
            return;
        }
        s.playing = false;
        s.last = f32::NAN;
        if self.mode == TimelineMode::TimeOfDay && self.fps.is_finite() && self.fps > 0.0 {
            // TimeOfDay frames derive from the wall clock, not the elapsed offset:
            // freezing the offset would hold frame 0 (or a stale value). Freeze
            // at the last frame actually shown (cached by `frame_at_wall` from
            // the host wall clock it was sampled with); only when nothing was
            // ever shown fall back to the current system wall clock.
            let len = self.length.max(f32::EPSILON);
            // frame/fps in f64, then clamped: in f32 a huge length over a
            // tiny fps overflowed the bound to infinity (or the quotient
            // to inf) before the clamp could apply.
            let (len64, fps64) = (len as f64, self.fps as f64);
            // Freeze the exact integer frame index alongside the
            // seconds: recomputing `seconds * fps` on every paused
            // sample roundtrips through f32 and drifts off large
            // integral frames.
            let preserved_frame = s.frozen_frame;
            let (frozen_secs, frozen_frame) = if s.frozen_frame_held_exact {
                // The last setter was `set_frame` (or a pause) and no
                // playing sample consumed it since: preserve the exact
                // stored frame instead of recomputing it from the f32
                // offset/wall seconds, whose roundtrip drifts off
                // large integral frames.
                match preserved_frame {
                    Some(fi) => (
                        ((fi as f64 / fps64)
                            .clamp(0.0, len64 / fps64)
                            .clamp(0.0, f32::MAX as f64)) as f32,
                        Some(fi),
                    ),
                    None if s.last_wall_frame.is_finite() => {
                        let frame64 = (s.last_wall_frame as f64).clamp(0.0, len64);
                        (
                            ((frame64 / fps64)
                                .clamp(0.0, len64 / fps64)
                                .clamp(0.0, f32::MAX as f64)) as f32,
                            exact_frame_index(frame64, len64),
                        )
                    }
                    None => (s.frozen.unwrap_or(0.0), None),
                }
            } else if s.last_wall_frame.is_finite() {
                let frame64 = (s.last_wall_frame as f64).clamp(0.0, len64);
                (
                    ((frame64 / fps64)
                        .clamp(0.0, len64 / fps64)
                        .clamp(0.0, f32::MAX as f64)) as f32,
                    exact_frame_index(frame64, len64),
                )
            } else if let Some(frozen) = s.frozen {
                // No wall frame was ever shown (or `set_frame(non-finite)`
                // invalidated it): freeze at the recorded frozen frame
                // instead of jumping to the current system wall clock.
                let secs = (frozen as f64)
                    .clamp(0.0, len64 / fps64)
                    .clamp(0.0, f32::MAX as f64) as f32;
                (
                    secs,
                    preserved_frame.or_else(|| exact_frame_index(secs as f64 * fps64, len64)),
                )
            } else {
                // Never sampled and never frozen at a value: fall back to
                // the current system wall-clock frame (the finite `0.0`
                // this used to hit froze the timeline at midnight).
                let secs = system_time_of_day_seconds() as f64;
                let frame64 = (secs / 86_400.0 * len64).clamp(0.0, len64);
                (
                    ((frame64 / fps64)
                        .clamp(0.0, len64 / fps64)
                        .clamp(0.0, f32::MAX as f64)) as f32,
                    exact_frame_index(frame64, len64),
                )
            };
            s.frozen = Some(frozen_secs);
            s.frozen_frame = frozen_frame;
            s.frozen_frame_held_exact = s.frozen_frame.is_some();
            s.offset = s.frozen.unwrap_or(0.0) as f64;
        } else {
            s.frozen = Some(s.offset.clamp(0.0, f32::MAX as f64) as f32);
            s.frozen_frame = if s.frozen_frame_held_exact {
                // Pausing from playing-without-a-sample after
                // `set_frame`: the stored exact frame is authoritative;
                // recomputing `offset * fps` from the f32 seconds
                // discards it (drift / `None` for large frames).
                s.frozen_frame
            } else if self.fps.is_finite() && self.fps > 0.0 {
                exact_frame_index(s.offset * self.fps as f64, f64::INFINITY)
            } else {
                None
            };
            s.frozen_frame_held_exact = s.frozen_frame.is_some();
        }
        self.play_state.set(s);
    }

    /// Whether the timeline clock is currently advancing.
    pub fn is_playing(&self) -> bool {
        self.play_state.get().playing
    }

    /// Jumps to `frame` and holds it there (script `setFrame()`), until [`Self::play`].
    pub fn set_frame(&self, frame: f32) {
        let mut s = self.play_state.get();
        s.stateful = true;
        s.playing = false;
        // A jump invalidates the sample baseline (like `pause()`): the
        // first playing sample after `play()` baselines at the set frame
        // instead of adding the delta since a pre-jump sample.
        s.last = f32::NAN;
        let (frozen_secs, frozen_frame, offset64) =
            if self.fps.is_finite() && self.fps > 0.0 && frame.is_finite() {
                // No one-year cap: frame/fps in f64, saturated to the f32 range.
                // The exact integer index (when integral) is kept verbatim:
                // the seconds roundtrip drifts off large frames. The
                // offset resumes from the f64 seconds directly, not the
                // f32 `frozen` mirror cast back (its rounding drifted
                // the frame a later playing sample showed).
                let frame64 = (frame as f64).max(0.0);
                let secs64 = (frame64 / self.fps as f64).clamp(0.0, f64::MAX);
                (
                    Some(secs64.clamp(0.0, f32::MAX as f64) as f32),
                    exact_frame_index(frame64, f64::INFINITY),
                    secs64,
                )
            } else if frame.is_finite() {
                (Some(0.0), Some(0), 0.0)
            } else if s.frozen.is_some() {
                // Non-finite frame: freeze at the currently shown/frozen frame
                // (consistent with `pause()`'s fallback), not a reset to 0.
                // A held-exact frame (`frozen_frame_held_exact`: the last
                // setter recorded it and no playing sample consumed it
                // since) is preserved verbatim — recomputing or clearing
                // it would drift off the large integral frame the seconds
                // roundtrip cannot represent. When playback HAS consumed
                // it, the stored index is stale, so it stays cleared and
                // `pause()` recomputes from the frozen seconds on demand.
                (
                    s.frozen,
                    // Preserve the shown exact frame: held-exact
                    // verbatim; a playing-consumed frame is captured
                    // from the playing sample's accumulated offset
                    // (`offset * fps` is the raw frame last shown —
                    // playback samples also refresh `frozen_frame`
                    // from it before clearing the held flag) instead
                    // of clearing to the f32 `frozen` mirror, whose
                    // roundtrip drifts off large integral frames.
                    // TimeOfDay shows wall-clock frames, which the
                    // sample paths themselves recorded into
                    // `frozen_frame`, so that record is the shown
                    // frame there.
                    if s.frozen_frame_held_exact {
                        s.frozen_frame
                    } else if self.mode == TimelineMode::TimeOfDay {
                        s.frozen_frame
                    } else if self.fps.is_finite() && self.fps > 0.0 {
                        exact_frame_index(s.offset * self.fps as f64, f64::INFINITY)
                    } else {
                        None
                    },
                    // Keep the precise accumulated offset; rebuilding
                    // it from the f32 `frozen` mirror discarded its
                    // low bits on every non-finite set.
                    s.offset,
                )
            } else if self.mode == TimelineMode::TimeOfDay && self.fps.is_finite() && self.fps > 0.0
            {
                // Never sampled and never frozen: leaving `frozen` unset made
                // the next paused sample read frame 0 (midnight). Fall back
                // to the current system wall clock exactly like `pause()`'s
                // never-shown branch, so the invalid set holds *now*.
                let len64 = self.length.max(f32::EPSILON) as f64;
                let secs = system_time_of_day_seconds() as f64;
                let frame64 = (secs / 86_400.0 * len64).clamp(0.0, len64);
                let secs64 = (frame64 / self.fps as f64).clamp(0.0, len64 / self.fps as f64);
                (
                    Some(secs64.clamp(0.0, f32::MAX as f64) as f32),
                    exact_frame_index(frame64, len64),
                    secs64,
                )
            } else {
                // Other modes freeze at the recorded offset like `pause()`
                // (0 when never sampled), instead of leaving `frozen` unset
                // for the next sample to read as frame 0 through a stale path.
                // Recomputed from the current offset seconds — never the
                // preserved index, which playing samples may have left
                // stale (see the non-finite branch above).
                let exact = if self.fps.is_finite() && self.fps > 0.0 {
                    exact_frame_index(s.offset * self.fps as f64, f64::INFINITY)
                } else {
                    None
                };
                (
                    Some(s.offset.clamp(0.0, f32::MAX as f64) as f32),
                    exact,
                    s.offset,
                )
            };
        s.frozen = frozen_secs;
        s.frozen_frame = frozen_frame;
        // This setter's exact frame stays authoritative until a
        // playing sample consumes it (see `pause`).
        s.frozen_frame_held_exact = frozen_frame.is_some();
        s.offset = offset64;
        // Invalidate any stale wall-clock frame from an earlier TimeOfDay
        // sample: a `pause()` after `set_frame` + `play()` with no sample in
        // between must freeze at the set frame, not jump back to the frame
        // the wall clock last showed before the jump. For a non-finite
        // frame the shown frame is the frozen one kept above, recorded
        // back into `last_wall_frame` so a later pause freezes there too.
        s.last_wall_frame = if frame.is_finite() {
            frame.max(0.0)
        } else if self.fps.is_finite() && self.fps > 0.0 && s.frozen.is_some() {
            // The preserved exact frame (when captured above) is the
            // shown wall frame; the f32 `frozen` mirror roundtrip
            // drifts off large integral frames.
            match s.frozen_frame {
                Some(fi) => (fi as f64).clamp(0.0, f32::MAX as f64) as f32,
                None => {
                    ((s.frozen.unwrap_or(0.0) as f64 * self.fps as f64)
                        .clamp(0.0, self.length.max(f32::EPSILON) as f64)
                        .clamp(0.0, f32::MAX as f64)) as f32
                }
            }
        } else {
            f32::NAN
        };
        self.play_state.set(s);
    }

    /// Effective elapsed seconds for sampling, honouring the play-state clock.
    /// Before any play/pause/set_frame call this is the legacy stateless mapping
    /// (`seconds` itself, or 0 for a start-paused timeline) while still tracking
    /// the last-seen seconds so a later `play()` resumes smoothly.
    fn effective_seconds(&self, seconds: f32) -> f64 {
        let mut s = self.play_state.get();
        if !s.stateful {
            if seconds.is_finite() {
                s.last = seconds;
                if s.playing {
                    s.offset = seconds.max(0.0) as f64;
                    s.frozen = Some(s.offset.clamp(0.0, f32::MAX as f64) as f32);
                }
            }
            // A non-finite sample holds the frozen frame (the last finite
            // sample's time, tracked in `frozen` above), never frame 0 via
            // the non-finite mapping in `frame_at_wall`. The returned
            // seconds are the f64 `offset` (the playing branch's offset
            // was just recorded from `seconds`; the held branches keep
            // the offset `pause`/`set_frame` recorded), not the f32
            // `frozen` mirror clamped from it — the mirror loses the
            // offset's precision at large magnitudes and drifts the
            // frame computed from it in `frame_at_wall`.
            let effective = if s.playing && seconds.is_finite() {
                seconds as f64
            } else {
                s.offset
            };
            self.play_state.set(s);
            return effective;
        }
        if !seconds.is_finite() {
            return s.offset;
        }
        if s.last.is_finite() {
            if s.playing {
                // Delta in f64 from the f64-widened operands: the f32
                // subtraction overflowed to infinity for a
                // `-f32::MAX -> +f32::MAX` jump, poisoning the f64
                // offset to its clamp bound instead of the true
                // (finite, f64-representable) delta.
                let delta = (seconds as f64 - s.last as f64).max(0.0);
                // Accumulate in f64 (the field's native precision):
                // a huge `seconds` delta saturates at the f64 bound
                // via the clamp instead of overflowing to infinity;
                // the f32 `frozen` mirror clamps to the f32 range.
                s.offset = (s.offset + delta).clamp(0.0, f64::MAX);
                s.frozen = Some(s.offset.clamp(0.0, f32::MAX as f64) as f32);
                // Playback advanced past the held frame: it is stale. A
                // zero-delta sample consumed nothing, so the held-exact
                // frame stays authoritative for this sample. Before
                // clearing, capture the frame this sample shows (the
                // accumulated offset × fps) into `frozen_frame`, so a
                // later non-finite `set_frame`/`pause` preserves the
                // shown exact frame instead of the stale held index.
                if delta > 0.0 {
                    if self.fps.is_finite() && self.fps > 0.0 {
                        if let Some(fi) =
                            exact_frame_index(s.offset * self.fps as f64, f64::INFINITY)
                        {
                            s.frozen_frame = Some(fi);
                        }
                    }
                    s.frozen_frame_held_exact = false;
                }
            }
        }
        // First sample after play/pause/set_frame with no prior sample
        // (`last` still NaN): baseline at the frozen frame — the absolute
        // `seconds` only becomes the `last` reference below, it is not
        // added to the offset (that jumped the timeline by the whole
        // scene-elapsed time on the first frame after `play()`).
        s.last = seconds;
        self.play_state.set(s);
        // The accumulated f64 offset, not the f32 `frozen` mirror: at
        // large offsets the mirror's rounding moved the frame computed
        // in `frame_at_wall` off the exact accumulated position.
        s.offset
    }

    /// Like [`Self::frame_at`], with an explicit wall-clock seconds-of-day for
    /// `TimeOfDay` timelines (the scene host passes its local clock when it has
    /// one; otherwise the local system clock is used).
    pub fn frame_at_wall(&self, seconds: f32, wall_seconds_of_day: Option<f32>) -> f32 {
        let len = self.length.max(f32::EPSILON);
        match self.mode {
            TimelineMode::TimeOfDay => {
                let s = self.play_state.get();
                if !s.playing {
                    // Start-paused (never played) or explicitly paused/set: hold.
                    let frame = if s.stateful {
                        // Exact stored frame index when the paused frame
                        // was integral (no seconds roundtrip drift);
                        // otherwise frozen (seconds) × fps in f64, then
                        // clamped: the f32 product overflowed to infinity
                        // for a huge frozen/fps pair before the clamp
                        // bound applied.
                        if let Some(fi) = s.frozen_frame {
                            (fi as f64)
                                .clamp(0.0, len as f64)
                                .clamp(0.0, f32::MAX as f64) as f32
                        } else {
                            (s.frozen.unwrap_or(0.0) as f64 * self.fps as f64)
                                .clamp(0.0, len as f64)
                                .clamp(0.0, f32::MAX as f64) as f32
                        }
                    } else {
                        0.0
                    };
                    // A non-finite computed frame (a poisoned frozen)
                    // must not overwrite the recorded shown frame:
                    // fall back to the last finite wall frame (or 0
                    // when nothing was ever shown) so the recording
                    // below always holds a finite shown frame.
                    let frame = if frame.is_finite() {
                        frame
                    } else if s.last_wall_frame.is_finite() {
                        s.last_wall_frame
                    } else {
                        0.0
                    };
                    // Record the shown frame on EVERY paused sample: a
                    // paused sample at frame 0 counts as shown. Without
                    // this, play() -> pause() with no playing sample in
                    // between fell back to the current system wall clock
                    // in `pause()` instead of holding the shown frame.
                    // The wall-clock fallback in `pause()` therefore
                    // only fires when nothing was ever sampled.
                    let mut s = s;
                    s.last_wall_frame = frame;
                    if frame.is_finite() && self.fps.is_finite() && self.fps > 0.0 {
                        s.frozen = Some(
                            ((frame as f64 / self.fps as f64).clamp(0.0, f32::MAX as f64)) as f32,
                        );
                    }
                    self.play_state.set(s);
                    return frame;
                }
                let secs = wall_seconds_of_day
                    .filter(|s| s.is_finite())
                    .map(|s| s.rem_euclid(86_400.0))
                    .unwrap_or_else(system_time_of_day_seconds);
                // f64 → f32 saturating: the frame and the stored frozen
                // seconds are computed in f64 and clamped into the finite
                // f32 range instead of overflowing to infinity for a huge
                // length.
                let frame64 = (secs as f64 / 86_400.0 * len as f64).clamp(0.0, len as f64);
                let frame = frame64.clamp(0.0, f32::MAX as f64) as f32;
                // Cache the shown frame so a later `pause()` freezes exactly
                // what is on screen (the host wall clock may differ from the
                // system clock `pause()` would otherwise recompute from).
                // `frozen` tracks it too (in seconds), so every pause path —
                // including after `last_wall_frame` is invalidated — freezes
                // at the shown frame.
                let mut s = s;
                s.last_wall_frame = frame;
                s.frozen_frame = exact_frame_index(frame64, len as f64);
                s.frozen_frame_held_exact = false;
                if self.fps.is_finite() && self.fps > 0.0 {
                    s.frozen = Some((frame64 / self.fps as f64).clamp(0.0, f32::MAX as f64) as f32);
                }
                self.play_state.set(s);
                frame
            }
            _ => {
                let mut effective = self.effective_seconds(seconds);
                if !effective.is_finite() {
                    // Hold the frozen frame rather than frame 0.
                    let frozen = self.play_state.get().frozen;
                    effective = frozen
                        .filter(|f| f.is_finite())
                        .map(|f| f as f64)
                        .unwrap_or(0.0);
                }
                // f64 frame math: `effective * fps` in f32 overflowed to
                // infinity for huge (finite) elapsed times, and
                // `rem_euclid` of infinity is NaN (frame 0).
                // Paused/set holds use the exact stored frame index when
                // present (through the same mode mapping below) instead
                // of roundtripping frozen seconds through f32 `* fps`,
                // which drifts off large integral frames. While playing
                // the stored index is stale (from the last pause), so it
                // is only honoured when not playing — except the FIRST
                // playing sample after `play()`: it baselines at the
                // frozen frame (zero delta, held-exact still set), so the
                // held index is exactly the frame being shown and the
                // seconds roundtrip would drift off it.
                let state = self.play_state.get();
                // The f32 mirror of the f64 effective seconds, for the
                // held-frame comparisons against the stored `frozen`
                // mirror (the frame itself below is computed from the
                // f64 effective seconds, not this mirror).
                let effective_mirror = effective.clamp(0.0, f32::MAX as f64) as f32;
                let frozen_exact = if !state.playing
                    || (state.frozen_frame_held_exact && state.frozen == Some(effective_mirror))
                {
                    state.frozen_frame
                } else {
                    None
                };
                let f = if let Some(fi) = frozen_exact {
                    fi as f64
                } else if self.fps.is_finite() && self.fps > 0.0 {
                    effective.max(0.0) * self.fps as f64
                } else {
                    0.0
                };
                let len64 = len as f64;
                let result = match self.mode {
                    TimelineMode::Single => f.min(len64),
                    TimelineMode::Loop => {
                        if len64.is_finite() && len64 > 0.0 {
                            f.rem_euclid(len64)
                        } else {
                            0.0
                        }
                    }
                    TimelineMode::Mirror => {
                        if len64.is_finite() && len64 > 0.0 {
                            let p = f.rem_euclid(2.0 * len64);
                            if p > len64 {
                                2.0 * len64 - p
                            } else {
                                p
                            }
                        } else {
                            0.0
                        }
                    }
                    TimelineMode::TimeOfDay => unreachable!(),
                };
                let result = result.clamp(0.0, f32::MAX as f64) as f32;
                // Refresh the exact stored frame index on PLAYING
                // samples (when the raw frame is integral): the index
                // otherwise stayed at its last-pause value while
                // playback advanced, so a later pause/set_frame froze
                // at a stale frame instead of the shown one. The raw
                // (pre-mode-mapping) frame is stored, matching
                // `pause()`/`set_frame`, so large integral frames keep
                // their exact index instead of the seconds roundtrip.
                if state.playing {
                    // A playing sample consumed the held frame: clear
                    // the exact-held flag (refreshing the stored index
                    // from the frame actually shown when integral) —
                    // but only once playback has actually ADVANCED
                    // beyond the frozen seconds. A sample at the same
                    // seconds as the freeze (the first playing sample
                    // after `play()` baselines at the frozen frame)
                    // still shows the exact held frame: clearing here
                    // forced the next same-seconds sample through the
                    // seconds roundtrip and drifted off large integral
                    // frames.
                    let mut s = self.play_state.get();
                    if s.playing {
                        let advanced = s.frozen.is_none_or(|fz| effective_mirror != fz);
                        if advanced {
                            s.frozen_frame_held_exact = false;
                            if let Some(fi) = exact_frame_index(f, f64::INFINITY) {
                                s.frozen_frame = Some(fi);
                            }
                        }
                        self.play_state.set(s);
                    }
                }
                result
            }
        }
    }

    /// Channel values (`[x]`, `[x, y]` or `[x, y, z]`) `seconds` after the scene started.
    /// Relative timelines add their offsets to a zero base here; use
    /// [`Self::sample_with_base`] when the bound base value is known.
    pub fn sample(&self, seconds: f32) -> Vec<f32> {
        self.sample_at(seconds, None, None)
    }

    /// Like [`Self::sample`], adding `base[i]` to channel `i` for relative timelines/keys.
    pub fn sample_with_base(&self, seconds: f32, base: &[f32]) -> Vec<f32> {
        self.sample_at(seconds, Some(base), None)
    }

    /// [`Self::sample_with_base`] with an explicit wall-clock seconds-of-day.
    pub fn sample_at(
        &self,
        seconds: f32,
        base: Option<&[f32]>,
        wall_seconds_of_day: Option<f32>,
    ) -> Vec<f32> {
        let frame = self.frame_at_wall(seconds, wall_seconds_of_day);
        let wrap = self.wrap_loop && self.mode == TimelineMode::Loop;
        self.channels
            .iter()
            .enumerate()
            .map(|(i, keys)| {
                let b = base
                    .and_then(|b| b.get(i).copied())
                    .filter(|v| v.is_finite())
                    .unwrap_or(0.0);
                sample_channel(keys, frame, wrap, self.length, b, self.relative)
            })
            .collect()
    }
}

/// Local seconds of day via the system timezone (chrono `Local`), used when a
/// `TimeOfDay` timeline is sampled without an explicit wall clock. Hosts with
/// their own clock can still pass it via [`Timeline::frame_at_wall`].
fn system_time_of_day_seconds() -> f32 {
    use chrono::Timelike;
    let now = chrono::Local::now();
    (now.hour() * 3600 + now.minute() * 60 + now.second()) as f32 + now.nanosecond() as f32 / 1e9
}

fn effective_value(k: &Key, base: f64, timeline_relative: bool) -> f64 {
    if timeline_relative || k.relative {
        k.value as f64 + base
    } else {
        k.value as f64
    }
}

fn clamp_f32(v: f64) -> f32 {
    if v.is_nan() {
        0.0
    } else {
        v.clamp(f32::MIN as f64, f32::MAX as f64) as f32
    }
}

fn cubic(p0: f64, p1: f64, p2: f64, p3: f64, s: f64) -> f64 {
    let u = 1.0 - s;
    u * u * u * p0 + 3.0 * u * u * s * p1 + 3.0 * u * s * s * p2 + s * s * s * p3
}

fn cubic_deriv(p0: f64, p1: f64, p2: f64, p3: f64, s: f64) -> f64 {
    let u = 1.0 - s;
    3.0 * u * u * (p1 - p0) + 6.0 * u * s * (p2 - p1) + 3.0 * s * s * (p3 - p2)
}

/// Solves `x(s) = t` for the cubic Bezier parameter `s` in `[0, 1]` (Newton, with a
/// scan+bisect fallback for non-monotonic control points).
fn solve_bezier_param(x0: f64, x1: f64, x2: f64, x3: f64, t: f64) -> f64 {
    let t = t.clamp(0.0, 1.0);
    let mut s = t;
    for _ in 0..16 {
        let err = cubic(x0, x1, x2, x3, s) - t;
        if err.abs() < 1e-6 {
            return s;
        }
        let d = cubic_deriv(x0, x1, x2, x3, s);
        if !d.is_finite() || d.abs() < 1e-9 {
            break;
        }
        s = (s - err / d).clamp(0.0, 1.0);
    }
    if (cubic(x0, x1, x2, x3, s) - t).abs() < 1e-4 {
        return s;
    }
    let steps = 32;
    let mut prev = (0.0f64, cubic(x0, x1, x2, x3, 0.0) - t);
    let mut best = (f64::INFINITY, s);
    for i in 1..=steps {
        let si = i as f64 / steps as f64;
        let fi = cubic(x0, x1, x2, x3, si) - t;
        if fi.abs() < best.0 {
            best = (fi.abs(), si);
        }
        if prev.1 == 0.0 {
            return prev.0;
        }
        if fi != 0.0 && prev.1.signum() != fi.signum() {
            let (mut lo, mut hi) = (prev.0, si);
            let mut flo = prev.1;
            for _ in 0..32 {
                let mid = (lo + hi) * 0.5;
                let fm = cubic(x0, x1, x2, x3, mid) - t;
                if flo.signum() == fm.signum() {
                    lo = mid;
                    flo = fm;
                } else {
                    hi = mid;
                }
            }
            return (lo + hi) * 0.5;
        }
        prev = (si, fi);
    }
    best.1
}

/// Value on the segment `a -> b` at `frame`, through both keys' Bezier handles.
fn sample_segment(a: &Key, b: &Key, frame: f64, base: f64, timeline_relative: bool) -> f32 {
    let (a_frame, b_frame) = (a.frame as f64, b.frame as f64);
    let span = b_frame - a_frame;
    let (v0, v3) = (
        effective_value(a, base, timeline_relative),
        effective_value(b, base, timeline_relative),
    );
    if span <= 0.0 || !span.is_finite() {
        return clamp_f32(v3);
    }
    // A `step` end key holds the previous value until its frame, then jumps.
    if b.step && frame < b_frame {
        return clamp_f32(v0);
    }
    let t = ((frame - a_frame) / span).clamp(0.0, 1.0);
    // Control points in (time-fraction, value) space. All arithmetic is f64 so
    // `value + handle` cannot overflow f32 the way the old f32 sum could; a non-finite
    // result falls back to the linear interpolation between the keys.
    // WE stores handle x over a half segment: front control at `0.5 * front_x`,
    // back control at `1 + 0.5 * back_x`. A disabled handle is stored `(0, 0)` at
    // its key, so its control point is the key point (time 0/1, key value).
    let (x1, y1) = if a.front_enabled {
        (
            (a.front_x as f64 * 0.5).clamp(-2.0, 3.0),
            v0 + a.front_y as f64,
        )
    } else {
        (0.0, v0)
    };
    let (x2, y2) = if b.back_enabled {
        (
            (1.0 + b.back_x as f64 * 0.5).clamp(-2.0, 3.0),
            v3 + b.back_y as f64,
        )
    } else {
        (1.0, v3)
    };
    let s = solve_bezier_param(0.0, x1, x2, 1.0, t);
    let y = cubic(v0, y1, y2, v3, s);
    if y.is_finite() {
        clamp_f32(y)
    } else {
        clamp_f32(v0 + (v3 - v0) * t)
    }
}

fn sample_channel(
    keys: &[Key],
    frame: f32,
    wrap_loop: bool,
    length: f32,
    base: f32,
    timeline_relative: bool,
) -> f32 {
    let first = keys[0];
    if first.value.is_nan() {
        // Missing-channel placeholder (see `Key::missing`).
        return f32::NAN;
    }
    let frame = frame as f64;
    let len = length as f64;
    if frame < first.frame as f64 {
        if wrap_loop && first.frame > 0.0 && len > 0.0 {
            let mut a = *keys.last().unwrap();
            // Saturate the f64→f32 cast explicitly: a plain `as f32` of an
            // out-of-range f64 yields ±∞ (float→float casts do not saturate),
            // which then poisoned the wrap segment's span.
            a.frame = (a.frame as f64 - len).clamp(f32::MIN as f64, f32::MAX as f64) as f32;
            if (a.frame as f64) < first.frame as f64 {
                return sample_segment(&a, &first, frame, base as f64, timeline_relative);
            }
        }
        return clamp_f32(effective_value(&first, base as f64, timeline_relative));
    }
    // Binary-search segment lookup (keys are sorted by frame at
    // parse): `ub` is the first key past `frame`. An exact hit lands
    // on the LAST duplicate at that frame (`keys[ub - 1]`), matching
    // the old linear walk's last-duplicate-wins rule; otherwise the
    // segment is `(ub - 1, ub)`. A NaN frame partitions to 0 and
    // falls through to the wrap/last handling below, as before.
    let ub = keys.partition_point(|k| (k.frame as f64) <= frame);
    if ub > 0 {
        if frame == keys[ub - 1].frame as f64 {
            return clamp_f32(effective_value(
                &keys[ub - 1],
                base as f64,
                timeline_relative,
            ));
        }
        if ub < keys.len() {
            return sample_segment(
                &keys[ub - 1],
                &keys[ub],
                frame,
                base as f64,
                timeline_relative,
            );
        }
    }
    let last = keys[keys.len() - 1];
    if wrap_loop && len > last.frame as f64 {
        let mut b = first;
        b.frame = (b.frame as f64 + len).clamp(f32::MIN as f64, f32::MAX as f64) as f32;
        if (b.frame as f64) > last.frame as f64 {
            return sample_segment(&last, &b, frame, base as f64, timeline_relative);
        }
    }
    clamp_f32(effective_value(&last, base as f64, timeline_relative))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tl(json: &str) -> Timeline {
        Timeline::parse(&Value::parse(json).unwrap()).unwrap()
    }

    const ZOOM: &str = r#"{ "c0": [
        { "frame": 0, "value": 3 }, { "frame": 300, "value": 3 }, { "frame": 450, "value": 1 } ],
        "options": { "fps": 30, "length": 450, "mode": "single" } }"#;

    #[test]
    fn single_mode_plays_once_and_holds_the_last_key() {
        let t = tl(ZOOM);
        assert_eq!(t.sample(0.0), vec![3.0]);
        assert_eq!(t.sample(10.0), vec![3.0]);
        let mid = t.sample(12.5)[0];
        assert!(mid < 3.0 && mid > 1.0, "{mid}");
        assert_eq!(t.sample(15.0), vec![1.0]);
        assert_eq!(t.sample(600.0), vec![1.0]);
    }

    #[test]
    fn start_paused_holds_frame_zero() {
        let t = tl(
            r#"{ "c0": [ { "frame": 0, "value": 0 }, { "frame": 30, "value": 1 } ],
            "options": { "fps": 30, "length": 150, "mode": "single", "startpaused": true } }"#,
        );
        assert_eq!(t.sample(0.0), vec![0.0]);
        assert_eq!(t.sample(100.0), vec![0.0]);
    }

    #[test]
    fn loop_and_mirror_wrap() {
        let keys = r#""c0": [ { "frame": 0, "value": 0 }, { "frame": 10, "value": 10 } ]"#;
        let lp = tl(&format!(
            r#"{{ {keys}, "options": {{ "fps": 10, "length": 10, "mode": "loop" }} }}"#
        ));
        assert!((lp.sample(1.5)[0] - 5.0).abs() < 1e-3);
        let mi = tl(&format!(
            r#"{{ {keys}, "options": {{ "fps": 10, "length": 10, "mode": "mirror" }} }}"#
        ));
        assert!((mi.sample(1.5)[0] - 5.0).abs() < 1e-3);
        // No handles: WE stores disabled handles as (0, 0) at their keys, so both
        // control points sit on the keys; x and y then share the same easing in the
        // curve parameter, which cancels — the segment is still linear in time
        // (frame 2 of 0->10 over frames 0..10 is 2.0).
        assert!((mi.sample(1.8)[0] - 2.0).abs() < 1e-3);
    }

    #[test]
    fn vector_channels_and_bezier_handles() {
        let t = tl(
            r#"{ "c0": [ { "frame": 0, "value": 0 }, { "frame": 10, "value": 1 } ],
            "c1": [ { "frame": 0, "value": 5, "front": { "enabled": true, "x": 1, "y": 3 } },
                    { "frame": 10, "value": 5 } ],
            "options": { "fps": 10, "length": 10, "mode": "single" } }"#,
        );
        let v = t.sample(0.5);
        assert_eq!(v.len(), 2);
        assert!((v[0] - 0.5).abs() < 1e-3);
        assert!(v[1] > 5.0, "front handle lifts the curve: {}", v[1]);
    }

    #[test]
    fn enabled_handle_x_is_a_time_fraction() {
        // Front handle at x=0.25 (a quarter of the segment in time) with a big y lift:
        // early in the segment the lifted control point already dominates.
        let t = tl(
            r#"{ "c0": [ { "frame": 0, "value": 0, "front": { "enabled": true, "x": 0.25, "y": 10 } },
                         { "frame": 10, "value": 0 } ],
            "options": { "fps": 10, "length": 10, "mode": "single" } }"#,
        );
        let early = t.sample(0.25)[0];
        assert!(early > 3.0, "early handle lifts early: {early}");
        assert_eq!(t.sample(0.0)[0], 0.0);
        assert_eq!(t.sample(1.0)[0], 0.0);
    }

    #[test]
    fn wraploop_blends_last_into_first() {
        let t = tl(
            r#"{ "c0": [ { "frame": 0, "value": 0 }, { "frame": 10, "value": 10 } ],
            "options": { "fps": 10, "length": 20, "mode": "loop", "wraploop": true } }"#,
        );
        // Frame 15 is halfway from the last key (10 at frame 10) back to the first (0 at 20).
        assert!(
            (t.sample(1.5)[0] - 5.0).abs() < 1e-3,
            "{}",
            t.sample(1.5)[0]
        );
        let plain = tl(
            r#"{ "c0": [ { "frame": 0, "value": 0 }, { "frame": 10, "value": 10 } ],
            "options": { "fps": 10, "length": 20, "mode": "loop" } }"#,
        );
        assert_eq!(plain.sample(1.5)[0], 10.0);
    }

    #[test]
    fn relative_keys_add_the_base_value() {
        let t = tl(
            r#"{ "c0": [ { "frame": 0, "value": 1 }, { "frame": 10, "value": 3 } ],
            "options": { "fps": 10, "length": 10, "mode": "single", "relative": true } }"#,
        );
        assert!((t.sample_with_base(0.5, &[100.0])[0] - 102.0).abs() < 1e-3);
        assert!((t.sample(0.5)[0] - 2.0).abs() < 1e-3);
    }

    #[test]
    fn time_of_day_uses_the_wall_clock_not_elapsed() {
        let t = tl(
            r#"{ "c0": [ { "frame": 0, "value": 0 }, { "frame": 100, "value": 100 } ],
            "options": { "fps": 10, "length": 100, "mode": "timeofday" } }"#,
        );
        assert_eq!(t.mode, TimelineMode::TimeOfDay);
        // Noon is halfway through the day: frame 50 regardless of elapsed seconds.
        let v = t.sample_at(9999.0, None, Some(43_200.0));
        assert!((v[0] - 50.0).abs() < 1e-3, "{v:?}");
    }

    #[test]
    fn round29_nonfinite_set_frame_never_sampled_falls_back_to_wall_clock() {
        // Never sampled + non-finite set: the paused sample must not
        // read frame 0 (midnight via a `None` frozen); it falls back
        // to the current wall clock like `pause()`'s never-shown path.
        let t = tl(
            r#"{ "c0": [ { "frame": 0, "value": 0 }, { "frame": 100, "value": 100 } ],
            "options": { "fps": 10, "length": 100, "mode": "timeofday" } }"#,
        );
        t.set_frame(f32::NAN);
        let held = t.frame_at_wall(0.0, Some(0.0));
        assert!(held > 0.0, "paused wall-clock fallback held {held}");
    }

    #[test]
    fn pause_holds_the_last_shown_wall_frame() {
        let t = tl(
            r#"{ "c0": [ { "frame": 0, "value": 0 }, { "frame": 100, "value": 100 } ],
            "options": { "fps": 10, "length": 100, "mode": "timeofday" } }"#,
        );
        // Shown at host noon (frame 50), then paused: the held frame is the
        // cached shown frame, not whatever the system clock says now.
        assert_eq!(t.frame_at_wall(0.0, Some(43_200.0)), 50.0);
        t.pause();
        assert_eq!(t.frame_at_wall(0.0, Some(0.0)), 50.0);
        assert_eq!(t.frame_at_wall(5.0, Some(0.0)), 50.0);
    }

    #[test]
    fn round37_paused_timeofday_frame_is_exact_not_seconds_roundtripped() {
        // A large integral frame set/held on a TimeOfDay timeline must
        // come back byte-exact: the seconds roundtrip (frame/fps stored
        // f32, ×fps) drifts off such frames.
        let t = tl(
            r#"{ "c0": [ { "frame": 0, "value": 0 }, { "frame": 100, "value": 100 } ],
            "options": { "fps": 30, "length": 20000000, "mode": "timeofday" } }"#,
        );
        t.set_frame(12_345_671.0);
        assert_eq!(t.frame_at_wall(0.0, Some(0.0)), 12_345_671.0);
        // Repeated paused samples stay exact (no compounding drift).
        assert_eq!(t.frame_at_wall(5.0, Some(0.0)), 12_345_671.0);
        t.pause();
        assert_eq!(t.frame_at_wall(9.0, Some(0.0)), 12_345_671.0);
    }

    #[test]
    fn pause_fallback_and_nonfinite_set_frame_hold_the_shown_frame() {
        let t = tl(
            r#"{ "c0": [ { "frame": 0, "value": 0 }, { "frame": 100, "value": 100 } ],
            "options": { "fps": 10, "length": 100, "mode": "timeofday" } }"#,
        );
        assert_eq!(t.frame_at_wall(0.0, Some(43_200.0)), 50.0);
        // No wall frame cached (invalidated): pause freezes at `frozen`
        // (the shown frame), not the current system wall clock.
        let mut s = t.play_state.get();
        s.last_wall_frame = f32::NAN;
        t.play_state.set(s);
        t.pause();
        assert_eq!(t.frame_at_wall(0.0, Some(0.0)), 50.0);
        // `set_frame(NaN)` likewise holds the shown frame, through a
        // play/pause cycle with no sample in between.
        t.set_frame(f32::NAN);
        assert_eq!(t.frame_at_wall(0.0, Some(0.0)), 50.0);
        t.play();
        t.pause();
        assert_eq!(t.frame_at_wall(0.0, Some(0.0)), 50.0);
    }

    #[test]
    fn missing_middle_channel_keeps_its_slot() {
        let t = tl(
            r#"{ "c0": [ { "frame": 0, "value": 1 }, { "frame": 10, "value": 1 } ],
                "c2": [ { "frame": 0, "value": 7 }, { "frame": 10, "value": 7 } ],
            "options": { "fps": 10, "length": 10, "mode": "single" } }"#,
        );
        let v = t.sample(0.5);
        assert_eq!(v.len(), 3);
        assert_eq!(v[0], 1.0);
        assert!(
            v[1].is_nan(),
            "missing channel must not shift c2 into y: {v:?}"
        );
        assert_eq!(v[2], 7.0);
    }

    #[test]
    fn overflowing_bezier_handle_drops_the_key() {
        // 1e39 is a finite f64 but overflows f32 in the handle cast: the key must be
        // dropped instead of poisoning every later sample with infinity.
        let t = Timeline::parse(
            &Value::parse(
                r#"{ "c0": [ { "frame": 0, "value": 0, "front": { "enabled": true, "y": 1e39 } },
                            { "frame": 10, "value": 1 } ],
                     "options": { "fps": 10, "length": 10, "mode": "single" } }"#,
            )
            .unwrap(),
        )
        .expect("second key remains");
        assert!(t.sample(0.5).iter().all(|v| v.is_finite()));
    }

    #[test]
    fn value_plus_handle_overflow_falls_back_finite() {
        let t = tl(
            r#"{ "c0": [ { "frame": 0, "value": 3e38, "front": { "enabled": true, "x": 0.5, "y": 3e38 } },
                        { "frame": 10, "value": 0 } ],
            "options": { "fps": 10, "length": 10, "mode": "single" } }"#,
        );
        assert!(
            t.sample(0.5).iter().all(|v| v.is_finite()),
            "{:?}",
            t.sample(0.5)
        );
    }

    #[test]
    fn step_key_holds_the_previous_value_until_its_frame() {
        let t = tl(
            r#"{ "c0": [ { "frame": 0, "value": 3 }, { "frame": 10, "value": 7, "step": true },
                         { "frame": 20, "value": 7 } ],
            "options": { "fps": 10, "length": 20, "mode": "single" } }"#,
        );
        assert_eq!(t.sample(0.5), vec![3.0]);
        assert_eq!(t.sample(0.99), vec![3.0]);
        assert_eq!(t.sample(1.0), vec![7.0]);
    }

    #[test]
    fn play_resumes_a_start_paused_timeline_from_frame_zero() {
        let t = tl(
            r#"{ "c0": [ { "frame": 0, "value": 0 }, { "frame": 30, "value": 1 } ],
            "options": { "fps": 30, "length": 150, "mode": "single", "startpaused": true } }"#,
        );
        assert_eq!(t.sample(10.0), vec![0.0]);
        assert!(!t.is_playing());
        t.play();
        assert!(t.is_playing());
        // Half a second of playback from the frozen frame 0.
        let v = t.sample(10.5)[0];
        assert!((v - 0.5).abs() < 1e-3, "{v}");
        t.pause();
        assert_eq!(t.sample(20.0), vec![0.5]);
        t.set_frame(0.0);
        assert_eq!(t.sample(25.0), vec![0.0]);
    }

    #[test]
    fn wraploop_load_fixup_synthesises_the_length_key() {
        let t = tl(
            r#"{ "c0": [ { "frame": 0, "value": 0 }, { "frame": 10, "value": 10 },
                         { "frame": 99, "value": 99 } ],
            "options": { "fps": 10, "length": 20, "mode": "loop", "wraploop": true } }"#,
        );
        // Frame 19 is 90% from the last real key (10 at frame 10) back to the
        // synthetic length key (first value 0 at frame 20); the frame-99 key was
        // dropped at load.
        assert!(
            (t.sample(1.9)[0] - 1.0).abs() < 1e-3,
            "{}",
            t.sample(1.9)[0]
        );
    }

    #[test]
    fn no_keys_is_none() {
        assert!(Timeline::parse(&Value::parse(r#"{ "options": {} }"#).unwrap()).is_none());
    }

    #[test]
    fn round40_set_frame_nan_on_startpaused_timeofday_holds_zero() {
        // Never sampled, start-paused: the shown frame is 0, so a
        // non-finite set_frame holds 0 — not the wall-clock frame the
        // never-shown TimeOfDay branch would freeze at.
        let t = tl(
            r#"{ "c0": [ { "frame": 0, "value": 0 }, { "frame": 100, "value": 100 } ],
            "options": { "fps": 10, "length": 100, "mode": "timeofday", "startpaused": true } }"#,
        );
        t.set_frame(f32::NAN);
        assert_eq!(t.frame_at_wall(0.0, Some(43_200.0)), 0.0);
        assert_eq!(t.frame_at_wall(123.0, Some(43_200.0)), 0.0);
    }

    #[test]
    fn round30_paused_timeofday_sample_counts_as_shown() {
        // (24) A paused TimeOfDay sample returns frame 0 and records it
        // as shown: play() -> pause() with no playing sample in between
        // holds the shown 0 instead of falling back to the wall clock.
        let t = tl(
            r#"{ "c0": [ { "frame": 0, "value": 0 }, { "frame": 100, "value": 100 } ],
            "options": { "fps": 10, "length": 100, "mode": "timeofday", "startpaused": true } }"#,
        );
        assert_eq!(t.frame_at_wall(0.0, Some(43_200.0)), 0.0);
        t.play();
        t.pause();
        assert_eq!(t.frame_at_wall(0.0, Some(43_200.0)), 0.0);
    }

    #[test]
    fn round41_play_noop_and_pause_preserves_set_frame() {
        // play() on an already-playing, never-sampled timeline must
        // not flip it stateful: the first sample still maps absolute
        // scene seconds (frame 300 at 10s × 30fps in a 450-frame loop).
        let t = tl(ZOOM);
        t.play();
        assert_eq!(t.frame_at(10.0), 300.0);
        // set_frame at a large integral frame, then play+pause with NO
        // sample in between: pause preserves the exact stored frame
        // instead of recomputing it from the f32 seconds roundtrip
        // (16777216/30 in f32 × 30 drifts off the integer).
        let big = tl(
            r#"{ "c0": [ { "frame": 0, "value": 0 }, { "frame": 20000000, "value": 1 } ],
            "options": { "fps": 30, "length": 20000000, "mode": "single" } }"#,
        );
        big.set_frame(16_777_217.0);
        big.play();
        big.pause();
        assert_eq!(big.frame_at(0.0), 16_777_216.0);
    }

    #[test]
    fn round48_nonfinite_set_frame_preserves_playing_shown_exact_frame() {
        // TimeOfDay playing sample records the shown exact frame
        // (held flag cleared); a non-finite set_frame afterwards must
        // preserve that index, not clear it to the f32-seconds
        // roundtrip (which drifts off large integral frames).
        let t = tl(
            r#"{ "c0": [ { "frame": 0, "value": 0 }, { "frame": 20000000, "value": 1 } ],
            "options": { "fps": 30, "length": 20000000, "mode": "timeofday" } }"#,
        );
        let fi = 12_345_671i64;
        let mut s = t.play_state.get();
        s.stateful = true;
        s.playing = true;
        s.frozen = Some((fi as f64 / 30.0) as f32);
        s.frozen_frame = Some(fi);
        s.frozen_frame_held_exact = false;
        s.last_wall_frame = fi as f32;
        t.play_state.set(s);
        t.set_frame(f32::NAN);
        let s = t.play_state.get();
        assert_eq!(s.frozen_frame, Some(fi), "shown exact frame preserved");
        assert!(s.frozen_frame_held_exact);
        assert_eq!(t.frame_at_wall(0.0, Some(0.0)), fi as f32);
        // Non-TimeOfDay: capture from the playing sample's offset.
        let big = tl(
            r#"{ "c0": [ { "frame": 0, "value": 0 }, { "frame": 20000000, "value": 1 } ],
            "options": { "fps": 30, "length": 20000000, "mode": "single" } }"#,
        );
        let mut s = big.play_state.get();
        s.stateful = true;
        s.playing = true;
        s.offset = fi as f64 / 30.0;
        s.frozen = Some(s.offset as f32);
        s.frozen_frame = Some(1);
        s.frozen_frame_held_exact = false;
        big.play_state.set(s);
        big.set_frame(f32::INFINITY);
        let s = big.play_state.get();
        assert_eq!(
            s.frozen_frame,
            exact_frame_index(s.offset * 30.0, f64::INFINITY)
        );
        assert_eq!(s.frozen_frame, Some(fi));
    }

    #[test]
    fn round47_effective_seconds_delta_in_f64_no_f32_overflow() {
        // A `-f32::MAX -> +f32::MAX` jump: the f32 delta overflowed to
        // infinity and poisoned the f64 offset to `f64::MAX`; the f64
        // delta is the true finite span.
        let t = tl(ZOOM);
        t.play();
        let mut s = t.play_state.get();
        s.stateful = true;
        s.playing = true;
        s.last = -f32::MAX;
        s.offset = 0.0;
        s.frozen = None;
        t.play_state.set(s);
        let effective = t.effective_seconds(f32::MAX);
        assert_eq!(effective, 2.0 * f32::MAX as f64);
        assert!(effective.is_finite() && effective < f64::MAX);
    }
}
