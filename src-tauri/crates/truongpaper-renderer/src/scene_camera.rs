//! Camera assets in 3D scenes.
//!
//! A perspective scene can hold `camera` objects (`{"camera": "default", "origin": ..,
//! "angles": .., "fov": .., "path": "scripts/camera_paths_<id>.json"}`). Wallpaper Engine
//! looks through the bottom-most visible one, which overrides the `scene.camera` eye/center
//! saved from the editor view and the `general.fov`. The camera looks down its local -Z with
//! +Y up, rotated by `angles` (radians, the same Euler order as layers). Camera paths are not
//! applied: the packages seen so far ship empty `paths` lists.

use std::collections::{HashMap, HashSet};

use glam::{EulerRot, Mat3, Mat4, Quat, Vec3, Vec4};
use truongpaper_we_formats::{
    parse_vec3_or, resolve_bound_bool, resolve_bound_value, resolve_json_binding, SceneObject,
    UserPropertyMap,
};

use crate::json::Value;

/// A camera object found at load time: its object index and raw `fov` binding.
#[derive(Debug, Clone, PartialEq)]
pub struct CameraObjectRef {
    pub object_index: usize,
    pub fov: Option<Value>,
}

/// Resolved view of a camera object.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CameraView {
    pub eye: Vec3,
    pub center: Vec3,
    pub up: Vec3,
    pub fov_degrees: Option<f32>,
    /// Inverse world matrix, set only when the composed ancestor chain
    /// mirrors (`det < 0`, e.g. a negative-scale parent): an
    /// eye/center/up look-at basis is always a proper rotation and
    /// cannot represent the reflection, so the view must come from the
    /// inverse world matrix itself. `None` for ordinary cameras.
    pub view_matrix: Option<Mat4>,
}

/// Unwraps a value through sole-`value` and binding-shaped wrappers
/// (`scene_assets::unwrap_value`: `{"user": …, "value": …}`,
/// `{"script": …, "value": …}` strip to the last `value`, recursively).
fn unwrap_camera_value(v: &Value) -> &Value {
    crate::scene_assets::unwrap_value(v)
}

/// A positive cumulative scale factor tracked as `mantissa × 10^exp`
/// (mantissa in `[1, 10)`): repeated extreme rescale factors
/// (each >1e150 or <1e-150) overflow/underflow a plain f64 product
/// long before opposite-huge factors can cancel them back, while the
/// exponent pair keeps every factor exact enough to re-apply at the
/// final clamp/inverse.
#[derive(Debug, Clone, Copy)]
#[allow(dead_code)] // exercised directly by the exponent-split unit test
struct CumScale {
    mantissa: f64,
    exp: i32,
}

#[allow(dead_code)]
impl CumScale {
    fn unit() -> Self {
        Self {
            mantissa: 1.0,
            exp: 0,
        }
    }

    /// Folds one positive finite factor into the cumulative product.
    fn mul_factor(&mut self, factor: f64) {
        if !(factor > 0.0 && factor.is_finite()) {
            return;
        }
        let (mut m, mut e) = (factor, 0i32);
        while m >= 1e100 {
            m /= 1e100;
            e += 100;
        }
        while m < 1e-100 {
            m *= 1e100;
            e -= 100;
        }
        while m >= 10.0 {
            m /= 10.0;
            e += 1;
        }
        while m < 1.0 {
            m *= 10.0;
            e -= 1;
        }
        self.mantissa *= m;
        self.exp += e;
        if self.mantissa >= 10.0 {
            self.mantissa /= 10.0;
            self.exp += 1;
        } else if self.mantissa > 0.0 && self.mantissa < 1.0 {
            self.mantissa *= 10.0;
            self.exp -= 1;
        }
    }

    /// Folds a power-of-two factor `2^e` into the cumulative product
    /// (in ≤2^256 chunks, each a normal finite factor): exponent-split
    /// rescaling divides components by `2^k` stepwise with the
    /// exponent tracked here, instead of materializing a single
    /// `powi` factor that saturates/underflows on its own.
    fn mul_pow2_exp(&mut self, mut e: i32) {
        while e > 0 {
            let step = e.min(256);
            self.mul_factor(2f64.powi(step));
            e -= step;
        }
        while e < 0 {
            let step = e.max(-256);
            self.mul_factor(2f64.powi(step));
            e -= step;
        }
    }

    /// `v * self` with the power-of-ten applied in ≤100-decade chunks
    /// (exponent-split): a single `10.powi(exp)` factor is ±inf/0 for
    /// |exp| > ~308, which zeroed (or saturated) components whose true
    /// product is representable because `v` itself is huge/tiny in
    /// compensation (e.g. `1e308 × 10^-330`). Chunked application moves
    /// `v` monotonically toward its final magnitude and only saturates
    /// when the final value itself exceeds the f64 range (the f32
    /// clamp at the call site then bounds it); zero stays zero.
    fn scale_value(&self, v: f64) -> f64 {
        if v == 0.0 || !v.is_finite() {
            return v;
        }
        let mut out = v;
        let mut e = self.exp;
        while e > 100 {
            out *= 1e100;
            e -= 100;
        }
        while e < -100 {
            out /= 1e100;
            e += 100;
        }
        out * self.mantissa * 10f64.powi(e)
    }

    /// `v / self`, for expressing a true-units value in scaled units
    /// (same exponent-split chunking as [`Self::scale_value`]).
    fn divide_value(&self, v: f64) -> f64 {
        if v == 0.0 || !v.is_finite() {
            return v;
        }
        let mut out = v;
        let mut e = -self.exp;
        while e > 100 {
            out *= 1e100;
            e -= 100;
        }
        while e < -100 {
            out /= 1e100;
            e += 100;
        }
        out / self.mantissa * 10f64.powi(e)
    }
}

/// `floor(log2(mag))` for a positive finite magnitude, clamped to the
/// f64 exponent range: the `k` of the `2^k` exponent-split rescaling.
fn pow2_floor_exp(mag: f64) -> i32 {
    if !(mag > 0.0 && mag.is_finite()) {
        return 0;
    }
    (mag.log2().floor() as i32).clamp(-1074, 1023)
}

/// Divides every value by `2^e` stepwise in ≤256-exponent chunks
/// (power-of-two scaling is exact barring final underflow, so ratios
/// between components are preserved through the rescale).
fn divide_by_pow2_exp(values: &mut [f64], mut e: i32) {
    while e > 0 {
        let step = e.min(256);
        let d = 2f64.powi(step);
        for v in values.iter_mut() {
            *v /= d;
        }
        e -= step;
    }
    while e < 0 {
        let step = (-e).min(256);
        let d = 2f64.powi(step);
        for v in values.iter_mut() {
            *v *= d;
        }
        e += step;
    }
}

/// `v / 2^e` with the division applied in ≤256-exponent chunks.
fn div_pow2_exp(v: f64, e: i32) -> f64 {
    let mut out = [v];
    divide_by_pow2_exp(&mut out, e);
    out[0]
}

/// Normalizes a single value to `(mantissa, exp)` with the mantissa in
/// `[1, 2)` (or zero), so `v = mantissa × 2^exp` exactly (pow2 scaling
/// is exact barring final under/overflow of the mantissa itself).
fn normalize_pow2(v: f64) -> (f64, i32) {
    if v == 0.0 || !v.is_finite() {
        return (v, 0);
    }
    let e = pow2_floor_exp(v.abs());
    (div_pow2_exp(v, e), e)
}

/// `a × 2^ea + b × 2^eb`, normalized the same way. Each term is first
/// normalized on its own, then the smaller-exponent term is divided
/// down (in ≤256-exponent chunks) to the larger exponent before the
/// sum — a tiny term therefore keeps its OWN exponent instead of
/// underflowing against a sibling term or a shared cumulative scale
/// (the old CumScale-carried rebalance divided every rotated-eye
/// component by the same 10^shift, flushing tiny components to zero
/// even when a later opposite-huge ancestor would have restored
/// them). Terms more than ~1074 binary orders below the larger are
/// still flushed — they are below f64 resolution relative to the sum
/// in that component either way.
fn add_pow2_scaled(a: f64, ea: i32, b: f64, eb: i32) -> (f64, i32) {
    let (a, na) = normalize_pow2(a);
    let (b, nb) = normalize_pow2(b);
    let (ea, eb) = (ea.saturating_add(na), eb.saturating_add(nb));
    if a == 0.0 {
        return (b, eb);
    }
    if b == 0.0 {
        return (a, ea);
    }
    let e = ea.max(eb);
    let sum = div_pow2_exp(a, e - ea) + div_pow2_exp(b, e - eb);
    if sum == 0.0 {
        return (0.0, e);
    }
    let (m, ns) = normalize_pow2(sum);
    (m, e.saturating_add(ns))
}

/// Real scene/entry data keys for the placeholder-gated failure
/// unwraps in `collect_camera_objects` (mirrors the graph's
/// `ENTRY_DATA_KEYS`): a wrapper carrying any of these is the
/// authored scene/entry, not a placeholder around one.
const WRAPPER_DATA_KEYS: &[&str] = &[
    "general",
    "objects",
    "camera",
    "orthogonalprojection",
    "clearcolor",
    "clearenabled",
    "clearEnabled",
    "center",
    "eye",
    "up",
    "fov",
    "nearz",
    "farz",
    "camerashake",
    "camerashakeamplitude",
    "camerashakeroughness",
    "camerashakespeed",
    "cameraparallax",
    "cameraparallaxamount",
    "cameraparallaxdelay",
    "cameraparallaxmouseinfluence",
    "bloom",
    "bloomstrength",
    "bloomthreshold",
    "ambientcolor",
    "skylightcolor",
    "zoom",
    "id",
    "parent",
    "name",
    "visible",
    "origin",
    "scale",
    "angles",
    "size",
    "alignment",
    "copybackground",
    "alpha",
    "brightness",
    "color",
    "image",
    "model",
    "particle",
    "sound",
    "playbackmode",
    "volume",
    "mintime",
    "maxtime",
    "text",
    "pointsize",
    "font",
    "horizontalalign",
    "verticalalign",
    "anchor",
    "padding",
    "effects",
    "animation",
    "animationlayers",
    "instanceoverride",
    "parallaxDepth",
    "colorBlendMode",
    "attachment",
];

/// Collects every object with a `camera` key from the raw scene JSON, in scene order.
/// The scene, its `objects` array and each entry may sit behind
/// sole-`value` or binding-shaped wrappers (`{"user": …, "value": …}`,
/// `{"script": …, "value": …}` — project files wrap whole subtrees
/// that way); unwrapping all levels through
/// `scene_assets::unwrap_value` keeps the collection (and the entry
/// indices, which stay array positions) identical to the bare
/// spelling. A `{"value": null}` camera wrapper unwraps to null and
/// is not a camera.
pub fn collect_camera_objects(raw_scene: &Value) -> Vec<CameraObjectRef> {
    // Sole-element array wrappers (`[{"value": [{…objects…}]}]`,
    // `objects: [{"value": […]}]`, an entry held as `[{…}]`) unwrap
    // like the object wrappers at every level: the objects ARRAY
    // itself could sit behind one and was missed by the entries-only
    // unwrapping (an array's single element unwrapping to an array is
    // the objects array; an entry's single element unwrapping to an
    // object is the entry — indices stay array positions either way).
    fn unwrap_wrappers<'a>(mut v: &'a Value) -> &'a Value {
        loop {
            v = unwrap_camera_value(v);
            if let Value::Array(a) = v {
                if a.len() == 1 {
                    let inner = unwrap_camera_value(&a[0]);
                    if matches!(inner, Value::Object(_) | Value::Array(_)) {
                        v = inner;
                        continue;
                    }
                }
                return v;
            }
            // Multi-key wrapper at the scene root or an `objects`
            // entry (`{"value": {…}, "extra": …}`): both positions
            // (root, entry) require an object payload, so
            // failure-unwrap when the `value` member actually is an
            // object/array instead of losing the whole scene/entry.
            // Placeholder-gated: an object carrying real scene/entry
            // keys (`objects`, `general`, `camera`, `fov`, …) is the
            // authored scene/entry itself — its `value` member (a
            // field value like a property's) must not replace it.
            if matches!(v, Value::Object(_)) {
                // Complete scene/object key set (mirrors the graph's
                // `ENTRY_DATA_KEYS`): an authored entry carrying any
                // of these is data, not a placeholder wrapper — a
                // missing key let a real entry's `value` member
                // replace the whole entry.
                let failed = crate::scene_assets::failure_unwrap_gated(v, WRAPPER_DATA_KEYS);
                if !std::ptr::eq(failed, v)
                    && (failed.is_object() || matches!(failed, Value::Array(_)))
                {
                    v = failed;
                    continue;
                }
            }
            return v;
        }
    }
    fn unwrap_objects<'a>(mut v: &'a Value) -> Option<Vec<&'a Value>> {
        loop {
            v = unwrap_camera_value(v);
            match v {
                Value::Array(a) => {
                    if a.len() == 1 {
                        // Sole-element failure-unwrap too: a sole
                        // multi-key wrapper holding the array
                        // (`[{"value":[…],"extra":…}]`) unwraps when
                        // the candidate actually is an array.
                        // Placeholder/data-key gated like
                        // `unwrap_wrappers` above: a sole genuine
                        // entry carrying real entry keys plus a
                        // `value` member is the one-object list, not
                        // a wrapper around the objects array.
                        let inner = crate::scene_assets::failure_unwrap_gated(
                            unwrap_camera_value(&a[0]),
                            WRAPPER_DATA_KEYS,
                        );
                        if inner.as_array().is_some() {
                            v = inner;
                            continue;
                        }
                    }
                    return Some(a.iter().collect());
                }
                // Multi-key whole-field unwrap: `objects` held as
                // `{"value":[…objects…],"extra":…}` failure-unwraps
                // to its authored list (the raw object cannot be the
                // objects array, so its `value` member is), gated
                // like the sole-element branch above so a bare entry
                // object keeps its own `value` member.
                _ => {
                    let failed = crate::scene_assets::failure_unwrap_gated(v, WRAPPER_DATA_KEYS);
                    if failed.as_array().is_some() {
                        v = failed;
                        continue;
                    }
                    // Bare-object wrap: `objects` held as a single
                    // entry object reads as a one-object list (the
                    // graph's `sole_objects_array` twin) instead of
                    // losing every camera object.
                    if v.is_object() {
                        return Some(vec![v]);
                    }
                    return None;
                }
            }
        }
    }
    let Some(objects) = unwrap_wrappers(raw_scene)
        .get("objects")
        .and_then(unwrap_objects)
    else {
        return Vec::new();
    };
    objects
        .iter()
        .enumerate()
        .filter_map(|(object_index, o)| {
            let o = unwrap_wrappers(o);
            // Presence check failure-unwraps too: a multi-key
            // `{"value": null, "extra": …}` camera is an absent
            // camera (the raw object is not null, so the plain
            // unwrap reported a camera that does not exist), and
            // `{"value": {…}, "extra": …}` is a present one.
            let is_camera = o
                .get("camera")
                .map(crate::scene_assets::scalar_unwrapped)
                .is_some_and(|c| !c.is_null());
            is_camera.then(|| CameraObjectRef {
                object_index,
                fov: o.get("fov").cloned(),
            })
        })
        .collect()
}

/// Eye, look-at point and up vector for a camera at `origin` rotated by `angles`.
pub fn camera_basis(origin: Vec3, angles: Vec3) -> (Vec3, Vec3, Vec3) {
    // Sanitise every input up front: non-finite angles made the rotation
    // (and with it forward/up) NaN, and the centre fallback below only ran
    // for a finite origin, so a non-finite origin/rotation pair returned a
    // NaN triple. Non-finite components become 0 (angles) / 0 (origin,
    // per-component), leaving any finite components intact.
    let sane = |v: Vec3| {
        Vec3::new(
            if v.x.is_finite() { v.x } else { 0.0 },
            if v.y.is_finite() { v.y } else { 0.0 },
            if v.z.is_finite() { v.z } else { 0.0 },
        )
    };
    let origin = sane(origin);
    let angles = sane(angles);
    let rot = Quat::from_euler(EulerRot::ZYX, angles.z, angles.y, angles.x);
    camera_basis_from_quat(origin, rot)
}

/// Eye/look-at/up for a camera at `origin` with an already-composed world
/// rotation (ancestor transforms applied by [`active_camera`]).
fn camera_basis_from_quat(origin: Vec3, rot: Quat) -> (Vec3, Vec3, Vec3) {
    camera_basis_from_axes(origin, rot * Vec3::NEG_Z, rot * Vec3::Y, rot * Vec3::X)
}

/// Eye/look-at/up from already-composed basis axes (the full ancestor 3×3
/// applied to the camera axes by [`active_camera`]): forward/up are
/// normalised columns of that matrix — ancestor non-uniform scale/shear
/// genuinely rotates the axes, so a quaternion-only composition (which
/// drops scale) pointed the camera wrong under scaled parents. `right` is
/// the pitch-fallback up axis. Zero/non-finite columns fall back to the
/// unrotated axes.
fn camera_basis_from_axes(
    origin: Vec3,
    forward_raw: Vec3,
    up_raw: Vec3,
    right_raw: Vec3,
) -> (Vec3, Vec3, Vec3) {
    let sane_axis = |v: Vec3, fallback: Vec3| {
        // Normalise in f64: f32 `length_squared` overflows to infinity for
        // huge axes (normalize then yields a zero/NaN axis) and underflows
        // to 0 for tiny-but-valid ones (wrongly falling back).
        let len = ((v.x as f64).powi(2) + (v.y as f64).powi(2) + (v.z as f64).powi(2)).sqrt();
        if v.is_finite() && len > 0.0 && len.is_finite() {
            Vec3::new(
                (v.x as f64 / len) as f32,
                (v.y as f64 / len) as f32,
                (v.z as f64 / len) as f32,
            )
        } else {
            fallback
        }
    };
    let forward = sane_axis(forward_raw, Vec3::NEG_Z);
    let mut up = sane_axis(up_raw, Vec3::Y);
    let right = sane_axis(right_raw, Vec3::X);
    // Defensive: a finite rotation of finite axes is finite, but never hand
    // a non-finite up vector to look-at construction.
    if !up.is_finite() {
        up = Vec3::Y;
    }
    // Pitching a full 90 degrees makes the up vector parallel to the view direction, which
    // look-at matrices cannot orthonormalise (NaN). Fall back to the camera's local X axis,
    // ORTHOGONALIZED against forward: under a rank-deficient ancestor
    // (zero/sheared scale) the right axis can be parallel to forward
    // too, and the raw fallback stayed degenerate. Walk candidates
    // (right, then the world axes) and take the first whose
    // forward-orthogonal component is usable.
    if up.dot(forward).abs() > 0.999 {
        for cand in [
            right,
            Vec3::X,
            Vec3::Y,
            Vec3::Z,
            Vec3::NEG_X,
            Vec3::NEG_Y,
            Vec3::NEG_Z,
        ] {
            let d = forward.dot(cand) as f64;
            let ox = cand.x as f64 - forward.x as f64 * d;
            let oy = cand.y as f64 - forward.y as f64 * d;
            let oz = cand.z as f64 - forward.z as f64 * d;
            let len = (ox * ox + oy * oy + oz * oz).sqrt();
            if len > 1e-6 && len.is_finite() {
                up = Vec3::new((ox / len) as f32, (oy / len) as f32, (oz / len) as f32);
                break;
            }
        }
    }
    // The look-at point is `origin + forward` computed in f64, with the offset scaled up
    // when `origin` is large: at |origin| ~ 1e8 an f32 unit offset rounds away entirely
    // (`center == eye`), and even an exact f64 sum cast back to f32 loses it. look_at
    // only uses the direction, so a longer baseline keeps that direction representable.
    let max_abs = origin
        .to_array()
        .iter()
        .map(|v| v.abs() as f64)
        .fold(0.0f64, f64::max);
    let mut dist = (max_abs * 1e-3).max(1.0);
    let mut center = origin;
    for _ in 0..8 {
        center = Vec3::new(
            (origin.x as f64 + forward.x as f64 * dist) as f32,
            (origin.y as f64 + forward.y as f64 * dist) as f32,
            (origin.z as f64 + forward.z as f64 * dist) as f32,
        );
        if !origin.is_finite() {
            break;
        }
        if center.is_finite() && center != origin {
            break;
        }
        // Non-finite result: shrink towards the origin. Result rounded back onto
        // the origin (centre == eye after the f32 cast): escalate the baseline
        // instead, so the look-at direction stays representable.
        if center.is_finite() {
            dist *= 10.0;
        } else {
            // Mirror `point_along` in scene_graph: near f32::MAX the
            // finite-and-distinct window can be narrower than a 1000x
            // shrink step, so binary-search the largest distance whose
            // point is still finite (the predicate is monotone: the
            // feasible set is an interval containing 0).
            let at = |d: f64| {
                Vec3::new(
                    (origin.x as f64 + forward.x as f64 * d) as f32,
                    (origin.y as f64 + forward.y as f64 * d) as f32,
                    (origin.z as f64 + forward.z as f64 * d) as f32,
                )
            };
            let (mut lo, mut hi) = (0.0f64, dist);
            for _ in 0..80 {
                let mid = (lo + hi) / 2.0;
                if mid <= lo || mid >= hi {
                    break;
                }
                if at(mid).is_finite() {
                    lo = mid;
                } else {
                    hi = mid;
                }
            }
            let candidate = at(lo);
            if candidate.is_finite() && candidate != origin {
                center = candidate;
            }
            break;
        }
    }
    // The escalation can oscillate (overflow -> shrink -> rounds back to the eye) and
    // exhaust its tries with an invalid centre. Validate the result as a whole and
    // fall back to an explicit direction step: finite and different from the eye.
    if origin.is_finite() && !(center.is_finite() && center != origin) {
        let step = (max_abs * 0.25).max(1.0) as f32;
        let mut fallback = None;
        for cand in [
            forward * step,
            Vec3::NEG_Z * step,
            Vec3::X * step,
            Vec3::Y * step,
            Vec3::Z * step,
            Vec3::NEG_X * step,
            Vec3::NEG_Y * step,
        ] {
            let p = origin + cand;
            if p.is_finite() && p != origin {
                fallback = Some(p);
                break;
            }
        }
        if fallback.is_none() && origin != Vec3::ZERO {
            // Halve the dominant component towards zero: finite and distinct.
            let mut p = origin;
            let idx = origin
                .to_array()
                .iter()
                .enumerate()
                .max_by(|a, b| {
                    a.1.abs()
                        .partial_cmp(&b.1.abs())
                        .unwrap_or(std::cmp::Ordering::Equal)
                })
                .map(|(i, _)| i)
                .unwrap_or(0);
            p[idx] *= 0.5;
            if p.is_finite() && p != origin {
                fallback = Some(p);
            }
        }
        center = fallback.unwrap_or(origin + Vec3::NEG_Z);
    }
    (origin, center, up)
}

/// Resolves a raw JSON binding against live user properties for a
/// target-typed conversion (`convert`): nested `user` bindings
/// re-resolve as a whole each round (extracting a resolved object's
/// stale `value` directly would shrink-wrap an inner binding's
/// default and ignore the live property), and every non-convertible
/// resolution (Bool/Array/null/overflow/wrong-typed object) takes the
/// *innermost* binding default seen so far — the carried default is
/// updated every round, not only at the outermost binding, so a
/// doubly-nested binding whose resolutions ping-pong between the
/// outer and inner shapes still lands on the authored inner default
/// instead of spinning to the round cap. A repeated `current` value
/// proves a cycle (resolution is deterministic for fixed props):
/// the innermost convertible default recorded along the way wins.
/// Mirrors `resolve_bound_value` semantics.
pub(crate) fn resolve_bound_with<T: Clone>(
    raw: &serde_json::Value,
    props: &UserPropertyMap,
    convert: impl Fn(&serde_json::Value) -> Option<T>,
) -> Option<T> {
    let mut current = raw.clone();
    let mut carried_default: Option<serde_json::Value> = None;
    let mut innermost_default: Option<T> = None;
    let mut seen: Vec<serde_json::Value> = Vec::new();
    for _ in 0..32 {
        if seen.contains(&current) {
            return innermost_default;
        }
        seen.push(current.clone());
        let had_user = current.as_object().is_some_and(|o| o.contains_key("user"));
        let binding_default = current
            .as_object()
            .and_then(|o| o.get("value"))
            .filter(|v| !v.is_null())
            .cloned();
        if let Some(default) = &binding_default {
            carried_default = Some(default.clone());
            if let Some(converted) = convert(default) {
                innermost_default = Some(converted);
            }
        }
        // Next-round candidate for every non-convertible resolution:
        // this round's binding default, then the carried innermost
        // default from an earlier round.
        let fallback = binding_default.clone().or_else(|| carried_default.clone());
        let resolved = resolve_json_binding(&current, props);
        if let Some(converted) = convert(&resolved) {
            return Some(converted);
        }
        let next = match &resolved {
            serde_json::Value::Object(obj) if had_user => resolved.clone(),
            serde_json::Value::Object(obj) => match obj.get("value") {
                Some(inner) => inner.clone(),
                None => match fallback {
                    Some(inner) if inner != current => inner,
                    _ => return innermost_default,
                },
            },
            _ => match fallback {
                Some(inner) if inner != current => inner,
                _ => return innermost_default,
            },
        };
        current = next;
    }
    innermost_default
}

/// Numeric (`f32`) form of [`resolve_bound_with`]: finite numbers and
/// numeric strings convert (overflow to non-finite f32 fails, taking
/// the binding default like `resolve_bound_value`'s poison guard).
pub(crate) fn resolve_bound_number(
    raw: &serde_json::Value,
    props: &UserPropertyMap,
) -> Option<f32> {
    resolve_bound_with(raw, props, |v| match v {
        serde_json::Value::Number(n) => n.as_f64().map(|x| x as f32).filter(|x| x.is_finite()),
        serde_json::Value::String(s) => s.trim().parse::<f32>().ok().filter(|x| x.is_finite()),
        _ => None,
    })
}

/// String form of [`resolve_bound_with`] (particle `colorn` overrides):
/// only a JSON string converts; nested/wrong-typed resolutions take
/// the innermost authored string default.
pub(crate) fn resolve_bound_string(
    raw: &serde_json::Value,
    props: &UserPropertyMap,
) -> Option<String> {
    resolve_bound_with(raw, props, |v| match v {
        serde_json::Value::String(s) => Some(s.clone()),
        _ => None,
    })
}

fn fov_value(v: &Value, props: &UserPropertyMap) -> Option<f32> {
    let raw: serde_json::Value = serde_json::from_str(&v.to_json_string()).ok()?;
    // Mirror the general binding unwrap (`raw_number` in scene_graph): a
    // script-bound fov (`{"script": ..., "value": 50}`) carries its number
    // under `value`, and `resolve_json_binding` only unwraps `user` objects,
    // so unwrap `value` objects here (recursively, for nested bindings, with
    // a bounded number of unwrap rounds so a cyclic nesting cannot spin).
    resolve_bound_number(&raw, props)
}

/// The camera Wallpaper Engine uses: the last (bottom-most) visible camera object.
/// Visibility and transform resolve through the ancestor chain: a camera under
/// a hidden parent is not visible, and its eye/orientation compose every
/// ancestor's origin/angles/scale (parents by id, first index wins; missing,
/// self and cyclic parents terminate the walk, mirroring the scene graph).
pub fn active_camera(
    refs: &[CameraObjectRef],
    objects: &[SceneObject],
    props: &UserPropertyMap,
) -> Option<CameraView> {
    active_camera_with_attachments(refs, objects, props, &[])
}

/// `active_camera` with per-object puppet attachment offsets (aligned with
/// `objects` by index; missing entries are zero): each node's local matrix
/// is `T(attachment) * pivot`, so a camera hung off a puppet attachment
/// point — and every ancestor between it and the root — composes with that
/// translation included, matching the scene graph's world matrices.
pub fn active_camera_with_attachments(
    refs: &[CameraObjectRef],
    objects: &[SceneObject],
    props: &UserPropertyMap,
    attachments: &[Vec3],
) -> Option<CameraView> {
    active_camera_inner(refs, objects, props, attachments, &[])
}

/// `active_camera_with_attachments` plus the graph's CURRENT per-object
/// local transforms and own visibility (`(origin, angles, scale, visible)`
/// aligned with `objects` by index; `None`/missing entries fall back to
/// the authored bound values): script- and animation-written ancestor
/// transforms move the camera exactly as they move every other
/// descendant, instead of the composition re-deriving the chain from the
/// authored origin/angles/scale/visible bindings.
pub fn active_camera_with_attachments_and_current(
    refs: &[CameraObjectRef],
    objects: &[SceneObject],
    props: &UserPropertyMap,
    attachments: &[Vec3],
    current: &[Option<(Vec3, Vec3, Vec3, bool)>],
) -> Option<CameraView> {
    active_camera_inner(refs, objects, props, attachments, current)
}

fn active_camera_inner(
    refs: &[CameraObjectRef],
    objects: &[SceneObject],
    props: &UserPropertyMap,
    attachments: &[Vec3],
    current: &[Option<(Vec3, Vec3, Vec3, bool)>],
) -> Option<CameraView> {
    // No camera objects: skip the O(objects) id map and cycle arrays
    // this runs on every refresh for scripted-output scenes.
    if refs.is_empty() {
        return None;
    }
    let mut id_to_index: HashMap<i32, usize> = HashMap::new();
    for (i, obj) in objects.iter().enumerate() {
        if let Some(id) = obj.id {
            id_to_index.entry(id).or_insert(i);
        }
    }
    // Effective parents after the scene graph's index-sequential cycle
    // rooting (see `build_nodes` in scene_graph): replicated here so the
    // camera chain composes exactly the ancestors the graph keeps. A
    // per-walk truncation cannot reproduce which cycle member the
    // index-order walks root first (it depends on processing order).
    let eff_parents: Vec<Option<usize>> = {
        let n = objects.len();
        let mut parents: Vec<Option<usize>> = (0..n)
            .map(|i| {
                objects[i]
                    .parent
                    .and_then(|pid| id_to_index.get(&pid).copied())
                    .filter(|&p| p != i)
            })
            .collect();
        let mut state = vec![0u8; n];
        let mut walk_mark = vec![0u32; n];
        let mut walk_pos = vec![0usize; n];
        let mut walk_id: u32 = 0;
        for i in 0..n {
            if state[i] == 1 {
                continue;
            }
            if state[i] == 2 {
                parents[i] = None;
                continue;
            }
            walk_id += 1;
            let mut stack: Vec<usize> = vec![i];
            walk_mark[i] = walk_id;
            walk_pos[i] = 0;
            let mut cur = parents[i].filter(|&p| p < n);
            let mut cycle_at: Option<usize> = None;
            while let Some(c) = cur {
                if state[c] == 1 || (state[c] == 2 && c < i) {
                    break;
                }
                if walk_mark[c] == walk_id {
                    cycle_at = Some(walk_pos[c]);
                    break;
                }
                walk_mark[c] = walk_id;
                walk_pos[c] = stack.len();
                stack.push(c);
                cur = parents[c].filter(|&p| p < n);
            }
            match cycle_at {
                None => {
                    for &node in &stack {
                        state[node] = 1;
                    }
                }
                Some(0) => {
                    parents[i] = None;
                    state[i] = 2;
                    for &node in &stack[1..] {
                        state[node] = 0;
                    }
                }
                Some(k) => {
                    // Mirror the graph: root only the entry member.
                    parents[stack[k]] = None;
                    for &node in &stack {
                        state[node] = 1;
                    }
                }
            }
        }
        parents
    };
    let sane = |v: Vec3| {
        Vec3::new(
            if v.x.is_finite() { v.x } else { 0.0 },
            if v.y.is_finite() { v.y } else { 0.0 },
            if v.z.is_finite() { v.z } else { 0.0 },
        )
    };
    // Authored-path scale: a non-finite component becomes 1 (the
    // authored default), not 0 — `sane` zeroing a scale collapses
    // the camera matrix to a point.
    let sane_scale = |v: Vec3| {
        Vec3::new(
            if v.x.is_finite() { v.x } else { 1.0 },
            if v.y.is_finite() { v.y } else { 1.0 },
            if v.z.is_finite() { v.z } else { 1.0 },
        )
    };
    refs.iter().rev().find_map(|r| {
        // Ancestor chain, camera first: walk the EFFECTIVE parents up to
        // the root (post cycle-rooting, computed above), so composition
        // matches the scene graph exactly. The seen-guard/truncation
        // remains only as a safety net should a cycle survive rooting.
        let mut chain: Vec<usize> = Vec::new();
        let mut seen: HashSet<usize> = HashSet::new();
        let mut cur = r.object_index;
        let mut cycle_entry: Option<usize> = None;
        loop {
            if !seen.insert(cur) {
                cycle_entry = Some(cur);
                break;
            }
            if objects.get(cur).is_none() {
                return None;
            }
            chain.push(cur);
            match eff_parents.get(cur).copied().flatten() {
                Some(p) if p != cur => cur = p,
                _ => break,
            }
        }
        if let Some(entry) = cycle_entry {
            match chain.iter().position(|&i| i == entry) {
                Some(k) => chain.truncate(k + 1),
                None => chain.truncate(1),
            }
        }
        // A hidden ancestor hides the camera, exactly like any other layer
        // (current graph visibility when supplied, authored otherwise).
        if chain
            .iter()
            .any(|&i| match current.get(i).copied().flatten() {
                Some((_, _, _, visible)) => !visible,
                None => !resolve_bound_bool(&objects[i].visible, props),
            })
        {
            return None;
        }
        let local_trs = |idx: usize| -> (Vec3, Quat, Vec3) {
            // Current graph node transform (script/animation-written)
            // wins over the authored bound values when supplied.
            if let Some(Some((origin, angles, scale, _))) = current.get(idx).copied() {
                let origin = sane(origin);
                let angles = sane(angles);
                // Scale parity with the authored path below: a
                // non-finite component becomes 1, not 0 (which would
                // collapse the camera matrix to a point).
                let scale = sane_scale(scale);
                let quat = Quat::from_euler(EulerRot::ZYX, angles.z, angles.y, angles.x);
                return (origin, quat, scale);
            }
            let obj = &objects[idx];
            let origin = sane(parse_vec3_or(
                &resolve_bound_value(&obj.origin, props),
                Vec3::ZERO,
            ));
            let angles = sane(parse_vec3_or(
                &resolve_bound_value(&obj.angles, props),
                Vec3::ZERO,
            ));
            let scale = sane_scale(parse_vec3_or(
                &resolve_bound_value(&obj.scale, props),
                Vec3::ONE,
            ));
            let quat = Quat::from_euler(EulerRot::ZYX, angles.z, angles.y, angles.x);
            (origin, quat, scale)
        };
        // Compose nearest-parent-first: eye = T (R (S eye)) — the eye uses
        // the full TRS at each level — and the orientation is the full
        // composed 3x3 (R*S of every ancestor, nearest first, times the
        // camera's own R*S), *not* a quaternion product: non-uniform
        // ancestor scale (and the shear it induces with rotation) rotates
        // the camera axes, which a quat-only composition drops.
        // `camera_basis_from_axes` normalises the resulting columns.
        // Compose in f64 with per-level clamping to the finite f32 range:
        // huge-but-finite ancestor scales/origins multiplied in f32
        // overflowed to inf/NaN eyes and orientations even when the true
        // product is representable, and opposite-huge pairs cancelled only
        // in f64. Each node's effective origin is `origin + attachment`
        // (`T(attachment) * pivot`), the attachment itself sanitised.
        let clamp64 = |v: f64| -> f64 {
            if v.is_nan() {
                0.0
            } else {
                v.clamp(f32::MIN as f64, f32::MAX as f64)
            }
        };
        // Column-major 3x3 in f64.
        type Mat3x3 = [[f64; 3]; 3];
        let rot_scale = |quat: Quat, scale: Vec3| -> Mat3x3 {
            let r = Mat3::from_quat(quat);
            // Clamped like the ancestor-composed products below: each
            // entry stays in the finite f32 range in f64, so the
            // f64→f32 cast of the composed orientation cannot overflow
            // to infinity while the true product is representable.
            [
                [
                    clamp64(r.x_axis.x as f64 * scale.x as f64),
                    clamp64(r.x_axis.y as f64 * scale.x as f64),
                    clamp64(r.x_axis.z as f64 * scale.x as f64),
                ],
                [
                    clamp64(r.y_axis.x as f64 * scale.y as f64),
                    clamp64(r.y_axis.y as f64 * scale.y as f64),
                    clamp64(r.y_axis.z as f64 * scale.y as f64),
                ],
                [
                    clamp64(r.z_axis.x as f64 * scale.z as f64),
                    clamp64(r.z_axis.y as f64 * scale.z as f64),
                    clamp64(r.z_axis.z as f64 * scale.z as f64),
                ],
            ]
        };
        // Per-COLUMN exponent-split rescaling: each column is divided
        // by its own `2^k` (stepwise chunks, exact) with the exponent
        // tracked separately. A single GLOBAL rescale (the previous
        // scheme) divided every column by the largest entry's power:
        // a column whose entries sat >1e308 below the dominant column
        // (opposite-huge non-uniform ancestor scales) underflowed to
        // zero during the chunked division and its axis direction was
        // lost even though the column alone was perfectly
        // representable. Per-column exponents preserve every column;
        // positive per-column factors preserve each column direction
        // and the determinant sign, and the mirrored inverse at the
        // end divides ROW r by `2^E_r` (the exact inverse scaling).
        let normalize_columns = |m: &Mat3x3| -> (Mat3x3, [i32; 3]) {
            let mut scaled = *m;
            let mut exps = [0i32; 3];
            for col in 0..3 {
                let col_max = scaled[col].iter().fold(0.0f64, |a, v| a.max(v.abs()));
                if col_max > 0.0 && col_max.is_finite() {
                    let e = pow2_floor_exp(col_max);
                    divide_by_pow2_exp(&mut scaled[col], e);
                    exps[col] = e;
                }
            }
            (scaled, exps)
        };
        // `A * v` for `A = A_scaled * diag(2^a_exp)`, returned as
        // `(w, emax)` with `A * v = 2^emax * w`: each term is divided
        // by `2^(emax - a_exp[i])` in chunks before the sum, so no
        // intermediate product overflows/underflows a single `powi`
        // factor (the eye apply previously multiplied the UNSCALED
        // ancestor matrix, overflowing to inf before any rescale).
        let apply_scaled = |a_scaled: &Mat3x3, a_exp: &[i32; 3], v: [f64; 3]| -> ([f64; 3], i32) {
            let emax = (0..3)
                .filter(|&i| v[i] != 0.0)
                .map(|i| a_exp[i])
                .max()
                .unwrap_or(0);
            let mut out = [0.0f64; 3];
            for row in 0..3 {
                let mut sum = 0.0f64;
                for i in 0..3 {
                    sum += a_scaled[i][row] * div_pow2_exp(v[i], emax - a_exp[i]);
                }
                out[row] = sum;
            }
            (out, emax)
        };
        // `A * v` for the eye, whose components carry PER-COMPONENT
        // pow2 exponents (`true_v[i] = v[i] × 2^v_exp[i]`): each
        // output row factors its OWN exponent
        // `emax_row = max_i(v_exp[i] + a_exp[i])` over that row's
        // contributing terms, each term divided by its own
        // `2^(emax_row - (v_exp[i] + a_exp[i]))` in chunks. A tiny eye
        // component therefore keeps its own exponent through the apply
        // (and the origin addition below) instead of being flushed by
        // a shared cumulative-scale division.
        let apply_scaled_exp = |a_scaled: &Mat3x3,
                                a_exp: &[i32; 3],
                                v: [f64; 3],
                                v_exp: &[i32; 3]|
         -> ([f64; 3], [i32; 3]) {
            // Per-ROW factored exponents (no global emax): a component
            // whose terms all carry tiny exponents keeps its own
            // exponent instead of being divided down by a sibling
            // component's huge exponent into f64 underflow — a later
            // opposite-huge ancestor can still restore it. Each row's
            // emax covers only that row's contributing terms.
            let mut out = [0.0f64; 3];
            let mut out_exp = [0i32; 3];
            for row in 0..3 {
                let emax = (0..3)
                    .filter(|&i| v[i] != 0.0 && a_scaled[i][row] != 0.0)
                    .map(|i| v_exp[i].saturating_add(a_exp[i]))
                    .max()
                    .unwrap_or(0);
                let mut sum = 0.0f64;
                for i in 0..3 {
                    // Skip zero entries: a zero factor times a huge
                    // `div_pow2_exp` shift can overflow to infinity
                    // (`0 * inf` = NaN) and poison the whole row.
                    if v[i] == 0.0 || a_scaled[i][row] == 0.0 {
                        continue;
                    }
                    sum += a_scaled[i][row]
                        * div_pow2_exp(v[i], emax - v_exp[i].saturating_add(a_exp[i]));
                }
                out[row] = sum;
                out_exp[row] = emax;
            }
            (out, out_exp)
        };
        let attachment_of =
            |idx: usize| -> Vec3 { sane(attachments.get(idx).copied().unwrap_or(Vec3::ZERO)) };
        let (origin0, local_quat, local_scale) = local_trs(r.object_index);
        let att0 = attachment_of(r.object_index);
        // True eye = eye64[i] × 2^eye_exp[i] per component (each
        // mantissa normalized to [1, 2) or zero): per-component pow2
        // exponents keep repeated extreme factors from overflowing or
        // underflowing before opposite-huge factors cancel them, and
        // a tiny component keeps its own exponent instead of being
        // divided away by a shared cumulative scale. (The orientation
        // carries per-column pow2 exponents instead — see
        // `normalize_columns`.)
        let mut eye64 = [0.0f64; 3];
        let mut eye_exp = [0i32; 3];
        for i in 0..3 {
            let origin_i = [
                origin0.x as f64 + att0.x as f64,
                origin0.y as f64 + att0.y as f64,
                origin0.z as f64 + att0.z as f64,
            ][i];
            let (m, e) = normalize_pow2(origin_i);
            eye64[i] = m;
            eye_exp[i] = e;
        }
        let (mut orient, mut orient_col_exp) =
            normalize_columns(&rot_scale(local_quat, local_scale));
        for &anc in &chain[1..] {
            let (a_origin, a_quat, a_scale) = local_trs(anc);
            let a_att = attachment_of(anc);
            let a_mat = rot_scale(a_quat, a_scale);
            let (a_scaled, a_exp) = normalize_columns(&a_mat);
            // `a_mat` is already R*S: apply it ONCE to the eye (scaling
            // first and multiplying again applied S twice), via the
            // per-column scaled matrix with per-component eye
            // exponents, so the product cannot overflow to inf before
            // a later opposite-huge ancestor cancels it. The ancestor
            // origin is then added PER COMPONENT in exponent-split
            // form (`add_pow2_scaled`): the CumScale-carried division
            // this replaces divided every rotated component by the
            // same 10^shift when the cumulative exponent went below
            // -100, flushing tiny rotated components to zero even
            // when the origin component they sat in was zero and a
            // later ancestor would have restored them.
            let (rotated, rotated_exp) = apply_scaled_exp(&a_scaled, &a_exp, eye64, &eye_exp);
            let origin_true = [
                a_origin.x as f64 + a_att.x as f64,
                a_origin.y as f64 + a_att.y as f64,
                a_origin.z as f64 + a_att.z as f64,
            ];
            // A zero ancestor matrix erases the rotated eye entirely:
            // the addition below then yields exactly this ancestor's
            // origin per component (rotated term is zero), with the
            // per-component exponents reset by the normalization.
            for i in 0..3 {
                let (m, e) = add_pow2_scaled(rotated[i], rotated_exp[i], origin_true[i], 0);
                eye64[i] = m;
                eye_exp[i] = e;
            }
            // Unclamped through the composition: clamping each ancestor
            // step to the f32 range destroys opposite-huge cancellation
            // (a huge rotated eye brought back into range by the next
            // ancestor's origin). Only the final eye casts/clamps.
            // Compose per column: `A * orient_col_j`, factored through
            // the scaled ancestor matrix, then renormalize the product
            // column by its own `2^k` and accumulate its exponent
            // (`E_j += emax + k`). Entries stay ≤ ~2 throughout, so no
            // product can overflow f64 mid-chain, and a column that is
            // tiny next to its siblings keeps its own exponent instead
            // of underflowing against the global maximum.
            for col in 0..3 {
                let (w, emax) = apply_scaled(&a_scaled, &a_exp, orient[col]);
                let col_max = w.iter().fold(0.0f64, |a, v| a.max(v.abs()));
                let ne = if col_max > 0.0 && col_max.is_finite() {
                    pow2_floor_exp(col_max)
                } else {
                    0
                };
                let mut scaled_col = w;
                divide_by_pow2_exp(&mut scaled_col, ne);
                orient[col] = scaled_col;
                orient_col_exp[col] += emax + ne;
            }
        }
        // Materialize per component in ≤256-exponent chunks
        // (`mantissa × 2^exp`): a component whose true value exceeds
        // the f64 range saturates to ±inf here and clamp64 bounds it
        // to the f32 range; a tiny component underflows only when its
        // true value itself is below the f64 range.
        let eye = Vec3::new(
            clamp64(div_pow2_exp(eye64[0], -eye_exp[0])) as f32,
            clamp64(div_pow2_exp(eye64[1], -eye_exp[1])) as f32,
            clamp64(div_pow2_exp(eye64[2], -eye_exp[2])) as f32,
        );
        // Basis axes and determinant from the f64 composed orientation:
        // casting each entry to f32 first clamps opposite-huge columns
        // to f32::MAX, destroying their ratio (and the determinant's
        // sign at extreme scales) before normalisation ever sees them.
        // Normalise each column in f64, then cast the unit axes.
        // The composed orientation is already per-column normalized
        // (every column's max entry in [1, 2), or zero) with its true
        // magnitude carried in `orient_col_exp`: the determinant below
        // cannot overflow (entries ≤ 2) and no column was ever divided
        // by a sibling's magnitude, so tiny columns keep their
        // direction. The mirrored-world matrix below is built from
        // these scaled columns, with the inverse divided back by
        // `2^E_row` per row.
        let orient_scaled = orient;
        let orient_col_exp_final = orient_col_exp;
        let det64 = {
            let (c0, c1, c2) = (orient_scaled[0], orient_scaled[1], orient_scaled[2]);
            c0[0] * (c1[1] * c2[2] - c1[2] * c2[1]) - c0[1] * (c1[0] * c2[2] - c1[2] * c2[0])
                + c0[2] * (c1[0] * c2[1] - c1[1] * c2[0])
        };
        let unit_axis = |col: [f64; 3], fallback: Vec3| -> Vec3 {
            // Per-column rescale first: squared entries of a huge finite
            // column overflow f64 even after the global rescale when
            // another column carried an infinite entry.
            let col_max = col.iter().fold(0.0f64, |m, v| m.max(v.abs()));
            let col = if col_max > 0.0 && col_max.is_finite() {
                [col[0] / col_max, col[1] / col_max, col[2] / col_max]
            } else {
                col
            };
            let len = (col[0] * col[0] + col[1] * col[1] + col[2] * col[2]).sqrt();
            if len > 0.0 && len.is_finite() {
                Vec3::new(
                    (col[0] / len) as f32,
                    (col[1] / len) as f32,
                    (col[2] / len) as f32,
                )
            } else {
                fallback
            }
        };
        let forward = unit_axis(
            [
                -orient_scaled[2][0],
                -orient_scaled[2][1],
                -orient_scaled[2][2],
            ],
            Vec3::NEG_Z,
        );
        let up_axis = unit_axis(orient_scaled[1], Vec3::Y);
        let right_axis = unit_axis(orient_scaled[0], Vec3::X);
        let (eye, center, up) = camera_basis_from_axes(eye, forward, up_axis, right_axis);
        // Mirrored ancestor chain (`det(orient) < 0`, computed in f64
        // above): carry the inverse world matrix as the view instead of
        // reducing to eye/center/up, whose look-at basis would silently
        // un-mirror the image. Non-finite inverses fall back to the
        // basis triple. The world is built from the per-column scaled
        // orientation (entries ≤ 2), not the unscaled f64 orientation
        // clamped to f32::MAX (which destroyed column ratios at huge
        // scales); the true world is `W_scaled * diag(2^E)`, so its
        // inverse is `diag(2^-E) * W_scaled^-1` — row r of the scaled
        // inverse (linear part and translation alike) divides by
        // `2^E_r` through the chunked `div_pow2_exp`, saturating per
        // entry at the final f32 clamp.
        // Rank-deficient guard: a (near-)zero determinant — composed
        // columns near-parallel after a zero/sheared ancestor scale,
        // where the computed det is a tiny negative rounding residue —
        // must not invert into a huge garbage view matrix. The scaled
        // columns each carry max-entry in [1, 2), so |det| relative to
        // the column-norm product is the singularity ratio (1 for
        // orthogonal columns); only a clearly negative, clearly
        // non-singular det takes the inverse path.
        let det_singular = {
            let norm = |c: [f64; 3]| (c[0] * c[0] + c[1] * c[1] + c[2] * c[2]).sqrt();
            let prod = norm(orient_scaled[0]) * norm(orient_scaled[1]) * norm(orient_scaled[2]);
            prod <= 0.0 || !prod.is_finite() || det64.abs() / prod <= 1e-6
        };
        let view_matrix = if det64 < 0.0 && !det_singular {
            let cast_col = |col: [f64; 3]| {
                Vec3::new(
                    clamp64(col[0]) as f32,
                    clamp64(col[1]) as f32,
                    clamp64(col[2]) as f32,
                )
            };
            let world = Mat4::from_cols(
                cast_col(orient_scaled[0]).extend(0.0),
                cast_col(orient_scaled[1]).extend(0.0),
                cast_col(orient_scaled[2]).extend(0.0),
                Vec4::new(eye.x, eye.y, eye.z, 1.0),
            );
            let inv_scaled = world.inverse();
            let mut inv_arr = inv_scaled.to_cols_array();
            if inv_scaled.is_finite() {
                // Column-major flat array: index = col*4 + row; rows
                // 0..3 of every column (linear part + translation)
                // rescale, the bottom row is untouched.
                for entry in inv_arr.iter_mut().enumerate() {
                    let row = entry.0 % 4;
                    if row < 3 {
                        *entry.1 = clamp64(div_pow2_exp(*entry.1 as f64, orient_col_exp_final[row]))
                            as f32;
                    }
                }
            }
            let inv = Mat4::from_cols_array(&inv_arr);
            inv.is_finite().then_some(inv)
        } else {
            None
        };
        Some(CameraView {
            eye,
            center,
            up,
            fov_degrees: r
                .fov
                .as_ref()
                .and_then(|f| fov_value(f, props))
                .filter(|f| *f > 0.0 && *f < 180.0),
            view_matrix,
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use truongpaper_we_formats::parse_scene_json;

    const SCENE: &str = r#"{
        "camera": { "center": "0 0 -1", "eye": "0 0 0", "up": "0 1 0" },
        "general": {},
        "objects": [
            { "id": 1, "name": "a", "camera": "default", "origin": "1 2 3", "fov": 40 },
            { "id": 2, "name": "img", "image": "models/x.json", "origin": "0 0 0" },
            { "id": 3, "name": "b", "camera": "default", "origin": "0 0 6",
              "fov": { "user": "camfov", "value": 50 } },
            { "id": 4, "name": "c", "camera": "default", "origin": "9 9 9", "visible": false }
        ]
    }"#;

    #[test]
    fn bottom_most_visible_camera_wins() {
        let raw = Value::parse(SCENE).unwrap();
        let scene = parse_scene_json(SCENE).unwrap();
        let refs = collect_camera_objects(&raw);
        assert_eq!(
            refs.iter().map(|r| r.object_index).collect::<Vec<_>>(),
            [0, 2, 3]
        );
        let props = UserPropertyMap::new();
        let view = active_camera(&refs, &scene.objects, &props).unwrap();
        assert_eq!(view.eye, Vec3::new(0.0, 0.0, 6.0));
        assert!((view.center - Vec3::new(0.0, 0.0, 5.0)).length() < 1e-6);
        assert!((view.up - Vec3::Y).length() < 1e-6);
        assert_eq!(view.fov_degrees, Some(50.0));
        // Only the first camera left: it is used with its plain fov.
        let view = active_camera(&refs[..1], &scene.objects, &props).unwrap();
        assert_eq!(
            (view.eye, view.fov_degrees),
            (Vec3::new(1.0, 2.0, 3.0), Some(40.0))
        );
        assert!(active_camera(&refs[2..], &scene.objects, &props).is_none());
    }

    #[test]
    fn round41_collect_camera_objects_array_wrappers() {
        // Sole-element array wrappers around the objects array and
        // around individual entries unwrap like object wrappers.
        let raw = Value::parse(r#"{"objects": [{"value": [{"camera": {}, "fov": 60}]}]}"#).unwrap();
        let refs = collect_camera_objects(&raw);
        assert_eq!(refs.len(), 1, "{refs:?}");
        assert_eq!(refs[0].object_index, 0);
        let raw = Value::parse(r#"{"objects": [[{"camera": {}}], {"name": "x"}]}"#).unwrap();
        let refs = collect_camera_objects(&raw);
        assert_eq!(refs.len(), 1, "{refs:?}");
        assert_eq!(refs[0].object_index, 0);
        // Binding-shaped objects array (`{"user": …, "value": […]}`).
        let raw = Value::parse(r#"{"objects": {"user": "u", "value": [{"camera": {}}]}}"#).unwrap();
        let refs = collect_camera_objects(&raw);
        assert_eq!(refs.len(), 1, "{refs:?}");
        assert_eq!(refs[0].object_index, 0);
        // Multi-key whole-field wrapper failure-unwraps to its list,
        // both bare and behind a sole-element array.
        let raw = Value::parse(r#"{"objects": {"value": [{"camera": {}}], "extra": 1}}"#).unwrap();
        let refs = collect_camera_objects(&raw);
        assert_eq!(refs.len(), 1, "{refs:?}");
        assert_eq!(refs[0].object_index, 0);
        let raw =
            Value::parse(r#"{"objects": [{"value": [{"camera": {}}], "extra": 1}]}"#).unwrap();
        let refs = collect_camera_objects(&raw);
        assert_eq!(refs.len(), 1, "{refs:?}");
        assert_eq!(refs[0].object_index, 0);
    }

    #[test]
    fn fov_follows_user_property() {
        let raw = Value::parse(SCENE).unwrap();
        let scene = parse_scene_json(SCENE).unwrap();
        let refs = collect_camera_objects(&raw);
        let mut props = UserPropertyMap::new();
        props.insert("camfov".into(), serde_json::json!(60));
        let view = active_camera(&refs, &scene.objects, &props).unwrap();
        assert_eq!(view.fov_degrees, Some(60.0));
    }

    #[test]
    fn camera_basis_rotates_forward_and_up() {
        let (eye, center, up) =
            camera_basis(Vec3::ZERO, Vec3::new(0.0, std::f32::consts::FRAC_PI_2, 0.0));
        assert_eq!(eye, Vec3::ZERO);
        // Yaw +90 deg about Y turns -Z into -X.
        assert!((center - Vec3::NEG_X).length() < 1e-5);
        assert!((up - Vec3::Y).length() < 1e-5);
    }

    #[test]
    fn fully_pitched_camera_still_has_a_finite_up_vector() {
        let (eye, center, up) =
            camera_basis(Vec3::ZERO, Vec3::new(std::f32::consts::FRAC_PI_2, 0.0, 0.0));
        assert!(eye.is_finite() && center.is_finite() && up.is_finite());
        let forward = (center - eye).normalize();
        assert!(up.dot(forward).abs() < 0.01, "up {up} vs forward {forward}");
    }

    #[test]
    fn basis_keeps_its_direction_at_huge_origins() {
        // At |origin| = 1e8 a unit offset rounds away in f32; the scaled baseline keeps
        // center-eye pointing along -Z.
        let (eye, center, _) = camera_basis(Vec3::splat(1e8), Vec3::ZERO);
        let dir = (center - eye).normalize();
        assert!(
            (dir - Vec3::NEG_Z).length() < 1e-3,
            "eye {eye} center {center} dir {dir}"
        );
    }

    #[test]
    fn camera_basis_sanitizes_non_finite_inputs() {
        let (eye, center, up) = camera_basis(
            Vec3::new(f32::NAN, 2.0, f32::INFINITY),
            Vec3::new(f32::INFINITY, 0.0, f32::NAN),
        );
        assert_eq!(eye, Vec3::new(0.0, 2.0, 0.0));
        assert!(eye.is_finite() && center.is_finite() && up.is_finite());
        assert!(center != eye);
    }

    #[test]
    fn ancestor_scale_shears_camera_orientation() {
        // Parent scale (2,1,1) over a yaw-45 camera: the composed 3x3
        // S(2,1,1)*R_y(45) maps -Z to (-2 sin45, 0, -cos45), NOT the
        // quaternion-only (-sin45, 0, -cos45).
        let scene_json = r#"{
            "camera": { "center": "0 0 -1", "eye": "0 0 0", "up": "0 1 0" },
            "general": {},
            "objects": [
                { "id": 1, "name": "parent", "origin": "0 0 0", "scale": "2 1 1" },
                { "id": 2, "name": "cam", "parent": 1, "camera": "default",
                  "origin": "0 0 0", "angles": "0 0.7853981633974483 0", "fov": 40 }
            ]
        }"#;
        let raw = Value::parse(scene_json).unwrap();
        let scene = parse_scene_json(scene_json).unwrap();
        let refs = collect_camera_objects(&raw);
        let view = active_camera(&refs, &scene.objects, &UserPropertyMap::new()).unwrap();
        let dir = (view.center - view.eye).normalize();
        let expected = Vec3::new(-0.894_427_2, 0.0, -0.447_213_6);
        assert!(
            (dir - expected).length() < 1e-4,
            "forward {dir} != sheared {expected}"
        );
    }

    #[test]
    fn round12_cycle_rooting_attachment_and_huge_axes() {
        // Parent cycle reachable from the camera: index-sequential parity
        // with the scene graph roots `p` (processed first; its parent is
        // cleared there) and keeps the camera parented to it, so the
        // rooted ancestor's origin IS composed.
        let scene_json = r#"{"objects":[
            { "id": 1, "name": "p", "parent": 2, "origin": "100 0 0" },
            { "id": 2, "name": "cam", "parent": 1, "camera": "default", "origin": "1 2 3", "fov": 40 }
        ]}"#;
        let raw = Value::parse(scene_json).unwrap();
        let scene = parse_scene_json(scene_json).unwrap();
        let refs = collect_camera_objects(&raw);
        let view = active_camera(&refs, &scene.objects, &UserPropertyMap::new()).unwrap();
        assert_eq!(view.eye, Vec3::new(101.0, 2.0, 3.0));
        // Self-parent ancestor: it is its own cycle member (rooted), and
        // the camera stays parented to the rooted ancestor.
        let scene_json = r#"{"objects":[
            { "id": 3, "name": "p", "parent": 3, "origin": "100 0 0" },
            { "id": 2, "name": "cam", "parent": 3, "camera": "default", "origin": "1 2 3", "fov": 40 }
        ]}"#;
        let raw = Value::parse(scene_json).unwrap();
        let scene = parse_scene_json(scene_json).unwrap();
        let refs = collect_camera_objects(&raw);
        let view = active_camera(&refs, &scene.objects, &UserPropertyMap::new()).unwrap();
        assert_eq!(view.eye, Vec3::new(101.0, 2.0, 3.0));
        // Puppet attachment offsets compose as T(attachment) * pivot at
        // both the camera and its ancestor.
        let scene_json = r#"{"objects":[
            { "id": 1, "name": "p", "origin": "100 0 0" },
            { "id": 2, "name": "cam", "parent": 1, "camera": "default", "origin": "1 2 3", "fov": 40 }
        ]}"#;
        let raw = Value::parse(scene_json).unwrap();
        let scene = parse_scene_json(scene_json).unwrap();
        let refs = collect_camera_objects(&raw);
        let attachments = [Vec3::new(5.0, 0.0, 0.0), Vec3::new(0.0, 10.0, 0.0)];
        let view = active_camera_with_attachments(
            &refs,
            &scene.objects,
            &UserPropertyMap::new(),
            &attachments,
        )
        .unwrap();
        assert_eq!(view.eye, Vec3::new(106.0, 12.0, 3.0));
        // f64 axis normalisation: huge and tiny axes keep their direction.
        let (eye, center, _) =
            camera_basis_from_axes(Vec3::ZERO, Vec3::new(1e30, 1e30, 0.0), Vec3::Y, Vec3::X);
        let dir = (center - eye).normalize();
        assert!(
            (dir - Vec3::new(0.7071068, 0.7071068, 0.0)).length() < 1e-5,
            "{dir}"
        );
        let (eye, center, _) =
            camera_basis_from_axes(Vec3::ZERO, Vec3::new(1e-30, 0.0, 0.0), Vec3::Y, Vec3::X);
        let dir = (center - eye).normalize();
        assert!((dir - Vec3::X).length() < 1e-5, "{dir}");
    }

    #[test]
    fn scene_without_cameras_has_none() {
        let raw = Value::parse(r#"{"objects":[{"image":"x"}]}"#).unwrap();
        assert!(collect_camera_objects(&raw).is_empty());
    }

    #[test]
    fn fov_re_resolves_nested_user_binding_default() {
        // The outer binding's default is itself a user binding: resolving
        // the outer first yields the inner object, which must resolve
        // against live props (60), not unwrap to its stale default (50).
        let v = Value::parse(r#"{"user":"missing","value":{"user":"camfov","value":50}}"#).unwrap();
        let mut props = UserPropertyMap::new();
        props.insert("camfov".into(), serde_json::json!(60));
        assert_eq!(fov_value(&v, &props), Some(60.0));
    }

    #[test]
    fn round14_fov_bool_and_conditional_bindings_take_default() {
        // Conditional binding resolves to a Bool under
        // `resolve_json_binding`; numeric fov semantics
        // (`resolve_bound_value`) take the binding default (50), not
        // the bool-as-number and not None.
        let v = Value::parse(r#"{"user":{"name":"mode","condition":"2"},"value":50}"#).unwrap();
        let mut props = UserPropertyMap::new();
        props.insert("mode".into(), serde_json::json!(2));
        assert_eq!(fov_value(&v, &props), Some(50.0));
        // Plain bool user property likewise falls back to the default.
        let v = Value::parse(r#"{"user":"flag","value":50}"#).unwrap();
        let mut props = UserPropertyMap::new();
        props.insert("flag".into(), serde_json::json!(true));
        assert_eq!(fov_value(&v, &props), Some(50.0));
    }

    #[test]
    fn round15_fov_array_and_overflow_resolutions_take_binding_default() {
        // An array-valued user property is non-numeric for f32: the
        // binding default (50) wins, re-resolved, not None.
        let v = Value::parse(r#"{"user":"camfov","value":50}"#).unwrap();
        let mut props = UserPropertyMap::new();
        props.insert("camfov".into(), serde_json::json!([1, 2, 3]));
        assert_eq!(fov_value(&v, &props), Some(50.0));
        // A plain sole-element array (no binding) resolves through the
        // sole-array scalar unwrap in `resolve_json_binding` (the same
        // sole-array tolerance the binding paths accept): `[50]` is 50.
        let v = Value::parse(r#"[50]"#).unwrap();
        assert_eq!(fov_value(&v, &props), Some(50.0));
        // Overflow numeric resolutions (beyond f32) likewise fall back
        // to the binding default instead of Some(inf).
        props.insert("camfov".into(), serde_json::json!("1e39"));
        let v = Value::parse(r#"{"user":"camfov","value":50}"#).unwrap();
        assert_eq!(fov_value(&v, &props), Some(50.0));
        let v = Value::parse(r#"1e39"#).unwrap();
        assert_eq!(fov_value(&v, &props), None);
    }

    #[test]
    fn round18_fov_doubly_nested_ping_pong_takes_innermost_default() {
        // Outer binding A (default B) and inner binding B (default 50)
        // whose live properties are wrapper objects pointing at each
        // other's binding shape: resolution ping-pongs A -> {value:B}
        // -> B -> {value:A} -> A … The innermost authored default (50)
        // must win instead of spinning to the round cap → None.
        let a = r#"{"user":"a","value":{"user":"b","value":50}}"#;
        let b = r#"{"user":"b","value":50}"#;
        let mut props = UserPropertyMap::new();
        props.insert(
            "a".into(),
            serde_json::json!({"value": serde_json::from_str::<serde_json::Value>(b).unwrap()}),
        );
        props.insert(
            "b".into(),
            serde_json::json!({"value": serde_json::from_str::<serde_json::Value>(a).unwrap()}),
        );
        let v = Value::parse(a).unwrap();
        assert_eq!(fov_value(&v, &props), Some(50.0));
        // Wrong-typed outer resolution still lands on the nested
        // binding's live property, not its stale default.
        let v = Value::parse(r#"{"user":"flag","value":{"user":"camfov","value":50}}"#).unwrap();
        let mut props = UserPropertyMap::new();
        props.insert("flag".into(), serde_json::json!(true));
        props.insert("camfov".into(), serde_json::json!(60));
        assert_eq!(fov_value(&v, &props), Some(60.0));
    }

    #[test]
    fn round14_camera_uses_current_ancestor_transform_and_visibility() {
        // Authored parent origin (100,0,0); the graph's current node
        // state moved it to (5,0,0) (script/animation write): the eye
        // composes the current transform, and a currently-hidden
        // ancestor hides the camera despite the authored visible=true.
        let json = r#"{"camera":{"center":"0 0 -1","eye":"0 0 0","up":"0 1 0"},"general":{},"objects":[
                {"id":1,"name":"parent","origin":"100 0 0"},
                {"id":2,"name":"cam","parent":1,"camera":"default","origin":"0 0 0","fov":40}
            ]}"#;
        let scene = parse_scene_json(json).unwrap();
        let raw = Value::parse(json).unwrap();
        let refs = collect_camera_objects(&raw);
        let props = UserPropertyMap::new();
        let visible = vec![
            Some((Vec3::new(5.0, 0.0, 0.0), Vec3::ZERO, Vec3::ONE, true)),
            Some((Vec3::ZERO, Vec3::ZERO, Vec3::ONE, true)),
        ];
        let view = active_camera_with_attachments_and_current(
            &refs,
            &scene.objects,
            &props,
            &[],
            &visible,
        )
        .unwrap();
        assert_eq!(view.eye, Vec3::new(5.0, 0.0, 0.0), "{view:?}");
        let hidden = vec![
            Some((Vec3::new(5.0, 0.0, 0.0), Vec3::ZERO, Vec3::ONE, false)),
            Some((Vec3::ZERO, Vec3::ZERO, Vec3::ONE, true)),
        ];
        assert!(active_camera_with_attachments_and_current(
            &refs,
            &scene.objects,
            &props,
            &[],
            &hidden
        )
        .is_none());
        // Without current states the authored origin (100,0,0) applies.
        let authored = active_camera(&refs, &scene.objects, &props).unwrap();
        assert_eq!(authored.eye, Vec3::new(100.0, 0.0, 0.0), "{authored:?}");
    }

    #[test]
    fn round40_cumscale_exponent_split_and_camera_bindings() {
        // (16) Exponent-split reconstruction: huge/tiny components whose
        // true product is representable survive exponents past ±308
        // (a single `powi` factor was 0/inf there).
        let mut cum = CumScale::unit();
        cum.mul_factor(1e308);
        cum.mul_factor(1e308);
        // 1e-330-ish true value from a huge component / cumulative 1e616:
        // scale_value(1e308) with exp 616 -> ~1e-308, not 0 via powi(616)=inf...
        // (here: 1e308 * 1e616 saturates only at the f64 clamp upstream;
        // the representable direction is division)
        let down = cum.divide_value(1e308);
        assert!(down.is_finite() && down > 0.0, "{down}");
        assert!((down / 1e-308 - 1.0).abs() < 1e-6, "{down}");
        let up = cum.scale_value(1e-308);
        assert!(up.is_finite() && up > 0.0, "{up}");
        assert!((up / 1e308 - 1.0).abs() < 1e-6, "{up}");
        // Roundtrip through a deep exponent past the single-`powi`
        // range: `1e308 × 10^-330` is representable (~1e-22) but a
        // lone `10.powi(-330)` underflows to 0.
        let mut deep = CumScale::unit();
        for _ in 0..3 {
            deep.mul_factor(1e-110);
        }
        let scaled = deep.scale_value(1e308);
        assert!(scaled.is_finite() && scaled > 0.0, "{scaled}");
        assert!((scaled / 1e-22 - 1.0).abs() < 1e-6, "{scaled}");
        let back = deep.divide_value(scaled);
        assert!((back / 1e308 - 1.0).abs() < 1e-9, "{back}");
        // (18) Binding-shaped wrappers unwrap for camera collection;
        // a null-value camera wrapper is not a camera.
        let raw = Value::parse(
            r#"{"objects": {"user": "o", "value": [
                {"user": "u", "value": {"camera": "default", "fov": 40}},
                {"camera": {"value": null}},
                {"camera": "default"},
                {"script": "s", "value": {"camera": {"user": "c", "value": "default"}}}
            ]}}"#,
        )
        .unwrap();
        let refs = collect_camera_objects(&raw);
        assert_eq!(
            refs.iter().map(|r| r.object_index).collect::<Vec<_>>(),
            [0, 2, 3]
        );
    }
}

#[cfg(test)]
mod round52_tests {
    use super::*;

    #[test]
    fn round52_unwrap_wrappers_placeholder_gate() {
        // Entry 0 carries a real `name` key: kept verbatim (its
        // `value` camera entry does not win, and the wrapper itself
        // has no camera) — not collected. Entry 1 is a filler-only
        // wrapper: unwraps and collects.
        let raw = Value::parse(
            r#"{"objects":[
                {"value":{"camera":"default","fov":40},"name":"real"},
                {"value":{"camera":"default","fov":44},"extra":1}
            ]}"#,
        )
        .unwrap();
        let refs = collect_camera_objects(&raw);
        assert_eq!(refs.iter().map(|r| r.object_index).collect::<Vec<_>>(), [1]);
    }

    #[test]
    fn round55_camera_objects_bare_object_wrap_and_complete_keys() {
        // Bare single-object `objects` wraps as a one-object list.
        let raw = Value::parse(r#"{"objects":{"camera":"default","fov":40}}"#).unwrap();
        let refs = collect_camera_objects(&raw);
        assert_eq!(refs.len(), 1, "{refs:?}");
        assert_eq!(refs[0].object_index, 0);
        // An authored entry carrying a now-listed key
        // (`animationlayers`) is data, not a placeholder wrapper:
        // its `value` member must not replace it.
        let raw = Value::parse(
            r#"{"objects":[{"value":{"camera":"default"},"animationlayers":[],"name":"real"}]}"#,
        )
        .unwrap();
        let refs = collect_camera_objects(&raw);
        assert!(refs.is_empty(), "{refs:?}");
    }

    #[test]
    fn round56_unwrap_objects_sole_element_gate_and_current_sane_scale() {
        // Sole-element gate: the sole entry is a genuine camera
        // entry (id/camera/fov keys) whose `value` member happens to
        // be an array — it must stand as the one-object list (fov
        // 33), not flatten into the fake entry inside its `value`.
        let raw = Value::parse(
            r#"{"objects":[{"id":1,"camera":"default","fov":33,"value":[{"camera":"default","fov":99}]}]}"#,
        )
        .unwrap();
        let refs = collect_camera_objects(&raw);
        assert_eq!(refs.len(), 1, "{refs:?}");
        assert_eq!(refs[0].object_index, 0);
        assert_eq!(
            refs[0].fov.as_ref().and_then(|v| v.as_f64()),
            Some(33.0),
            "{refs:?}"
        );
        // Current-path sane_scale parity: a non-finite current scale
        // component becomes 1 (the authored default), not 0 — with
        // 0 the ancestor scale would zero the camera eye's x.
        let scene = r#"{"camera":{"center":"0 0 0","eye":"0 0 1","up":"0 1 0"},
            "general":{"orthogonalprojection":null},
            "objects":[
                {"id":1,"name":"parent","origin":"0 0 0"},
                {"id":2,"name":"cam","parent":1,"camera":"default","origin":"10 0 0","fov":40}
            ]}"#;
        let raw = Value::parse(scene).unwrap();
        let parsed = truongpaper_we_formats::parse_scene_json(scene).unwrap();
        let refs = collect_camera_objects(&raw);
        assert_eq!(refs.len(), 1, "{refs:?}");
        let props = UserPropertyMap::new();
        let current = vec![
            Some((
                Vec3::ZERO,
                Vec3::ZERO,
                Vec3::new(f32::INFINITY, 1.0, 1.0),
                true,
            )),
            None,
        ];
        let view = active_camera_with_attachments_and_current(
            &refs,
            &parsed.objects,
            &props,
            &[],
            &current,
        )
        .expect("camera view");
        assert!(view.eye.is_finite(), "{view:?}");
        assert!(
            view.eye.x > 5.0,
            "non-finite current scale must sanitize to 1, eye={:?}",
            view.eye
        );
    }
}
