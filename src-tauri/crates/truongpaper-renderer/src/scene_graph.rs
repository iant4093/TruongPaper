//! `scene.json` scene-graph loader.
//!
//! [`SceneGraph::load`] reads `scene.json` through the 4-layer VFS (pitfall #6), parses it with
//! `truongpaper_we_formats::parse_scene_json`, resolves every user-bound value against the
//! `project.json` user properties and builds one [`SceneLayer`] per drawable/audible object in
//! `objects` order. Everything here is device-free.
//!
//! Notes on behavior the docs do not pin down:
//! - `general.orthogonalprojection` absent or `null` selects a perspective camera
//!   (`fov` 50, `nearz` 0.01, `farz` 10000 by default). These fields are read from the raw JSON
//!   because the we-formats schema has no slot for them.
//! - Camera parallax: the doc formula `(pointer - 0.5) * amount * influence` is treated as a
//!   fraction of the scene size, so the eye offset in scene units is
//!   `offset * layer.parallax_depth * scene_size`. `parallaxDepth` defaults to `"0 0"` (the layer
//!   does not move), as in linux-wallpaperengine.
//! - Camera shake: Wallpaper Engine does not document its shake curve. [`camera_shake_offset`]
//!   is a deterministic sum-of-sines approximation in scene units; the default amplitude,
//!   roughness and speed (0.5, 1.0, 3.0) are assumptions.
//! - `general.zoom` scales the orthographic view around the scene center; it is ignored for the
//!   perspective camera.
//! - Objects without an image/particle/sound/text payload are kept as transform-only nodes so
//!   they still work as parents, but they are not exposed as layers.

use std::borrow::Cow;
use std::collections::{HashMap, HashSet};

use glam::{DMat4, Mat4, Vec2, Vec3, Vec4};
use truongpaper_we_formats::{
    parse_scene_json, parse_tex, parse_user_properties, parse_vec2_or, parse_vec3_or,
    resolve_bound_bool, resolve_bound_value, resolve_json_binding, FlexibleVecString,
    SceneEffectRef, SceneFile, SceneObject, UserBoundValue, UserConditionSpec, UserPropertyMap,
    WeVirtualFileSystem,
};

use crate::diagnostics::DiagnosticsLog;
use crate::json::Value;
use crate::particles::{ParticleFile, ParticleOverrides, ParticleSystemInstance};
use crate::scene_assets::{material_texture_path, EffectFile, MaterialFile, ModelJsonFile};
use crate::scene_camera::{
    active_camera_with_attachments_and_current, collect_camera_objects, resolve_bound_number,
    resolve_bound_string, resolve_bound_with, CameraObjectRef,
};
use crate::scene_math::{
    alignment_offset, build_pass_matrices, finite_inverse, layer_model_matrix, layer_pivot_matrix,
    mat4_mul_sane, parallax_eye_offset, scene_orthographic_projection, LayerTransform,
    PassMatrices, DEFAULT_SCENE_SIZE,
};
use crate::text::{HAlign, TextStyle, VAlign, DEFAULT_POINT_SIZE};
use crate::timeline::Timeline;

pub const DEFAULT_PERSPECTIVE_FOV_DEGREES: f32 = 50.0;
pub const DEFAULT_PERSPECTIVE_NEARZ: f32 = 0.01;
pub const DEFAULT_PERSPECTIVE_FARZ: f32 = 10000.0;
pub const DEFAULT_PARALLAX_AMOUNT: f32 = 0.5;
pub const DEFAULT_PARALLAX_DELAY: f32 = 0.1;
pub const DEFAULT_PARALLAX_MOUSE_INFLUENCE: f32 = 0.5;
pub const DEFAULT_SHAKE_AMPLITUDE: f32 = 0.5;
pub const DEFAULT_SHAKE_ROUGHNESS: f32 = 1.0;
pub const DEFAULT_SHAKE_SPEED: f32 = 3.0;

/// Model paths that always denote a composition layer.
const COMPOSITION_MODEL_PATHS: [&str; 3] = [
    "models/util/composelayer.json",
    "models/util/fullscreenlayer.json",
    "models/util/projectlayer.json",
];
const SOLID_MODEL_PATH: &str = "models/util/solidlayer.json";
/// Solid layer with depth testing enabled; rendered like a plain solid colour layer.
const SOLID_DEPTHTEST_MODEL_PATH: &str = "models/util/solidlayer_depthtest.json";

#[derive(Debug, thiserror::Error)]
pub enum SceneLoadError {
    #[error("cannot read {path}: {source}")]
    Io {
        path: String,
        #[source]
        source: std::io::Error,
    },
    #[error("invalid scene.json {path}: {message}")]
    Scene { path: String, message: String },
    #[error("invalid user properties JSON: {0}")]
    UserProperties(String),
}

/// Camera projection selected from `scene.general`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum SceneProjection {
    Orthographic {
        width: f32,
        height: f32,
    },
    Perspective {
        fov_degrees: f32,
        aspect: f32,
        nearz: f32,
        farz: f32,
        eye: Vec3,
        center: Vec3,
        up: Vec3,
        /// Inverse-world view matrix for a mirrored camera ancestor
        /// chain (`det < 0`), where eye/center/up cannot represent the
        /// reflection; `None` uses the look-at basis above.
        view_matrix: Option<Mat4>,
    },
}

/// Camera zoom clamped to a sane range: an unbounded scripted/property zoom (1e38)
/// scaled the view matrix to infinity downstream.
fn sane_zoom(zoom: f32) -> f32 {
    if zoom.is_finite() && zoom > 0.0 {
        zoom.clamp(1e-3, 1e3)
    } else {
        1.0
    }
}

/// Signed camera-motion parameter (parallax amount/influence) clamped
/// like [`sane_zoom`]: a huge finite scripted value (1e30) scaled eye
/// offsets to the f32 edge; non-finite falls back to the default.
fn sane_signed_param(v: f32, default: f32) -> f32 {
    if v.is_finite() {
        v.clamp(-1e3, 1e3)
    } else {
        default
    }
}

/// Non-negative camera-motion parameter (parallax delay, shake
/// amplitude/speed) clamped like [`sane_zoom`].
fn sane_nonnegative_param(v: f32, default: f32) -> f32 {
    if v.is_finite() {
        v.clamp(0.0, 1e3)
    } else {
        default
    }
}

/// Shake roughness is a blend factor in `[0, 1]` (see
/// [`camera_shake_offset`], which clamps at use time; clamp at resolve
/// time too so the stored runtime value is sane for every reader).
fn sane_roughness(v: f32, default: f32) -> f32 {
    if v.is_finite() {
        v.clamp(0.0, 1.0)
    } else {
        default
    }
}

fn sane_ortho_size(width: f32, height: f32) -> (f32, f32) {
    // Subnormal/tiny positive sizes floor to a readable minimum: `2.0 / width` in the
    // projection overflows to infinity for them.
    const MIN_ORTHO: f32 = 1e-3;
    let sane = |v: f32, default: f32| {
        if v.is_finite() && v > 0.0 {
            v.max(MIN_ORTHO)
        } else {
            default
        }
    };
    (
        sane(width, DEFAULT_SCENE_SIZE.x),
        sane(height, DEFAULT_SCENE_SIZE.y),
    )
}

/// `v` normalised via f64 (f32 `length_squared` overflows to infinity for huge
/// components and underflows for tiny ones). `None` for a zero/non-finite vector.
fn normalized_f64(v: Vec3) -> Option<Vec3> {
    let (x, y, z) = (v.x as f64, v.y as f64, v.z as f64);
    let len = (x * x + y * y + z * z).sqrt();
    if len > 0.0 && len.is_finite() {
        Some(Vec3::new(
            (x / len) as f32,
            (y / len) as f32,
            (z / len) as f32,
        ))
    } else {
        None
    }
}

/// `a - b` normalised, with the subtraction itself in f64: subtracting in f32 first
/// overflows to infinity for opposite-huge endpoints (and collapses to zero for
/// endpoints whose difference is below the f32 spacing at their magnitude).
fn normalized_diff_f64(a: Vec3, b: Vec3) -> Option<Vec3> {
    let (x, y, z) = (
        a.x as f64 - b.x as f64,
        a.y as f64 - b.y as f64,
        a.z as f64 - b.z as f64,
    );
    let len = (x * x + y * y + z * z).sqrt();
    if len > 0.0 && len.is_finite() {
        Some(Vec3::new(
            (x / len) as f32,
            (y / len) as f32,
            (z / len) as f32,
        ))
    } else {
        None
    }
}

/// Squared length of `a - b` in f64 (subtraction in f64, see above).
fn diff_length_squared_f64(a: Vec3, b: Vec3) -> f64 {
    let (x, y, z) = (
        a.x as f64 - b.x as f64,
        a.y as f64 - b.y as f64,
        a.z as f64 - b.z as f64,
    );
    x * x + y * y + z * z
}

/// Squared length in f64, so huge eye/center coordinates do not overflow to infinity
/// (which reads as "not degenerate" for the wrong reason) the way f32 did.
fn length_squared_f64(v: Vec3) -> f64 {
    let (x, y, z) = (v.x as f64, v.y as f64, v.z as f64);
    x * x + y * y + z * z
}

/// An up vector `look_at_rh` can orthonormalise for the eye->center direction:
/// finite, non-zero and not parallel to the view direction.
fn sane_up(eye: Vec3, center: Vec3, up: Vec3) -> Vec3 {
    let up = finite_or_vec3(up, Vec3::Y);
    let Some(dir_n) = normalized_diff_f64(center, eye) else {
        return Vec3::Y;
    };
    // A tiny/zero up must not simply become Y: when the view itself is (near-)vertical
    // that is parallel to the direction and `look_at_rh` produces NaN.
    let Some(up_n) = normalized_f64(up) else {
        return if dir_n.y.abs() > 0.999 {
            Vec3::X
        } else {
            Vec3::Y
        };
    };
    if up_n.dot(dir_n).abs() > 0.999 {
        // View direction is (near-)vertical: use a horizontal up instead.
        if dir_n.y.abs() > 0.999 {
            Vec3::X
        } else {
            Vec3::Y
        }
    } else {
        // Return the normalised up in f64 precision: the caller's original vector
        // can carry a huge/tiny magnitude that reintroduces the overflow/precision
        // problems the normalisation just avoided downstream.
        up_n
    }
}

/// A far plane past `nearz` even when `nearz * 2` would overflow f32.
fn farz_fallback(nearz: f32) -> f32 {
    let doubled = (nearz as f64 * 2.0).min(f32::MAX as f64) as f32;
    let v = DEFAULT_PERSPECTIVE_FARZ.max(doubled);
    if v > nearz {
        v
    } else {
        // Only reachable at nearz == f32::MAX, where no f32 exceeds nearz; return a
        // finite half-max instead of a far plane equal to the near plane (which
        // makes the projection singular). Callers keep the pair valid by pulling
        // the near plane below it (see `sane_perspective_params`).
        f32::MAX / 2.0
    }
}

/// `origin + dir * dist` computed in f64, for a distance large enough that the offset
/// survives f32 rounding at `origin`'s magnitude (a unit offset at 1e8 vanishes).
fn point_along(origin: Vec3, dir: Vec3, mut dist: f64) -> Vec3 {
    for _ in 0..8 {
        let p = Vec3::new(
            (origin.x as f64 + dir.x as f64 * dist) as f32,
            (origin.y as f64 + dir.y as f64 * dist) as f32,
            (origin.z as f64 + dir.z as f64 * dist) as f32,
        );
        if !origin.is_finite() {
            return p;
        }
        if p.is_finite() && p != origin {
            return p;
        }
        // Non-finite: shrink towards the origin. Rounded back onto the origin
        // (offset below the f32 spacing at this magnitude): escalate instead, so
        // the returned point never silently equals the origin it must differ from.
        if p.is_finite() {
            dist *= 10.0;
        } else {
            // The old fixed `1e-3` shrink steps over the finite-and-distinct
            // window when the origin sits within a few ulps of f32::MAX (the
            // window between the f32 spacing at that magnitude and the
            // overflow threshold can be narrower than the 1000x step).
            // Binary-search the largest distance whose point is still finite
            // (the finite predicate is monotone: the feasible set is an
            // interval containing 0), which lands inside that window whenever
            // one exists.
            let at = |d: f64| {
                Vec3::new(
                    (origin.x as f64 + dir.x as f64 * d) as f32,
                    (origin.y as f64 + dir.y as f64 * d) as f32,
                    (origin.z as f64 + dir.z as f64 * d) as f32,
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
                return candidate;
            }
            // No finite-and-distinct point exists along `dir` (or `dir` is
            // unusable): fall through to the explicit axis-step fallback.
            break;
        }
    }
    // Escalation exhausted (pathological magnitudes): fall back to an explicit axis
    // step that is finite and differs from the origin — the dominant axis halved
    // towards zero, or a unit step along ±X/±Y/±Z — instead of returning the origin
    // itself (callers need a point that differs from it).
    let step = surviving_distance(origin) as f32;
    // Bias the axis steps by `dir`: try the dominant components first, in the
    // direction `dir` points along each axis (then the opposite). The old fixed
    // ±X/±Y/±Z order ignored `dir` entirely, so a -Z view could return a +X
    // fallback point and silently rotate the camera 90 degrees.
    let dir = Vec3::new(
        if dir.x.is_finite() { dir.x } else { 0.0 },
        if dir.y.is_finite() { dir.y } else { 0.0 },
        if dir.z.is_finite() { dir.z } else { 0.0 },
    );
    let mut order = [Vec3::X, Vec3::Y, Vec3::Z];
    // Descending |component| along each axis (X, Y, Z in `to_array` order).
    order.sort_by(|a, b| {
        let comp = |v: Vec3| {
            let idx = if v == Vec3::X {
                0
            } else if v == Vec3::Y {
                1
            } else {
                2
            };
            dir.to_array()[idx].abs()
        };
        comp(*b)
            .partial_cmp(&comp(*a))
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    for axis in order {
        let biased = if dir.dot(axis) < 0.0 { -axis } else { axis };
        for step_vec in [biased * step, -biased * step] {
            let p = origin + step_vec;
            if p.is_finite() && p != origin {
                return p;
            }
        }
    }
    // Last resort: halve the dominant component (towards zero stays finite and, for a
    // non-zero origin, distinct). A zero origin takes a unit -Z step.
    if origin == Vec3::ZERO {
        return Vec3::NEG_Z;
    }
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
        p
    } else {
        origin
    }
}

fn surviving_distance(origin: Vec3) -> f64 {
    let m = origin
        .to_array()
        .iter()
        .map(|v| v.abs() as f64)
        .fold(0.0f64, f64::max);
    (m * 1e-3).max(1.0)
}

fn sane_perspective_params(
    fov_degrees: f32,
    aspect: f32,
    nearz: f32,
    farz: f32,
    eye: Vec3,
    center: Vec3,
    up: Vec3,
    forward_dir: Option<Vec3>,
) -> (f32, f32, f32, f32, Vec3, Vec3, Vec3) {
    // Tiny positive values are floored: a subnormal fov makes the cotangent in the
    // projection overflow to infinity (and a subnormal aspect divides by ~0).
    let fov_degrees = if fov_degrees.is_finite() && fov_degrees > 0.0 && fov_degrees < 180.0 {
        fov_degrees.clamp(0.5, 179.0)
    } else {
        DEFAULT_PERSPECTIVE_FOV_DEGREES
    };
    let aspect = if aspect.is_finite() && aspect > 0.0 {
        aspect.clamp(1e-3, 1e3)
    } else {
        1.0
    };
    let nearz = if nearz.is_finite() && nearz > 0.0 {
        nearz
    } else {
        DEFAULT_PERSPECTIVE_NEARZ
    };
    let farz = if farz.is_finite() && farz > nearz {
        farz
    } else {
        farz_fallback(nearz)
    };
    // At nearz == f32::MAX the fallback far plane sits below the near plane; pull
    // the near plane under it so the pair stays a valid perspective range.
    let nearz = if farz > nearz { nearz } else { farz * 0.5 };
    // The projection multiplies near*far (in f32): two large finite planes overflow it
    // to infinity and the matrix goes NaN. Fall back to the default pair in that case.
    let (nearz, farz) = if (nearz as f64 * farz as f64) > f32::MAX as f64 {
        (
            DEFAULT_PERSPECTIVE_NEARZ,
            farz_fallback(DEFAULT_PERSPECTIVE_NEARZ),
        )
    } else {
        (nearz, farz)
    };
    let eye = finite_or_vec3(eye, Vec3::new(0.0, 0.0, 1.0));
    let center = finite_or_vec3(center, Vec3::ZERO);
    // A caller-supplied f64 direction (from `shifted_eye_center_f64`) wins
    // over the eye/center pair: at huge eye magnitudes the pair cast back
    // through f32 collapses the delta to zero, so the direction must travel
    // alongside the eye instead of being re-derived from the cast pair.
    let valid_dir = forward_dir.filter(|d| d.is_finite() && d.length_squared() > 0.0);
    let center = if let Some(dir) = valid_dir {
        point_along(eye, dir, surviving_distance(eye))
    } else if diff_length_squared_f64(center, eye) <= (f32::EPSILON as f64).powi(2) {
        // Squared length vs EPSILON_SQUARED (not EPSILON): a tiny but
        // nonzero delta (length between EPSILON and sqrt(EPSILON))
        // keeps its direction — the f64 re-anchor below normalizes it
        // — instead of collapsing to the -Z fallback.
        point_along(eye, Vec3::NEG_Z, surviving_distance(eye))
    } else {
        center
    };
    // `look_at_rh` subtracts eye/center in f32: huge opposite endpoints overflow that
    // difference to infinity even though the f64 direction above is fine. Re-anchor
    // the center a surviving distance from the eye along the f64-normalised direction
    // (same direction, representable baseline); the new fallback guarantees the
    // point is finite and differs from the eye.
    let center = if valid_dir.is_some() {
        center
    } else {
        match normalized_diff_f64(center, eye) {
            Some(dir) => point_along(eye, dir, surviving_distance(eye)),
            None => center,
        }
    };
    let up = sane_up(eye, center, up);
    (fov_degrees, aspect, nearz, farz, eye, center, up)
}

/// `a + b` per component in f64, clamped to the finite f32 range: an eye at
/// 3e38 plus a same-sign parallax offset overflowed f32 to infinity *before*
/// sanitisation could see the (perfectly finite) f64 sum.
fn add_vec3_clamped(a: Vec3, b: Vec3) -> Vec3 {
    let comp = |x: f32, y: f32| -> f32 {
        let v = x as f64 + y as f64;
        if v.is_nan() {
            if x.is_finite() {
                x
            } else if y.is_finite() {
                y
            } else {
                0.0
            }
        } else {
            v.clamp(f32::MIN as f64, f32::MAX as f64) as f32
        }
    };
    Vec3::new(comp(a.x, b.x), comp(a.y, b.y), comp(a.z, b.z))
}

/// Shifts an eye/center pair by `off` while preserving the eye→center delta,
/// entirely in f64: the delta is clamped first (uniformly scaled into the
/// finite f32 component range so its direction survives), then the shifted
/// eye is clamped into range by moving *both* points by the same
/// per-component overflow, so the delta is unchanged. Returns the shifted
/// eye and the delta as f64 arrays: casting the pair back through f32 (the
/// old behaviour) collapsed the delta whenever it was smaller than the f32
/// spacing at the eye's magnitude, even though the f64 delta was intact.
/// Clamping eye and center independently also collapsed the delta component
/// whenever either point saturated, rotating the view direction.
fn shifted_eye_center_f64(eye: Vec3, center: Vec3, off: Vec3) -> ([f64; 3], [f64; 3]) {
    if !eye.is_finite() || !center.is_finite() || !off.is_finite() {
        let e = add_vec3_clamped(eye, off);
        let c = add_vec3_clamped(center, off);
        return (
            e.to_array().map(|v| v as f64),
            [
                c.x as f64 - e.x as f64,
                c.y as f64 - e.y as f64,
                c.z as f64 - e.z as f64,
            ],
        );
    }
    let mut delta = [
        center.x as f64 - eye.x as f64,
        center.y as f64 - eye.y as f64,
        center.z as f64 - eye.z as f64,
    ];
    let max_abs = delta.iter().fold(0.0f64, |m, v| m.max(v.abs()));
    if max_abs > f32::MAX as f64 && max_abs.is_finite() {
        let scale = f32::MAX as f64 / max_abs;
        for d in &mut delta {
            *d *= scale;
        }
    }
    let eye = eye.to_array();
    let off = off.to_array();
    let mut new_eye = [0f64; 3];
    for i in 0..3 {
        let mut e = eye[i] as f64 + off[i] as f64;
        let c = e + delta[i];
        // Move both points by the same overflow so `c - e == delta[i]` exactly
        // (only `e` is returned; the delta itself is returned untouched).
        let hi = f32::MAX as f64;
        let lo = f32::MIN as f64;
        if c > hi || e > hi {
            e -= e.max(c) - hi;
        } else if c < lo || e < lo {
            e += lo - e.min(c);
        }
        new_eye[i] = e.clamp(f32::MIN as f64, f32::MAX as f64);
        // `c` differs from `e` by exactly `delta[i]` (the shift moved both);
        // the delta is returned untouched rather than re-derived from a
        // pair cast through f32, which is where it used to collapse.
    }
    (new_eye, delta)
}

/// Unit direction of an f64 delta (components are f32-range at most, so the
/// squared length cannot overflow f64 for the deltas produced here).
fn normalized_delta_f64(delta: [f64; 3]) -> Option<Vec3> {
    let len = (delta[0] * delta[0] + delta[1] * delta[1] + delta[2] * delta[2]).sqrt();
    if len > 0.0 && len.is_finite() {
        Some(Vec3::new(
            (delta[0] / len) as f32,
            (delta[1] / len) as f32,
            (delta[2] / len) as f32,
        ))
    } else {
        None
    }
}

/// `Mat4::look_at_rh` built manually from an f64-normalised basis: glam's
/// `look_at_rh` normalises `center - eye` in f32, whose squared length
/// overflows to infinity for the (already re-anchored, huge) eye/center pairs
/// `sane_perspective_params` produces, collapsing the basis to zero/NaN. Here
/// the basis vectors are unit by construction (f64 normalisation, cast to f32)
/// and the translation dot products are f64 eye dots clamped to finite f32.
fn look_at_rh_sane(eye: Vec3, center: Vec3, up: Vec3) -> Mat4 {
    look_at_rh_sane_dir(eye, center, up, None)
}

/// As [`look_at_rh_sane`], but the forward basis comes from a caller-supplied
/// f64-normalised direction when present: at huge eye magnitudes the
/// eye/center pair cast through f32 has already collapsed the delta, so the
/// basis must be built from the f64 delta's direction directly.
fn look_at_rh_sane_dir(eye: Vec3, center: Vec3, up: Vec3, forward_dir: Option<Vec3>) -> Mat4 {
    let forward = forward_dir
        .filter(|d| d.is_finite() && d.length_squared() > 0.0)
        .map(|d| normalized_f64(d).unwrap_or(d))
        .or_else(|| normalized_diff_f64(center, eye))
        .unwrap_or(Vec3::NEG_Z);
    let cross = |a: Vec3, b: Vec3| {
        Vec3::new(
            a.y * b.z - a.z * b.y,
            a.z * b.x - a.x * b.z,
            a.x * b.y - a.y * b.x,
        )
    };
    let right = normalized_f64(cross(forward, up)).unwrap_or_else(|| {
        let alt = if forward.y.abs() > 0.999 {
            Vec3::X
        } else {
            Vec3::Y
        };
        normalized_f64(cross(forward, alt)).unwrap_or(Vec3::X)
    });
    let true_up = cross(right, forward);
    let dot_eye = |v: Vec3| -> f32 {
        let d = v.x as f64 * eye.x as f64 + v.y as f64 * eye.y as f64 + v.z as f64 * eye.z as f64;
        if d.is_nan() {
            0.0
        } else {
            d.clamp(f32::MIN as f64, f32::MAX as f64) as f32
        }
    };
    // glam's `look_at_rh` column assembly: the view rotation's ROWS are
    // right / true_up / -forward, so column j holds the j-th component of
    // each basis vector. (Basis vectors as columns transposes the
    // rotation — invisible for axis-aligned cameras, wrong for angled
    // ones: the eye no longer mapped to the origin and forward did not
    // map to -Z.)
    Mat4::from_cols(
        Vec4::new(right.x, true_up.x, -forward.x, 0.0),
        Vec4::new(right.y, true_up.y, -forward.y, 0.0),
        Vec4::new(right.z, true_up.z, -forward.z, 0.0),
        Vec4::new(-dot_eye(right), -dot_eye(true_up), dot_eye(forward), 1.0),
    )
}

impl SceneProjection {
    pub fn is_perspective(&self) -> bool {
        matches!(self, SceneProjection::Perspective { .. })
    }

    /// Projection matrix (perspective includes the `look_at_rh` view).
    pub fn matrix(&self) -> Mat4 {
        match *self {
            SceneProjection::Orthographic { width, height } => {
                let (width, height) = sane_ortho_size(width, height);
                scene_orthographic_projection(width, height)
            }
            SceneProjection::Perspective {
                fov_degrees,
                aspect,
                nearz,
                farz,
                eye,
                center,
                up,
                view_matrix,
            } => {
                let (fov_degrees, aspect, nearz, farz, eye, center, up) = sane_perspective_params(
                    fov_degrees,
                    aspect,
                    nearz,
                    farz,
                    eye,
                    center,
                    up,
                    None,
                );
                let view = match view_matrix {
                    Some(vm) if view_matrix_sane(&vm) => vm,
                    _ => look_at_rh_sane(eye, center, up),
                };
                mat4_mul_sane(
                    Mat4::perspective_rh(fov_degrees.to_radians(), aspect, nearz, farz),
                    view,
                )
            }
        }
    }
}

/// Camera settings resolved from `scene.general` and `scene.camera`.
#[derive(Debug, Clone, PartialEq)]
pub struct CameraRuntime {
    pub projection: SceneProjection,
    pub zoom: f32,
    pub parallax_enabled: bool,
    pub parallax_amount: f32,
    pub parallax_delay: f32,
    pub parallax_mouse_influence: f32,
    pub shake_enabled: bool,
    pub shake_amplitude: f32,
    pub shake_roughness: f32,
    pub shake_speed: f32,
}

impl Default for CameraRuntime {
    fn default() -> Self {
        Self {
            projection: SceneProjection::Orthographic {
                width: DEFAULT_SCENE_SIZE.x,
                height: DEFAULT_SCENE_SIZE.y,
            },
            zoom: 1.0,
            parallax_enabled: false,
            parallax_amount: DEFAULT_PARALLAX_AMOUNT,
            parallax_delay: DEFAULT_PARALLAX_DELAY,
            parallax_mouse_influence: DEFAULT_PARALLAX_MOUSE_INFLUENCE,
            shake_enabled: false,
            shake_amplitude: DEFAULT_SHAKE_AMPLITUDE,
            shake_roughness: DEFAULT_SHAKE_ROUGHNESS,
            shake_speed: DEFAULT_SHAKE_SPEED,
        }
    }
}

/// Per-frame camera motion (parallax smoothing and shake).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CameraState {
    /// Seconds accumulated by [`CameraState::step`].
    pub time: f32,
    /// Last pointer position, `[0,1]` on the monitor.
    pub pointer: Vec2,
    /// Unsmoothed parallax offset (fraction of the scene size).
    pub parallax_target: Vec2,
    /// Smoothed parallax offset (fraction of the scene size).
    pub parallax_offset: Vec2,
    /// Shake offset in scene units.
    pub shake_offset: Vec2,
}

impl Default for CameraState {
    fn default() -> Self {
        Self::new()
    }
}

impl CameraState {
    pub fn new() -> Self {
        Self {
            time: 0.0,
            pointer: Vec2::splat(0.5),
            parallax_target: Vec2::ZERO,
            parallax_offset: Vec2::ZERO,
            shake_offset: Vec2::ZERO,
        }
    }

    /// Advances the camera by `dt` seconds. `pointer` is the cursor in `[0,1]` on the monitor.
    ///
    /// Parallax: the target is
    /// `parallax_eye_offset(pointer, amount, influence)` and the smoothed offset approaches it
    /// exponentially with time constant `cameraparallaxdelay` (`<= 0` jumps immediately).
    pub fn step(&mut self, dt: f32, pointer: Vec2, runtime: &CameraRuntime) {
        let dt = if dt.is_finite() { dt.max(0.0) } else { 0.0 };
        if !self.time.is_finite() {
            self.time = 0.0;
        }
        // Saturating accumulation in f64: a near-MAX `time` plus a large
        // finite `dt` overflowed f32 to infinity, poisoning the shake phase
        // (and resetting the clock to 0 on the next step).
        self.time = (self.time as f64 + dt as f64).clamp(0.0, f32::MAX as f64) as f32;
        if pointer.is_finite() {
            self.pointer = pointer;
        }
        self.pointer = finite_or_vec2(self.pointer, Vec2::splat(0.5));
        self.parallax_target = finite_or_vec2(
            if runtime.parallax_enabled {
                parallax_eye_offset(
                    self.pointer,
                    runtime.parallax_amount,
                    runtime.parallax_mouse_influence,
                )
            } else {
                Vec2::ZERO
            },
            Vec2::ZERO,
        );
        if runtime.parallax_delay <= 0.0 || !runtime.parallax_delay.is_finite() {
            self.parallax_offset = self.parallax_target;
        } else {
            let k = 1.0 - (-dt / runtime.parallax_delay).exp();
            self.parallax_offset = finite_or_vec2(
                self.parallax_offset + (self.parallax_target - self.parallax_offset) * k,
                self.parallax_target,
            );
        }
        self.shake_offset = finite_or_vec2(
            if runtime.shake_enabled {
                camera_shake_offset(
                    self.time,
                    runtime.shake_amplitude,
                    runtime.shake_roughness,
                    runtime.shake_speed,
                )
            } else {
                Vec2::ZERO
            },
            Vec2::ZERO,
        );
    }

    /// Eye offset in scene units for a layer with `parallax_depth`.
    pub fn eye_offset(&self, parallax_depth: Vec2, scene_size: Vec2) -> Vec2 {
        // Per component in f64, saturating to the f32 range: the f32
        // product overflowed to infinity for large-but-finite inputs
        // and the whole vector fell back to zero, discarding a
        // legitimate extreme offset. A NaN product (non-finite input)
        // still reads as no offset for that component.
        let comp = |offset: f32, depth: f32, size: f32, shake: f32| -> f32 {
            let v = offset as f64 * depth as f64 * size as f64 + shake as f64;
            if v.is_nan() {
                0.0
            } else {
                v.clamp(f32::MIN as f64, f32::MAX as f64) as f32
            }
        };
        Vec2::new(
            comp(
                self.parallax_offset.x,
                parallax_depth.x,
                scene_size.x,
                self.shake_offset.x,
            ),
            comp(
                self.parallax_offset.y,
                parallax_depth.y,
                scene_size.y,
                self.shake_offset.y,
            ),
        )
    }
}

/// Deterministic camera shake approximation (scene units):
/// `amplitude * mix((sin(t*s*1.0), cos(t*s*1.3)), (sin(t*s*3.7), cos(t*s*4.3)), roughness)`.
/// `roughness` is clamped to `[0,1]` and blends in the higher-frequency term.
pub fn camera_shake_offset(time: f32, amplitude: f32, roughness: f32, speed: f32) -> Vec2 {
    let time = finite_or(time, 0.0);
    let amplitude = finite_or(amplitude, 0.0);
    let speed = finite_or(speed, 0.0);
    let ts = time * speed;
    if !ts.is_finite() {
        return Vec2::ZERO;
    }
    let base = Vec2::new((ts * 1.0).sin(), (ts * 1.3).cos());
    let high = Vec2::new((ts * 3.7).sin(), (ts * 4.3).cos());
    let r = finite_or(roughness, 0.0).clamp(0.0, 1.0);
    finite_or_vec2((base * (1.0 - r) + high * r) * amplitude, Vec2::ZERO)
}

/// What a layer draws or plays.
#[derive(Debug, Clone)]
pub enum SceneLayerKind {
    Image {
        model_path: String,
        model: ModelJsonFile,
        material: Option<MaterialFile>,
        /// VFS paths per material texture slot (`"bg"` -> `"materials/bg.tex"`; `_rt_*`
        /// render-target names are kept verbatim; `None` for empty slots).
        texture_paths: Vec<Option<String>>,
        puppet_path: Option<String>,
    },
    Composition {
        model_path: String,
        model: ModelJsonFile,
        material: Option<MaterialFile>,
    },
    Solid {
        color: Vec3,
    },
    /// Transform-only node whose properties carry SceneScripts (e.g. a physics script on a
    /// group's `visible`, or a script rotating a group). Drawn as nothing; it exists so its
    /// scripts run and its script-driven transform reaches its children.
    Group,
    /// Static 3D mesh (`model` object pointing at an `.mdl`), drawn with depth testing.
    Model {
        mdl_path: String,
    },
    Particle {
        path: String,
        spec: ParticleFile,
    },
    Sound {
        paths: Vec<String>,
        playbackmode: String,
        volume: f32,
        mintime: f32,
        maxtime: f32,
    },
    /// Rasterized by the renderer; the string may be rewritten by SceneScript every frame.
    Text {
        text: String,
        style: TextStyle,
    },
}

impl SceneLayerKind {
    pub fn name(&self) -> &'static str {
        match self {
            SceneLayerKind::Image { .. } => "image",
            SceneLayerKind::Composition { .. } => "composition",
            SceneLayerKind::Solid { .. } => "solid",
            SceneLayerKind::Model { .. } => "model",
            SceneLayerKind::Group => "group",
            SceneLayerKind::Particle { .. } => "particle",
            SceneLayerKind::Sound { .. } => "sound",
            SceneLayerKind::Text { .. } => "text",
        }
    }

    /// `material.passes[0]` of image and composition layers.
    pub fn material(&self) -> Option<&MaterialFile> {
        match self {
            SceneLayerKind::Image { material, .. }
            | SceneLayerKind::Composition { material, .. } => material.as_ref(),
            _ => None,
        }
    }
}

/// One resolved scene layer.
#[derive(Debug, Clone)]
pub struct SceneLayer {
    /// Index into `scene.objects`.
    pub object_index: usize,
    pub id: Option<i32>,
    pub name: String,
    pub kind: SceneLayerKind,
    pub visible: bool,
    pub alpha: f32,
    pub brightness: f32,
    pub color: Vec3,
    /// Local transform (relative to the parent).
    pub transform: LayerTransform,
    /// `parent_world * local`.
    pub world_matrix: Mat4,
    /// `scene.objects` index of the resolved parent (cycles and missing parents -> `None`).
    pub parent_object: Option<usize>,
    pub parallax_depth: Vec2,
    pub color_blend_mode: i32,
    pub effects: Vec<SceneEffectRef>,
    /// Size used when the object has no `size` (model width/height or texture size).
    pub fallback_size: Vec2,
    /// Unique script key for a layer whose name an earlier layer of the same class (text or
    /// not) already uses; `name` stays the scene name so `getLayer(name)` finds the first.
    pub dup_key: Option<String>,
}

/// Whether `text` is the canonical decimal spelling of `value`,
/// compared digit-by-digit without allocating (the per-frame script
/// lookup path scans layers with this on every call).
fn decimal_eq(text: &str, value: i128) -> bool {
    let mut buf = [0u8; 40];
    let mut pos = buf.len();
    let mut mag = value.unsigned_abs();
    loop {
        pos -= 1;
        buf[pos] = b'0' + (mag % 10) as u8;
        mag /= 10;
        if mag == 0 {
            break;
        }
    }
    if value < 0 {
        pos -= 1;
        buf[pos] = b'-';
    }
    &buf[pos..] == text.as_bytes()
}

impl SceneLayer {
    /// `"<name>"`, or the id when the name is empty, or `"#<object index>"`.
    pub fn key(&self) -> String {
        if let Some(k) = &self.dup_key {
            k.clone()
        } else if !self.name.is_empty() {
            self.name.clone()
        } else if let Some(id) = self.id {
            id.to_string()
        } else {
            format!("#{}", self.object_index)
        }
    }

    /// Whether `key()` would equal `query`, compared in place: the
    /// name/dup-key arms are `&str` compares and the id/object-index
    /// arms compare canonical decimal digits without allocating a
    /// fresh `key()` string per layer scanned.
    pub fn key_matches(&self, query: &str) -> bool {
        if let Some(k) = &self.dup_key {
            k == query
        } else if !self.name.is_empty() {
            self.name == query
        } else if let Some(id) = self.id {
            decimal_eq(query, id as i128)
        } else {
            query
                .strip_prefix('#')
                .is_some_and(|rest| decimal_eq(rest, self.object_index as i128))
        }
    }
}

/// Layer properties a SceneScript can drive.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ScriptProperty {
    Origin,
    Scale,
    Angles,
    Alpha,
    Visible,
    Color,
    Size,
    Brightness,
    /// Text layers only.
    Text,
}

impl ScriptProperty {
    pub const ALL: [ScriptProperty; 9] = [
        ScriptProperty::Origin,
        ScriptProperty::Scale,
        ScriptProperty::Angles,
        ScriptProperty::Alpha,
        ScriptProperty::Visible,
        ScriptProperty::Color,
        ScriptProperty::Size,
        ScriptProperty::Brightness,
        ScriptProperty::Text,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            ScriptProperty::Origin => "origin",
            ScriptProperty::Scale => "scale",
            ScriptProperty::Angles => "angles",
            ScriptProperty::Alpha => "alpha",
            ScriptProperty::Visible => "visible",
            ScriptProperty::Color => "color",
            ScriptProperty::Size => "size",
            ScriptProperty::Brightness => "brightness",
            ScriptProperty::Text => "text",
        }
    }

    pub fn parse(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|p| p.as_str() == name)
    }
}

/// A scripted property (Form D) for the SceneScript engine.
#[derive(Debug, Clone, PartialEq)]
pub struct PropertyScriptSlot {
    /// `"<layer name or id>/<property>"`.
    pub slot_key: String,
    pub layer_name: String,
    pub property: String,
    pub script: String,
    /// The scene's `value` as a string (`"960 540 0"`, `"1"`, `"true"`).
    pub initial_value: String,
    /// Instance-level `scriptproperties` (user bindings resolved) as a JSON object.
    pub script_properties_json: String,
}

#[derive(Debug, Clone)]
struct SceneNode {
    transform: LayerTransform,
    parent: Option<usize>,
    world: Mat4,
    layer: Option<usize>,
    /// Script-driven visibility for a pseudo-layer (transform-only group
    /// with no `SceneLayer`): `effective_visible` consults this instead of
    /// falling back to the authored object visibility.
    script_visible: Option<bool>,
    /// Whether `apply_layer_state` wrote this pseudo-layer node's
    /// transform: `apply_user_properties` must preserve that script state
    /// instead of clobbering it with the authored/user-bound transform.
    script_driven: bool,
    fallback_size: Vec2,
    /// Parent puppet attachment point this node's origin is measured from (parent-local).
    attachment: Vec3,
    /// Whether `attachment` was actually set from a named attachment point
    /// (a point legitimately at the origin is indistinguishable from unset
    /// in the vector alone, and the parent alignment offset must only be
    /// added for genuinely attached nodes).
    has_attachment: bool,
    /// Attachment point name + rig index for the per-frame posed
    /// refresh (`refresh_attachment_points`): the bind-pose point stored
    /// in `attachment` at load is re-evaluated against the puppet's
    /// animated bone pose every frame, so attached objects follow the
    /// moving bone instead of the bind pose.
    attachment_name: Option<String>,
    attachment_rig: Option<usize>,
    /// Raw authored `"attachment"` value (binding spellings kept):
    /// a user-bound attachment name re-resolves against the live
    /// properties in `apply_user_properties` (through the rig
    /// loaded at load), instead of freezing at the load-time name.
    attachment_binding: Option<Value>,
}

/// A puppet rig referenced by at least one `"attachment"` object: the
/// parsed skeleton (bones + animations + bind offsets) and its MDAT
/// attachment points, retained so the graph can re-evaluate attachment
/// points at the current animated pose per frame.
#[derive(Debug, Clone)]
struct PuppetAttachmentRig {
    skeleton: crate::puppet::PuppetSkeleton,
    attachments: Vec<crate::scene_attachment::PuppetAttachment>,
}

/// Loaded scene graph.
pub struct SceneGraph {
    pub scene_path: String,
    pub scene: SceneFile,
    /// Raw `scene.general` (fields the we-formats schema lacks).
    pub general_raw: Value,
    /// Raw `scene.camera` subtree (eye/center/up live there, not in
    /// `general`): user/script-bound camera fields re-resolve live
    /// from this subtree in `resolve_general`, instead of freezing
    /// at the schema-parsed defaults.
    pub camera_raw: Value,
    pub user_props: UserPropertyMap,
    pub monitor_size: Vec2,
    /// Scene units (orthographic width/height, or the monitor size for `auto`/perspective).
    pub scene_size: Vec2,
    pub camera: CameraRuntime,
    pub clear_color: Vec3,
    pub clear_enabled: bool,
    pub layers: Vec<SceneLayer>,
    /// Non-fatal problems found while loading (missing assets, bad parents, ...).
    pub warnings: Vec<String>,
    /// Short user-facing notes about content that is skipped or approximated.
    pub diagnostics: DiagnosticsLog,
    nodes: Vec<SceneNode>,
    particles: Vec<(usize, ParticleSystemInstance)>,
    /// User properties referenced by bindings that the renderer bakes into GPU plans (effect
    /// visibility / shader constants, bloom).
    render_bound_keys: HashSet<String>,
    render_epoch: u64,
    /// Keyframe animations on layer properties (`"animation"` next to a `"value"`).
    animations: Vec<(usize, ScriptProperty, Timeline)>,
    /// Keyframe animation on `general.zoom`.
    zoom_timeline: Option<Timeline>,
    /// Live values of script-driven effect constants, keyed by `(layer, effect, pass)`.
    effect_overrides: HashMap<(usize, usize, usize), HashMap<String, Value>>,
    /// Camera assets (perspective scenes); the bottom-most visible one sets the view.
    camera_objects: Vec<CameraObjectRef>,
    /// Objects carrying a keyframe animation, so a payload-free one is promoted to a
    /// group layer and its animation reaches its children.
    animated_objects: HashSet<usize>,
    /// Raw bound forms of `parallaxDepth` / `colorBlendMode` per object
    /// index (the schema strips bindings to their `value` defaults):
    /// stored *unresolved* and rebuilt through `raw_bound` at every
    /// resolve (load and every `apply_user_properties`), so a nested
    /// inner binding's later live value applies instead of the
    /// load-time resolution baked in here.
    raw_object_bounds: HashMap<usize, (Option<Value>, Option<Value>)>,
    /// Raw bound forms of `alignment` / `font` / `horizontalalign` /
    /// `verticalalign` / `anchor` per object index (the schema's
    /// `unbound` deserializers strip bindings to their `value`
    /// defaults, so a user-bound alignment/font/anchor never
    /// resolved): stored unresolved like `raw_object_bounds` and
    /// rebuilt through `raw_bound` at every resolve, so property
    /// changes move them live.
    raw_object_string_bounds: HashMap<
        usize,
        (
            Option<Value>,
            Option<Value>,
            Option<Value>,
            Option<Value>,
            Option<Value>,
        ),
    >,
    /// Raw bound forms of sound `playbackmode` / `mintime` / `maxtime`
    /// per object index (schema strips bindings to `value` defaults,
    /// like the string bounds above): stored unresolved and rebuilt
    /// at every resolve, so a bound playback mode or delay range
    /// re-resolves live on `apply_user_properties` like `volume`.
    raw_object_sound_bounds: HashMap<usize, (Option<Value>, Option<Value>, Option<Value>)>,
    /// Pristine schema sound values per object index, captured at load
    /// BEFORE any live write-back: the resolution fallbacks read these,
    /// never the written-back `scene.objects` fields (which planning
    /// clones read), so a re-resolve after a property change cannot
    /// feed its own previous answer back as the default.
    sound_schema_values: Vec<(Option<String>, Option<f32>, Option<f32>)>,
    /// Pristine schema `ambientcolor`/`skylightcolor` strings (same
    /// no-feedback reason as `sound_schema_values`).
    general_schema_colors: (Option<String>, Option<String>),
    /// Raw bound `copybackground` forms per object index, with the
    /// pristine schema value as the resolution fallback: resolved live
    /// in `resolve_layer_values` and written back onto the schema
    /// object (the renderer's composition planning reads it there).
    raw_object_copybackground: HashMap<usize, (Value, Option<bool>)>,
    /// Whether any scene object carries a script (precomputed once at
    /// load): `layer_tint_may_change` reads this instead of rescanning
    /// every object (including every effect/pass) on each call.
    any_object_has_script: bool,
    /// Puppet rigs referenced by `"attachment"` objects (see
    /// `PuppetAttachmentRig`), indexed by `SceneNode::attachment_rig`.
    attachment_rigs: Vec<PuppetAttachmentRig>,
    /// Last `seconds` seen by `step_animations`: `apply_user_properties`
    /// (which carries no clock) refreshes attachment poses at this time.
    last_animation_seconds: f32,
}

impl std::fmt::Debug for SceneGraph {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SceneGraph")
            .field("scene_path", &self.scene_path)
            .field("scene_size", &self.scene_size)
            .field("camera", &self.camera)
            .field("layers", &self.layers)
            .field("particle_systems", &self.particles.len())
            .finish_non_exhaustive()
    }
}

fn finite_or(v: f32, default: f32) -> f32 {
    if v.is_finite() {
        v
    } else {
        default
    }
}

fn finite_or_vec2(v: Vec2, default: Vec2) -> Vec2 {
    Vec2::new(finite_or(v.x, default.x), finite_or(v.y, default.y))
}

fn finite_or_vec3(v: Vec3, default: Vec3) -> Vec3 {
    Vec3::new(
        finite_or(v.x, default.x),
        finite_or(v.y, default.y),
        finite_or(v.z, default.z),
    )
}

/// `m.inverse()` when finite, else identity — via the shared
/// f64-guarded `scene_math::finite_inverse` (imported below): the old
/// local f32-only check passed an all-zero finite inverse (f32
/// determinant overflowed, every quotient rounded to 0) through as a
/// bogus zero inverse.

/// Numeric general/camera field (`fov`/`nearz`/`farz`) resolved against
/// the live user properties: a bound value (`{"user": …, "value": …}`)
/// takes the property's current value (re-resolved on every
/// `resolve_general`, so property changes move the projection), falling
/// back to the binding's `value` default — the old object arm unwrapped
/// `value` only, freezing bound fovs at their editor defaults.
/// String general/camera field (`eye`/`center`/`up`) resolved
/// against the live user properties, like [`raw_number`]: the
/// schema stores these as plain strings (a user binding is stripped
/// to its authored default at load), so a bound eye froze at the
/// editor value until reload.
fn raw_string(v: &Value, key: &str, props: &UserPropertyMap) -> Option<String> {
    let raw: serde_json::Value = serde_json::from_str(&v.get(key)?.to_json_string()).ok()?;
    resolve_bound_string(&raw, props)
}

fn raw_number(v: &Value, key: &str, props: &UserPropertyMap) -> Option<f32> {
    let raw: serde_json::Value = serde_json::from_str(&v.get(key)?.to_json_string()).ok()?;
    // Mirror `scene_camera::fov_value`/`resolve_bound_value`: user
    // bindings resolve first every round (a nested binding's live
    // property beats its stale `value` shrink-wrap), plain wrapper
    // objects unwrap `value`, and every non-numeric/overflow/
    // wrong-typed resolution carries the innermost authored default
    // through instead of losing it to the caller's hard-coded
    // 50 / 0.01 / farz fallbacks.
    resolve_bound_number(&raw, props)
}

fn value_to_bool(v: &Value) -> Option<bool> {
    match v {
        Value::Bool(b) => Some(*b),
        Value::Number(n) | Value::BigNumber(n, _) => Some(*n != 0.0),
        // Mirror `coerce_bool` for bound/live values (`"true"`/`"1"`,
        // plus float-form numeric strings `"1.0"`/`"0.0"`/`"2"`).
        Value::String(s) => {
            let t = s.trim().to_ascii_lowercase();
            match t.as_str() {
                "true" | "1" => Some(true),
                "false" | "0" => Some(false),
                _ => t
                    .parse::<f64>()
                    .ok()
                    .filter(|n| n.is_finite())
                    .map(|n| n != 0.0),
            }
        }
        _ => None,
    }
}

fn value_to_f32(v: &Value) -> Option<f32> {
    match v {
        Value::Number(n) | Value::BigNumber(n, _) => Some(*n as f32).filter(|n| n.is_finite()),
        Value::String(s) => s.trim().parse::<f32>().ok().filter(|n| n.is_finite()),
        _ => None,
    }
}

fn value_to_string(v: &Value) -> Option<String> {
    match v {
        Value::String(s) => Some(s.clone()),
        _ => None,
    }
}

fn value_to_i32(v: &Value) -> Option<i32> {
    match v {
        // Fractional numbers are rejected (the schema default applies),
        // not truncated: `1.9` must not silently become blend mode 1.
        Value::Number(n) | Value::BigNumber(n, _) => {
            (n.is_finite() && n.fract() == 0.0 && *n >= i32::MIN as f64 && *n <= i32::MAX as f64)
                .then_some(*n as i32)
        }
        Value::String(s) => {
            let t = s.trim();
            t.parse::<i32>().ok().or_else(|| {
                // Integral float strings (`"2.0"`, `"2e0"`) count like
                // the numeric arm: finite, fractional part zero, in
                // i32 range — fractional strings stay rejected.
                let n: f64 = t.parse().ok()?;
                (n.is_finite() && n.fract() == 0.0 && n >= i32::MIN as f64 && n <= i32::MAX as f64)
                    .then_some(n as i32)
            })
        }
        _ => None,
    }
}

/// Live `parallaxDepth`: a raw bound form (when the scene object carried
/// one) resolves against user properties; otherwise the schema value.
fn resolve_parallax_depth(
    obj: &SceneObject,
    bound: Option<&UserBoundValue<String>>,
    props: &UserPropertyMap,
) -> Vec2 {
    match bound {
        Some(bound) => parse_vec2_or(&resolve_bound_value(bound, props), Vec2::ZERO),
        None => obj
            .parallax_depth
            .as_deref()
            .map(|d| parse_vec2_or(d, Vec2::ZERO))
            .unwrap_or(Vec2::ZERO),
    }
}

/// Live `colorBlendMode`: a raw bound form resolves against user
/// properties; otherwise the schema value (0 = normal).
fn resolve_color_blend_mode(
    obj: &SceneObject,
    bound: Option<&UserBoundValue<i32>>,
    props: &UserPropertyMap,
) -> i32 {
    match bound {
        Some(bound) => resolve_bound_value(bound, props),
        None => obj.color_blend_mode.unwrap_or(0),
    }
}

/// Rebuilds one object's raw parallax/blend bounds against the
/// *current* user properties (see `raw_object_bounds`).
fn build_object_bounds(
    raw: &HashMap<usize, (Option<Value>, Option<Value>)>,
    i: usize,
    props: &UserPropertyMap,
) -> (Option<UserBoundValue<String>>, Option<UserBoundValue<i32>>) {
    match raw.get(&i) {
        Some((p, c)) => (
            raw_bound::<String>(p.as_ref(), value_to_string, props, String::new()),
            raw_bound::<i32>(c.as_ref(), value_to_i32, props, 0),
        ),
        None => (None, None),
    }
}

/// Rebuilds one object's raw alignment/font/align/anchor bounds against
/// the *current* user properties (see `raw_object_string_bounds`).
fn build_object_string_bounds(
    raw: &HashMap<
        usize,
        (
            Option<Value>,
            Option<Value>,
            Option<Value>,
            Option<Value>,
            Option<Value>,
        ),
    >,
    i: usize,
    props: &UserPropertyMap,
) -> (
    Option<UserBoundValue<String>>,
    Option<UserBoundValue<String>>,
    Option<UserBoundValue<String>>,
    Option<UserBoundValue<String>>,
    Option<UserBoundValue<String>>,
) {
    match raw.get(&i) {
        Some((a, f, h, v, anchor)) => (
            raw_bound::<String>(a.as_ref(), value_to_string, props, String::new()),
            raw_bound::<String>(f.as_ref(), value_to_string, props, String::new()),
            raw_bound::<String>(h.as_ref(), value_to_string, props, String::new()),
            raw_bound::<String>(v.as_ref(), value_to_string, props, String::new()),
            raw_bound::<String>(anchor.as_ref(), value_to_string, props, String::new()),
        ),
        None => (None, None, None, None, None),
    }
}

/// Rebuilds one object's raw sound bounds against the *current* user
/// properties (see `raw_object_sound_bounds`), with the schema values
/// as the authored fallbacks for unresolvable bindings.
fn build_object_sound_bounds(
    raw: &HashMap<usize, (Option<Value>, Option<Value>, Option<Value>)>,
    i: usize,
    fallback: &(Option<String>, Option<f32>, Option<f32>),
    props: &UserPropertyMap,
) -> (
    Option<UserBoundValue<String>>,
    Option<UserBoundValue<f32>>,
    Option<UserBoundValue<f32>>,
) {
    match raw.get(&i) {
        Some((mode, min, max)) => (
            raw_bound::<String>(
                mode.as_ref(),
                value_to_string,
                props,
                fallback.0.clone().unwrap_or_else(|| "loop".into()),
            ),
            raw_bound::<f32>(
                min.as_ref(),
                value_to_f32,
                props,
                fallback.1.filter(|v| v.is_finite()).unwrap_or(0.0),
            ),
            raw_bound::<f32>(
                max.as_ref(),
                value_to_f32,
                props,
                fallback.2.filter(|v| v.is_finite()).unwrap_or(0.0),
            ),
        ),
        None => (None, None, None),
    }
}

/// Live sound `playbackmode`: a raw bound form resolves against user
/// properties; otherwise the schema value (`"loop"` default).
fn resolve_sound_playback(
    fallback: &Option<String>,
    bound: Option<&UserBoundValue<String>>,
    props: &UserPropertyMap,
) -> String {
    match bound {
        Some(bound) => resolve_bound_value(bound, props),
        None => fallback.clone().unwrap_or_else(|| "loop".into()),
    }
}

/// Live sound `mintime`/`maxtime`: a raw bound form resolves against
/// user properties (non-finite/non-numeric resolutions fall back to
/// the schema value); otherwise the schema value (0 default).
fn resolve_sound_time(
    bound: Option<&UserBoundValue<f32>>,
    schema: Option<f32>,
    props: &UserPropertyMap,
) -> f32 {
    let fallback = schema.filter(|v| v.is_finite()).unwrap_or(0.0);
    match bound {
        Some(bound) => finite_or(resolve_bound_value(bound, props), fallback),
        None => fallback,
    }
}

/// Live string field: a raw bound form resolves against user
/// properties; otherwise the schema value.
fn resolve_raw_string_bound(
    bound: Option<&UserBoundValue<String>>,
    schema: &Option<String>,
    props: &UserPropertyMap,
) -> Option<String> {
    bound
        .map(|bound| resolve_bound_value(bound, props))
        .or_else(|| schema.clone())
}

/// Effective `alignment`/`font`/`horizontalalign`/`verticalalign`/
/// `anchor` for one object: raw bound forms (when the scene object
/// carried them) resolved live, schema values otherwise.
#[derive(Clone, Default)]
struct EffectiveObjectStrings {
    alignment: Option<String>,
    font: Option<String>,
    horizontalalign: Option<String>,
    verticalalign: Option<String>,
    anchor: Option<String>,
}

impl EffectiveObjectStrings {
    fn from_schema(obj: &SceneObject) -> Self {
        Self {
            alignment: obj.alignment.clone(),
            font: obj.font.clone(),
            horizontalalign: obj.horizontalalign.clone(),
            verticalalign: obj.verticalalign.clone(),
            anchor: obj.anchor.clone(),
        }
    }

    fn for_object(
        raw: &HashMap<
            usize,
            (
                Option<Value>,
                Option<Value>,
                Option<Value>,
                Option<Value>,
                Option<Value>,
            ),
        >,
        i: usize,
        obj: &SceneObject,
        props: &UserPropertyMap,
    ) -> Self {
        let (a, f, h, v, anchor) = build_object_string_bounds(raw, i, props);
        Self {
            alignment: resolve_raw_string_bound(a.as_ref(), &obj.alignment, props),
            font: resolve_raw_string_bound(f.as_ref(), &obj.font, props),
            horizontalalign: resolve_raw_string_bound(h.as_ref(), &obj.horizontalalign, props),
            verticalalign: resolve_raw_string_bound(v.as_ref(), &obj.verticalalign, props),
            anchor: resolve_raw_string_bound(anchor.as_ref(), &obj.anchor, props),
        }
    }
}

/// Repeated sole-`value` wrappers stripped (`{"value": …}`, all keys
/// `value`, last duplicate wins): the raw-access entry points
/// (`general_raw`, the animated/raw-bound object scans,
/// `apply_attachments`, `collect_animations`) read whole subtrees
/// (`general`, `objects`, each object entry) that project files wrap
/// this way, and an unwrapped read missed the subtree entirely.
/// Binding-shaped wrappers (`{"user": …, "value": …}`,
/// `{"script": …, "value": …}`) strip the same way via the shared
/// `scene_assets::unwrap_value` (all callers — general/objects/entries —
/// go through this one helper).
fn sole_value_unwrapped<'a>(v: &'a Value) -> &'a Value {
    crate::scene_assets::unwrap_value(v)
}

/// Real data keys for the placeholder-gated failure unwraps below
/// (scene root, `general`/`camera` sections, object entries): a
/// wrapper carrying any of these is authored data at its position,
/// not a placeholder around the authored entry. Mirrors the
/// `WRAPPER_DATA_KEYS` list in `scene_camera` (eye/center/up included).
const ENTRY_DATA_KEYS: &[&str] = &[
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

/// [`sole_value_unwrapped`] plus sole-element ARRAY unwrapping, mirroring
/// `collect_camera_objects`' entry-level unwrap in `scene_camera`
/// (`[{…}]` held as a one-element array unwraps to the entry): raw
/// object-entry scans must land on the same entries the camera
/// collection (and its indices) sees.
fn sole_entry_unwrapped<'a>(mut v: &'a Value) -> &'a Value {
    loop {
        v = sole_value_unwrapped(v);
        // Multi-key failure-unwrap: a whole-entry position requires an
        // object (or the sole-element array below), so a multi-key
        // `{"value": {…entry…}, "extra": …}` wrapper's `value` member
        // is the authored entry when it lands on an object/array —
        // mirroring `sole_objects_array`'s whole-field unwrap and the
        // schema `entry_unwrapped`. Scalar members never unwrap into
        // an entry position.
        if matches!(v, Value::Object(_)) {
            // Placeholder-gated: a wrapper carrying real spec keys for
            // any position this helper serves (scene root `general`/
            // `objects`, general section keys, an object entry's
            // `id`/`visible`/`origin`/…, a property's `animation`) is
            // data at that position and is kept — only a wrapper that
            // parses as a placeholder there (no real keys, just
            // `value` plus filler) unwraps to its `value` member.
            let failed = crate::scene_assets::failure_unwrap_gated(v, ENTRY_DATA_KEYS);
            if !std::ptr::eq(failed, v) && matches!(failed, Value::Object(_) | Value::Array(_)) {
                v = failed;
                continue;
            }
        }
        if let Value::Array(a) = v {
            if a.len() == 1 {
                let inner = sole_value_unwrapped(&a[0]);
                if matches!(inner, Value::Object(_) | Value::Array(_)) {
                    v = inner;
                    continue;
                }
            }
        }
        return v;
    }
}

/// The raw `objects` array behind sole-`value` wrappers and sole-element
/// array wrappers (`[{"value": […objects…]}]`, `[[…objects…]]`), mirroring
/// `collect_camera_objects`' `unwrap_objects`: a one-element array only
/// unwraps when its sole element unwraps to an ARRAY (a genuine
/// one-object scene keeps its array). A bare object (`objects` held as
/// a single entry, or behind a wrapper whose `value` is one entry)
/// wraps as a one-object list — the raw-object scans below indexed
/// entries by position, so a bare object lost every object.
fn sole_objects_array<'a>(v: &'a Value) -> Option<Cow<'a, Vec<Value>>> {
    let mut v = sole_value_unwrapped(v);
    loop {
        match v {
            Value::Array(a) => {
                if a.len() == 1 {
                    // Sole-element failure-unwrap too: a sole
                    // multi-key wrapper holding the array flattens
                    // when the candidate actually is an array
                    // (mirroring the schema `tolerant_list`).
                    // Placeholder/data-key gated like
                    // `sole_entry_unwrapped`: a sole genuine entry
                    // carrying real entry keys (`id`/`name`/…) plus a
                    // `value` member is data at this position, not a
                    // wrapper around the objects array.
                    let inner = crate::scene_assets::failure_unwrap_gated(
                        sole_value_unwrapped(&a[0]),
                        ENTRY_DATA_KEYS,
                    );
                    if inner.as_array().is_some() {
                        v = inner;
                        continue;
                    }
                }
                return Some(Cow::Borrowed(a));
            }
            // Multi-key whole-field failure-unwrap: `objects` held as
            // `{"value":[…objects…],"extra":…}` unwraps to its
            // authored list (a raw object cannot be the objects
            // array, so its `value` member is). Placeholder/data-key
            // gated like `sole_entry_unwrapped`: a bare entry object
            // carrying real entry keys keeps its own `value` member.
            _ => {
                let failed = crate::scene_assets::failure_unwrap_gated(v, ENTRY_DATA_KEYS);
                if failed.as_array().is_some() {
                    v = failed;
                    continue;
                }
                // Bare-object wrap: the failure landing (or the raw
                // value itself) is a single object entry — index 0.
                if matches!(failed, Value::Object(_)) {
                    return Some(Cow::Owned(vec![failed.clone()]));
                }
                return None;
            }
        }
    }
}

/// A stored inverse-world view matrix is usable only when it is
/// finite *and* non-singular with a finite determinant: a finite
/// but singular (or overflow-determinant) matrix collapses the
/// scene to a plane/line instead of falling back to the look-at
/// basis.
fn view_matrix_sane(m: &Mat4) -> bool {
    if !m.is_finite() {
        return false;
    }
    // Determinant in f64: a finite matrix whose f32 determinant
    // overflows to infinity (or underflows to zero) is still
    // non-singular — the f64 determinant of an f32-entry matrix
    // (entries bounded by f32::MAX, products bounded by ~1e154)
    // stays finite, so finiteness/nonzero there is the real test.
    let det = DMat4::from_cols_array(&m.to_cols_array().map(|v| v as f64)).determinant();
    det.is_finite() && det != 0.0
}

/// Conditional-name string form (the `de_condition_name` equivalent):
/// a bare string counts verbatim; a repeated single-key `{"value": …}`
/// wrapper (all keys `value`, last wins) unwraps first; bool/number
/// scalars normalize to their string form (`2`, `2.5`, `true`, with big
/// integers kept as their verbatim lexeme). Null/array/object names
/// are no name at all.
fn condition_name_string(v: &Value) -> Option<String> {
    let mut v = v;
    // Sole-`value` wrappers and sole-element arrays unwrap together
    // (`["x"]`, `[{"value": "x"}]` name the same property as `"x"` —
    // the sole-array spelling was dropped to no-name, losing the
    // whole binding); after a failure-unwrap lands, the sole steps
    // run again (its `value` member may itself be `["x"]`).
    loop {
        loop {
            match v {
                Value::Object(entries)
                    if !entries.is_empty() && entries.iter().all(|(k, _)| k == "value") =>
                {
                    match entries.last() {
                        // Duplicate `value` keys: unwrap the last-wins entry.
                        Some((_, inner)) => v = inner,
                        _ => return None,
                    }
                }
                Value::Array(items) if items.len() == 1 => {
                    v = &items[0];
                }
                _ => break,
            }
        }
        // Failure-unwrap (mirrors `de_condition`/`de_condition_name`): a
        // non-scalar here can only be a (multi-key) wrapper object — its
        // `value` member is the authored scalar.
        let failed = crate::scene_assets::failure_value_member_unwrap(v);
        if std::ptr::eq(failed, v) {
            break;
        }
        v = failed;
    }
    match v {
        Value::String(s) => Some(s.clone()),
        Value::Bool(b) => Some(b.to_string()),
        Value::Number(n) => Some(n.to_string()),
        Value::BigNumber(_, lexeme) => Some(lexeme.clone()),
        _ => None,
    }
}

/// Builds a we-formats `UserBoundValue` from raw JSON (Form A/B/C) for fields the schema lacks.
/// A binding whose `value` is itself a binding object re-resolves
/// recursively (bounded depth, like `resolve_bound_with`): the inner
/// authored default is carried as the outer binding's default instead
/// of dropping the whole field to the caller's hard-coded default,
/// and a user-less wrapper passes the inner binding through intact.
fn raw_bound<T>(
    v: Option<&Value>,
    conv: fn(&Value) -> Option<T>,
    props: &UserPropertyMap,
    fallback: T,
) -> Option<UserBoundValue<T>>
where
    T: Clone,
{
    fn raw_bound_depth<T>(
        v: &Value,
        conv: fn(&Value) -> Option<T>,
        depth: usize,
        props: &UserPropertyMap,
        fallback: &T,
    ) -> Option<UserBoundValue<T>>
    where
        T: Clone,
    {
        if depth > 32 {
            return None;
        }
        // Sole-element array unwrap for the whole value (and, through
        // the recursion below, the inner `value`): `[{"value": 3}]` /
        // `{"value": [3]}` read as the bare forms — an array here never
        // converts through `conv`, so without this the binding dropped
        // to the caller's hard-coded default.
        let mut v = v;
        loop {
            match v {
                Value::Array(items) if items.len() == 1 => {
                    v = &items[0];
                }
                _ => break,
            }
        }
        if let Some(plain) = conv(v) {
            return Some(UserBoundValue::Plain(plain));
        }
        // No `value` key (user-only binding) or an unconvertible one must
        // not drop the binding when a `user` spec is present: the user
        // spec is read below first, and a user-carrying binding is
        // retained with the caller's fallback default (live property
        // wins at resolve time). `None` is returned only when there is
        // no user spec and no convertible inner value.
        let inner_opt = v.get("value");
        let inner_bound =
            inner_opt.and_then(|inner| raw_bound_depth(inner, conv, depth + 1, props, fallback));
        // Unwrap a sole-`value`-wrapped user spec first (`{"user":
        // {"value": "x"}}`, `{"user": {"value": {"name": …, "condition":
        // …}}}`): both spellings carry the same spec as their bare forms
        // and dropped to `user = None` (losing the whole binding) before.
        let mut user_v = v.get("user");
        loop {
            match user_v {
                // Sole-element array user spec (`{"user": ["x"]}`,
                // `{"user": [{"name": …, "condition": …}]}`): the sole
                // element is the spec, in either spelling — without
                // this step both fell to the scalar arm and dropped
                // to `user = None`, losing the whole binding.
                Some(Value::Array(items)) if items.len() == 1 => {
                    user_v = Some(&items[0]);
                    continue;
                }
                Some(Value::Object(entries))
                    if !entries.is_empty() && entries.iter().all(|(k, _)| k == "value") =>
                {
                    match entries.last() {
                        Some((_, inner_user)) => {
                            user_v = Some(inner_user);
                            continue;
                        }
                        _ => break,
                    }
                }
                // Failure-unwrap: a multi-key wrapper around the spec
                // (`{"value": {"name": …}, "extra": …}`) has no `name`
                // of its own — its `value` member is the authored
                // spec. A conditional spec carrying its own `name`
                // (plus a default `value`) is NOT unwrapped.
                Some(Value::Object(entries))
                    if entries.iter().any(|(k, _)| k == "value")
                        && !entries.iter().any(|(k, _)| k == "name") =>
                {
                    match entries.iter().rev().find(|(k, _)| k == "value") {
                        Some((_, inner_user)) => {
                            user_v = Some(crate::scene_assets::unwrap_value(inner_user));
                            continue;
                        }
                        _ => break,
                    }
                }
                _ => break,
            }
        }
        let user = match user_v {
            Some(obj @ Value::Object(_)) => {
                // The conditional name accepts the same wrapped /
                // scalar forms as the condition below (see
                // `condition_name_string`): bare-string-only here
                // dropped wrapped (`{"value": "x"}`) and numeric
                // names to `user = None`, losing the whole binding.
                obj.get("name")
                    .and_then(condition_name_string)
                    .and_then(|name| {
                        // Mirror `de_condition`: string conditions count
                        // verbatim and number/bool conditions normalize
                        // to their string form (`2`, `2.5`, `true`);
                        // absent/`null` conditions are no condition at
                        // all, but a non-scalar condition that survives
                        // the wrapper unwraps FAILS the whole spec (the
                        // user spec drops, exactly like the schema's
                        // untagged fallback to the authored default).
                        let condition: Option<Option<String>> = match obj.get("condition") {
                            None => Some(None),
                            Some(mut v) => {
                                // Single-key `{"value": …}` wrapper unwrap
                                // (repeatedly, last-wins on duplicate
                                // `value` keys like serde's dedupe).
                                loop {
                                    match v {
                                        // Sole-element array condition
                                        // (`[1]`, `[[1]]`): the sole element
                                        // is the condition (mirrors the
                                        // schema's `de_condition`).
                                        Value::Array(items) if items.len() == 1 => {
                                            v = &items[0];
                                            continue;
                                        }
                                        Value::Object(entries)
                                            if !entries.is_empty()
                                                && entries.iter().all(|(k, _)| k == "value") =>
                                        {
                                            match entries.last() {
                                                Some((_, inner)) => {
                                                    v = inner;
                                                    continue;
                                                }
                                                _ => break,
                                            }
                                        }
                                        _ => break,
                                    }
                                }
                                // Failure-unwrap: a still-object condition
                                // can only be a multi-key wrapper — its
                                // `value` member is the authored condition.
                                // Sole re-unwrap after the failure landing:
                                // a `value` member held as `[1]` /
                                // `[{"value": 1}]` is the same sole-array
                                // condition spelling the loop above handles,
                                // and failed the whole spec without it.
                                let mut v = if matches!(v, Value::Object(_)) {
                                    crate::scene_assets::failure_value_member_unwrap(v)
                                } else {
                                    v
                                };
                                loop {
                                    match v {
                                        Value::Array(items) if items.len() == 1 => {
                                            v = &items[0];
                                            continue;
                                        }
                                        Value::Object(entries)
                                            if !entries.is_empty()
                                                && entries.iter().all(|(k, _)| k == "value") =>
                                        {
                                            match entries.last() {
                                                Some((_, inner)) => {
                                                    v = inner;
                                                    continue;
                                                }
                                                _ => break,
                                            }
                                        }
                                        _ => break,
                                    }
                                }
                                match v {
                                    Value::Null => Some(None),
                                    Value::String(s) => Some(Some(s.clone())),
                                    Value::Bool(b) => Some(Some(b.to_string())),
                                    Value::Number(n) => Some(Some(n.to_string())),
                                    // Big integers keep their verbatim
                                    // lexeme, like serde's `Number::to_string`.
                                    Value::BigNumber(_, lexeme) => Some(Some(lexeme.clone())),
                                    // Non-scalar (array/object): the spec
                                    // fails whole — no spec at all.
                                    _ => None,
                                }
                            }
                        };
                        condition
                            .map(|condition| UserConditionSpec::Conditional { name, condition })
                    })
            }
            // Bare scalar user spec (string/bool/number name): the same
            // `condition_name_string` normalisation the conditional name
            // gets, so wrapped and numeric property names survive.
            Some(other) => condition_name_string(other).map(UserConditionSpec::PropertyName),
            _ => None,
        };
        if user.is_none() {
            if let Some(inner) = inner_bound {
                return Some(inner);
            }
            return None;
        }
        // The outer binding's default is the inner binding *resolved
        // against user properties* (like the camera fov path's
        // `resolve_bound_with`): a live inner property wins over the
        // inner authored default when the outer property is absent at
        // resolve time, instead of collapsing to the plain default and
        // losing the inner user property entirely. A wrong-typed live
        // inner value falls back to the inner default.
        // Inner live resolution goes through the same typed resolver
        // as every other nested binding (`resolve_bound_with` over
        // `resolve_json_binding`): full project-object values unwrap
        // (`user_prop_value`), conditional inner bindings evaluate
        // their condition, and bool targets coerce `"true"`/numbers —
        // the old raw `props.get` + plain converter ignored all three
        // and collapsed to the inner default. Any non-convertible
        // resolution carries the inner authored default.
        // No convertible inner value (user-only binding, or a `value`
        // the converter rejects): retain the binding with the caller's
        // fallback default; a live user property still wins over it at
        // resolve time through the bound resolver.
        let inner_default = match &inner_bound {
            Some(b) => b.default_value().clone(),
            None => fallback.clone(),
        };
        let inner_serde: Option<serde_json::Value> =
            inner_opt.and_then(|inner| serde_json::from_str(&inner.to_json_string()).ok());
        let value = inner_serde
            .and_then(|raw| {
                resolve_bound_with(&raw, props, |sv| {
                    let local = Value::parse(&sv.to_string()).ok()?;
                    conv(&local)
                })
            })
            .unwrap_or(inner_default);
        Some(UserBoundValue::Bound {
            user,
            script: None,
            scriptproperties: None,
            value,
        })
    }
    let v = v?;
    raw_bound_depth(v, conv, 0, props, &fallback)
}

fn opt_bool(b: &Option<UserBoundValue<bool>>, props: &UserPropertyMap, default: bool) -> bool {
    b.as_ref()
        .map(|b| resolve_bound_bool(b, props))
        .unwrap_or(default)
}

fn opt_f32(b: &Option<UserBoundValue<f32>>, props: &UserPropertyMap, default: f32) -> f32 {
    b.as_ref()
        .map(|b| finite_or(resolve_bound_value(b, props), default))
        .unwrap_or(default)
}

/// Resolves a vec2-shaped bound value (`"x y"` or a bare scalar, like `padding`) to its x
/// component.
fn opt_vec2_x(
    b: &Option<UserBoundValue<FlexibleVecString>>,
    props: &UserPropertyMap,
    default: f32,
) -> f32 {
    b.as_ref()
        .map(|b| {
            let raw: FlexibleVecString = resolve_bound_value(b, props);
            finite_or(parse_vec2_or(&raw.0, Vec2::splat(default)).x, default)
        })
        .unwrap_or(default)
}

/// Text-layer style from the scene object (bound values resolved).
#[allow(dead_code)]
fn text_style(obj: &SceneObject, props: &UserPropertyMap) -> TextStyle {
    text_style_with(obj, props, &EffectiveObjectStrings::from_schema(obj))
}

/// [`text_style`] with live-resolved alignment/font/align strings (raw
/// bound forms resolved against user properties, schema values
/// otherwise — see `raw_object_string_bounds`).
fn text_style_with(
    obj: &SceneObject,
    props: &UserPropertyMap,
    strings: &EffectiveObjectStrings,
) -> TextStyle {
    let pointsize = opt_f32(&obj.pointsize, props, DEFAULT_POINT_SIZE);
    TextStyle {
        pointsize: if pointsize.is_finite() && pointsize > 0.0 {
            pointsize
        } else {
            DEFAULT_POINT_SIZE
        },
        font: strings.font.clone().filter(|f| !f.trim().is_empty()),
        halign: HAlign::parse(strings.horizontalalign.as_deref()),
        valign: VAlign::parse(strings.verticalalign.as_deref()),
        padding: {
            let p = opt_vec2_x(&obj.padding, props, 0.0);
            if p.is_finite() && p > 0.0 {
                p
            } else {
                0.0
            }
        },
        // A box hung from its origin by the text alignment (`anchor` none) keeps the text edge
        // on the origin (2134765860's bottom-right date sits just under its clock); only a box
        // anchored explicitly (`anchor: center`, its clock) insets its text by the padding.
        inset_padding: !text_anchored_by_alignment_values(
            strings.alignment.as_deref(),
            strings.anchor.as_deref(),
        ),
    }
}

#[allow(dead_code)]
fn text_anchored_by_alignment(obj: &SceneObject) -> bool {
    text_anchored_by_alignment_values(obj.alignment.as_deref(), obj.anchor.as_deref())
}

fn text_anchored_by_alignment_values(alignment: Option<&str>, anchor: Option<&str>) -> bool {
    // An empty/whitespace alignment counts as absent (it derives from
    // the text alignment in `resolve_transform`, not an explicit anchor).
    alignment.is_none_or(|a| a.trim().is_empty())
        && anchor
            .map(|a| a.trim().to_ascii_lowercase())
            .is_none_or(|a| a.is_empty() || a == "none")
}

/// Segment-boundary suffix match on a normalized path: `path` equals
/// `suffix` or ends with `/suffix` — a bare `ends_with(suffix)` also
/// matched mid-segment (`mymodels/util/solidlayer.json` counted as the
/// stock solid layer).
fn path_ends_with_segment(path: &str, suffix: &str) -> bool {
    path == suffix
        || path
            .strip_suffix(suffix)
            .is_some_and(|pre| pre.ends_with('/'))
}

fn normalize_path(p: &str) -> String {
    p.trim()
        .trim_start_matches(['/', '\\'])
        .replace('\\', "/")
        .to_ascii_lowercase()
}

fn fmt_vec3(v: Vec3) -> String {
    format!("{} {} {}", v.x, v.y, v.z)
}

fn fmt_vec2(v: Vec2) -> String {
    format!("{} {}", v.x, v.y)
}

/// Parses a stringified JS value into vector components: `"x y z"`, `"x,y,z"`, a JSON array, or
/// a JSON object with `x`/`y`/`z` keys (what `JSON.stringify(Vec3)` produces).
/// A SceneScript return value as a shader-constant JSON value: numbers, `"x y z"` strings,
/// arrays and `{x,y,z,w}` / `{r,g,b}` objects become numbers / component arrays.
fn script_value_to_json(value: &str) -> Option<Value> {
    let t = value.trim();
    let parsed = Value::parse(t).unwrap_or_else(|_| Value::String(t.to_string()));
    match parsed {
        Value::Object(_) => {
            // Missing components stay as null placeholders (trailing ones trimmed) so a
            // later component does not shift into an earlier slot.
            let mut comps: Vec<Value> = [["x", "r"], ["y", "g"], ["z", "b"], ["w", "a"]]
                .iter()
                .map(|keys| {
                    keys.iter()
                        .find_map(|k| parsed.get(k))
                        .cloned()
                        .unwrap_or(Value::Null)
                })
                .collect();
            while comps.last().is_some_and(Value::is_null) {
                comps.pop();
            }
            (!comps.is_empty()).then_some(Value::Array(comps))
        }
        Value::Null => None,
        other => Some(other),
    }
}

fn parse_script_components(raw: &str) -> Vec<f32> {
    // Every token/element advances exactly one slot: a bad or non-finite component
    // becomes NaN (which `apply_components2/3` keeps the current value for) instead of
    // being dropped and shifting later components into the wrong slots.
    let slot = |n: f64| {
        let f = n as f32;
        if f.is_finite() {
            f
        } else {
            f32::NAN
        }
    };
    let t = raw.trim();
    if t.starts_with('{') || t.starts_with('[') {
        if let Ok(v) = Value::parse(t) {
            if let Some(arr) = v.as_array() {
                return arr
                    .iter()
                    .map(|e| e.as_f64().map_or(f32::NAN, slot))
                    .collect();
            }
            let mut out: Vec<f32> = ["x", "y", "z", "w"]
                .iter()
                .map(|key| v.get(key).and_then(Value::as_f64).map_or(f32::NAN, slot))
                .collect();
            while out.last().is_some_and(|v| v.is_nan()) {
                out.pop();
            }
            return out;
        }
    }
    t.trim_matches('"')
        .split(|c: char| c.is_whitespace() || c == ',')
        .filter(|s| !s.is_empty())
        .map(|s| {
            s.parse::<f32>()
                .ok()
                .filter(|v| v.is_finite())
                .unwrap_or(f32::NAN)
        })
        .collect()
}

fn apply_components3(current: Vec3, comps: &[f32]) -> Vec3 {
    let mut out = current.to_array();
    for (slot, c) in out.iter_mut().zip(comps) {
        // A script returning inf/NaN (e.g. a 1e300 JSON number cast to f32) keeps the
        // current component instead of poisoning the transform permanently.
        if c.is_finite() {
            *slot = *c;
        }
    }
    Vec3::from_array(out)
}

fn apply_components2(current: Vec2, comps: &[f32]) -> Vec2 {
    let mut out = current.to_array();
    for (slot, c) in out.iter_mut().zip(comps) {
        if c.is_finite() {
            *slot = *c;
        }
    }
    Vec2::from_array(out)
}

/// Whether any property of `obj` carries a SceneScript, including effect-level scripts
/// (`effects[].visible` and scripted pass `constantshadervalues`) whose output only
/// reaches the scene through a layer for this object.
fn object_has_script(obj: &SceneObject) -> bool {
    obj.origin.script().is_some()
        || obj.scale.script().is_some()
        || obj.angles.script().is_some()
        || obj.visible.script().is_some()
        || obj.alpha.script().is_some()
        || obj.color.script().is_some()
        || obj.brightness.script().is_some()
        || obj.size.as_ref().is_some_and(|s| s.script().is_some())
        || obj.text.as_ref().is_some_and(|t| t.script().is_some())
        || obj.effects.iter().any(|e| {
            e.visible.script().is_some()
                || e.passes.iter().any(|p| {
                    p.constantshadervalues
                        .values()
                        .any(|v| v.script().is_some())
                })
        })
}

#[allow(dead_code)]
fn resolve_transform(
    obj: &SceneObject,
    props: &UserPropertyMap,
    fallback_size: Vec2,
) -> LayerTransform {
    resolve_transform_with(
        obj,
        props,
        fallback_size,
        &EffectiveObjectStrings::from_schema(obj),
    )
}

/// [`resolve_transform`] with live-resolved alignment strings (raw
/// bound forms resolved against user properties — see
/// `raw_object_string_bounds`).
fn resolve_transform_with(
    obj: &SceneObject,
    props: &UserPropertyMap,
    fallback_size: Vec2,
    strings: &EffectiveObjectStrings,
) -> LayerTransform {
    let fallback_size = finite_or_vec2(fallback_size, Vec2::ZERO);
    LayerTransform {
        origin: finite_or_vec3(
            parse_vec3_or(&resolve_bound_value(&obj.origin, props), Vec3::ZERO),
            Vec3::ZERO,
        ),
        scale: finite_or_vec3(
            parse_vec3_or(&resolve_bound_value(&obj.scale, props), Vec3::ONE),
            Vec3::ONE,
        ),
        angles: finite_or_vec3(
            parse_vec3_or(&resolve_bound_value(&obj.angles, props), Vec3::ZERO),
            Vec3::ZERO,
        ),
        size: finite_or_vec2(
            obj.size
                .as_ref()
                .map(|s| parse_vec2_or(&resolve_bound_value(s, props), fallback_size))
                .unwrap_or(fallback_size),
            fallback_size,
        ),
        alignment: strings
            .alignment
            .as_ref()
            .filter(|a| !a.trim().is_empty())
            .cloned()
            .or_else(|| {
                obj.text.as_ref().map(|_| {
                    text_box_alignment_values(
                        strings.anchor.as_deref(),
                        strings.verticalalign.as_deref(),
                        strings.horizontalalign.as_deref(),
                    )
                })
            })
            .unwrap_or_else(|| "center".into()),
    }
}

/// Where a text layer's box hangs from its `origin`. With `anchor` `none` (or absent) the box
/// follows the text alignment, so left-aligned text starts at the origin and top-aligned text
/// hangs below it (3122339805's window headers sit just right of their `origin`); any other
/// `anchor` value names the anchor directly.
#[allow(dead_code)]
fn text_box_alignment(obj: &SceneObject) -> String {
    text_box_alignment_values(
        obj.anchor.as_deref(),
        obj.verticalalign.as_deref(),
        obj.horizontalalign.as_deref(),
    )
}

fn text_box_alignment_values(
    anchor: Option<&str>,
    verticalalign: Option<&str>,
    horizontalalign: Option<&str>,
) -> String {
    let norm = |s: Option<&str>| s.map(|v| v.trim().to_ascii_lowercase());
    if let Some(anchor) = norm(anchor).filter(|a| !a.is_empty() && a != "none") {
        return anchor;
    }
    let v = match norm(verticalalign).as_deref() {
        Some("top") => "top",
        Some("bottom") => "bottom",
        _ => "",
    };
    let h = match norm(horizontalalign).as_deref() {
        Some("left") => "left",
        Some("right") => "right",
        _ => "",
    };
    match (v, h) {
        ("", "") => "center".into(),
        (v, h) => format!("{v}{h}"),
    }
}

/// Output of [`load_layer_kind`]: the kind plus the size fallback for objects without `size`.
type LoadedKind = (SceneLayerKind, Vec2);

/// Stock white texture solid layers are drawn from when they carry effects.
pub const SOLID_EFFECT_TEXTURE: &str = "materials/util/white.tex";

/// An image layer equivalent to a solid layer: `genericimage2` over the stock white texture.
fn solid_as_image(model_path: &str) -> SceneLayerKind {
    let material = MaterialFile::from_json_str(
        r#"{ "passes": [ { "shader": "genericimage2", "blending": "translucent",
             "textures": [ "util/white" ] } ] }"#,
    )
    .ok();
    SceneLayerKind::Image {
        model_path: model_path.to_string(),
        model: ModelJsonFile::default(),
        material,
        texture_paths: vec![Some(SOLID_EFFECT_TEXTURE.to_string())],
        puppet_path: None,
    }
}

/// Attachment point name for one authored `"attachment"` value,
/// resolved against the live user properties: a user-bound name
/// (`{"user": "point", "value": "head"}`) takes the property's
/// current value (falling back to the binding's authored default
/// inside `resolve_bound_string`, like `raw_string`), and plain /
/// `{value}`-wrapped / sole-array spellings read their authored
/// string through the scalar unwrap chain.
fn resolve_attachment_name(v: &Value, props: &UserPropertyMap) -> Option<String> {
    let raw: serde_json::Value = serde_json::from_str(&v.to_json_string()).ok()?;
    if let Some(s) = resolve_bound_string(&raw, props) {
        return Some(s);
    }
    let mut u = crate::scene_assets::scalar_unwrapped(v);
    loop {
        match u {
            Value::Array(items) if items.len() == 1 => {
                u = crate::scene_assets::scalar_unwrapped(&items[0]);
            }
            _ => break,
        }
    }
    u.as_str().map(str::to_string)
}

impl SceneGraph {
    /// Loads `scene_path` (normally `"scene.json"`) through `vfs`.
    ///
    /// `user_props_json` is a JSON object of current `project.json` user-property values (plain
    /// values or full property objects). `monitor_size` is used for `orthogonalprojection.auto`
    /// and perspective scenes. Missing assets are recorded in [`SceneGraph::warnings`] and the
    /// affected layer is skipped.
    pub fn load(
        vfs: &WeVirtualFileSystem,
        scene_path: &str,
        user_props_json: Option<&str>,
        monitor_size: Vec2,
    ) -> Result<SceneGraph, SceneLoadError> {
        // GIF-scene packages (`gifscene.pkg`, e.g. 843532366) ship `gifscene.json` instead.
        let mut gif_scene = scene_path.eq_ignore_ascii_case("gifscene.json");
        let text = vfs
            .read_string(scene_path)
            .or_else(|e| match scene_path {
                "scene.json" if e.kind() == std::io::ErrorKind::NotFound => {
                    gif_scene = true;
                    vfs.read_string("gifscene.json").map_err(|_| e)
                }
                _ => Err(e),
            })
            .map_err(|source| SceneLoadError::Io {
                path: scene_path.to_string(),
                source,
            })?;
        let scene = parse_scene_json(&text).map_err(|e| SceneLoadError::Scene {
            path: scene_path.to_string(),
            message: e.to_string(),
        })?;
        let user_props = match user_props_json.map(str::trim).filter(|s| !s.is_empty()) {
            Some(json) => parse_user_properties(json)
                .map_err(|e| SceneLoadError::UserProperties(e.to_string()))?,
            None => UserPropertyMap::new(),
        };

        let mut warnings = Vec::new();
        let raw = match Value::parse_scene_lenient(&text) {
            Ok(v) => Some(v),
            Err(e) => {
                let msg = format!("{scene_path}: raw JSON re-parse failed ({e}); using defaults");
                tracing::warn!("{msg}");
                warnings.push(msg);
                None
            }
        };
        let general_raw = raw
            .as_ref()
            .and_then(|r| sole_entry_unwrapped(r).get("general"))
            .map(|g| sole_entry_unwrapped(g).clone())
            .unwrap_or_default();
        // Raw `camera` subtree, stored like `general_raw`: eye/center/up
        // resolve (live, user-bound forms included) from here in
        // `resolve_general` — reading them from `general_raw` missed
        // every top-level `camera` binding.
        let camera_raw = raw
            .as_ref()
            .and_then(|r| sole_entry_unwrapped(r).get("camera"))
            .map(|c| sole_entry_unwrapped(c).clone())
            .unwrap_or_default();
        let animated_objects: HashSet<usize> = raw
            .as_ref()
            .and_then(|r| sole_entry_unwrapped(r).get("objects"))
            .and_then(sole_objects_array)
            .map(|objects| {
                objects
                    .iter()
                    .enumerate()
                    .filter(|(_, o)| {
                        let o = sole_entry_unwrapped(o);
                        ScriptProperty::ALL.iter().any(|p| {
                            // `visible` keyframes apply through
                            // `apply_property_value` like scripts do;
                            // excluding them kept a payload-free object
                            // with only a visible track from promoting to
                            // a group layer (its track then never ran).
                            !matches!(p, ScriptProperty::Text)
                                && o.get(p.as_str())
                                    .and_then(|v| sole_entry_unwrapped(v).get("animation"))
                                    .is_some()
                        })
                    })
                    .map(|(i, _)| i)
                    .collect()
            })
            .unwrap_or_default();
        // Raw bound `parallaxDepth`/`colorBlendMode` forms per object
        // (schema values strip the binding to its default): stored
        // unresolved so both fields re-resolve live (including nested
        // inner bindings) against current user properties.
        let raw_object_bounds: HashMap<usize, (Option<Value>, Option<Value>)> = raw
            .as_ref()
            .and_then(|r| sole_entry_unwrapped(r).get("objects"))
            .and_then(sole_objects_array)
            .map(|objects| {
                objects
                    .iter()
                    .enumerate()
                    .filter_map(|(i, o)| {
                        let o = sole_entry_unwrapped(o);
                        let parallax = o.get("parallaxDepth").cloned();
                        let blend = o.get("colorBlendMode").cloned();
                        (parallax.is_some() || blend.is_some()).then_some((i, (parallax, blend)))
                    })
                    .collect()
            })
            .unwrap_or_default();
        // Raw bound `alignment`/`font`/`horizontalalign`/`verticalalign`/
        // `anchor` forms per object (the schema strips bindings to their
        // `value` defaults via `unbound`): stored unresolved like
        // `raw_object_bounds` above so all five re-resolve live against
        // current user properties (see `build_object_string_bounds`).
        let raw_object_string_bounds: HashMap<
            usize,
            (
                Option<Value>,
                Option<Value>,
                Option<Value>,
                Option<Value>,
                Option<Value>,
            ),
        > = raw
            .as_ref()
            .and_then(|r| sole_entry_unwrapped(r).get("objects"))
            .and_then(sole_objects_array)
            .map(|objects| {
                objects
                    .iter()
                    .enumerate()
                    .filter_map(|(i, o)| {
                        let o = sole_entry_unwrapped(o);
                        let alignment = o.get("alignment").cloned();
                        let font = o.get("font").cloned();
                        let horizontalalign = o.get("horizontalalign").cloned();
                        let verticalalign = o.get("verticalalign").cloned();
                        let anchor = o.get("anchor").cloned();
                        (alignment.is_some()
                            || font.is_some()
                            || horizontalalign.is_some()
                            || verticalalign.is_some()
                            || anchor.is_some())
                        .then_some((i, (alignment, font, horizontalalign, verticalalign, anchor)))
                    })
                    .collect()
            })
            .unwrap_or_default();
        // Raw bound sound `playbackmode`/`mintime`/`maxtime` forms per
        // object (same `unbound` stripping): stored unresolved so they
        // re-resolve live like `volume` (see `build_object_sound_bounds`).
        let raw_object_sound_bounds: HashMap<usize, (Option<Value>, Option<Value>, Option<Value>)> =
            raw.as_ref()
                .and_then(|r| sole_entry_unwrapped(r).get("objects"))
                .and_then(sole_objects_array)
                .map(|objects| {
                    objects
                        .iter()
                        .enumerate()
                        .filter_map(|(i, o)| {
                            let o = sole_entry_unwrapped(o);
                            let playbackmode = o.get("playbackmode").cloned();
                            let mintime = o.get("mintime").cloned();
                            let maxtime = o.get("maxtime").cloned();
                            (playbackmode.is_some() || mintime.is_some() || maxtime.is_some())
                                .then_some((i, (playbackmode, mintime, maxtime)))
                        })
                        .collect()
                })
                .unwrap_or_default();

        // Raw bound `copybackground` forms per object (schema strips the
        // binding to its default bool): stored unresolved with the
        // pristine schema value, re-resolved live in
        // `resolve_layer_values` like the sound bounds above.
        let raw_object_copybackground: HashMap<usize, (Value, Option<bool>)> = raw
            .as_ref()
            .and_then(|r| sole_entry_unwrapped(r).get("objects"))
            .and_then(sole_objects_array)
            .map(|objects| {
                objects
                    .iter()
                    .enumerate()
                    .filter_map(|(i, o)| {
                        let o = sole_entry_unwrapped(o);
                        o.get("copybackground").cloned().map(|v| {
                            (
                                i,
                                (v, scene.objects.get(i).and_then(|so| so.copybackground)),
                            )
                        })
                    })
                    .collect()
            })
            .unwrap_or_default();
        // Pristine schema fallbacks (captured before any live write-back
        // can mutate `scene.objects` / `scene.general`).
        let sound_schema_values: Vec<(Option<String>, Option<f32>, Option<f32>)> = scene
            .objects
            .iter()
            .map(|o| (o.playbackmode.clone(), o.mintime, o.maxtime))
            .collect();
        let general_schema_colors = (
            scene.general.ambientcolor.clone(),
            scene.general.skylightcolor.clone(),
        );
        let any_object_has_script = scene.objects.iter().any(object_has_script);
        let mut graph = SceneGraph {
            scene_path: scene_path.to_string(),
            scene,
            general_raw,
            camera_raw,
            user_props,
            monitor_size,
            scene_size: DEFAULT_SCENE_SIZE,
            camera: CameraRuntime::default(),
            clear_color: Vec3::ZERO,
            clear_enabled: true,
            layers: Vec::new(),
            warnings,
            diagnostics: DiagnosticsLog::default(),
            nodes: Vec::new(),
            particles: Vec::new(),
            render_bound_keys: HashSet::new(),
            render_epoch: 0,
            animations: Vec::new(),
            zoom_timeline: None,
            effect_overrides: HashMap::new(),
            camera_objects: raw.as_ref().map(collect_camera_objects).unwrap_or_default(),
            animated_objects,
            raw_object_bounds,
            raw_object_string_bounds,
            raw_object_sound_bounds,
            sound_schema_values,
            general_schema_colors,
            raw_object_copybackground,
            any_object_has_script,
            attachment_rigs: Vec::new(),
            last_animation_seconds: 0.0,
        };
        // Unwrap sole-`value`/binding wrappers before the null test: a
        // wrapped null (`{"value": null}`, `{"user": …, "value": null}`)
        // is still an ABSENT orthogonal projection (perspective), not
        // an explicit ortho spec — the raw null test read the wrapper
        // object as a present projection and selected ortho.
        let perspective = raw.is_some()
            && graph
                .general_raw
                .get("orthogonalprojection")
                .is_none_or(|v| {
                    // Loop `scalar_unwrapped` to a fixed point: sole-value
                    // wrappers strip through `unwrap_value`, multi-key
                    // wrappers through the failure-path `value` member —
                    // nested mixes (`{"value": {"value": null, "x": 1},
                    // "x": 2}`) only reach the null after repeated
                    // unwraps, and a single pass read them as an explicit
                    // ortho spec. A wrapper whose innermost value is NOT
                    // null is a real spec and stays ortho.
                    let mut u = v;
                    loop {
                        let next = crate::scene_assets::scalar_unwrapped(u);
                        if std::ptr::eq(next, u) {
                            break;
                        }
                        u = next;
                    }
                    u.is_null()
                });
        graph.resolve_general(perspective);
        graph.build_nodes(vfs);
        if let Some(raw) = &raw {
            graph.apply_attachments(vfs, raw);
        }
        // Re-resolve AFTER build/attach: the first pass ran with no nodes,
        // so a perspective camera hung off a puppet attachment point (or
        // ruled by a parent alignment) resolved against zero attachments.
        graph.resolve_general(perspective);
        if gif_scene && !perspective && graph.scene.general.orthogonalprojection.auto {
            graph.fit_gif_scene();
        }
        graph.render_bound_keys = collect_render_bound_keys(
            &graph.scene,
            vfs,
            &graph.raw_object_bounds,
            &graph.raw_object_string_bounds,
            &graph.raw_object_sound_bounds,
            &graph.raw_object_copybackground,
        );
        graph.resolve_particle_overrides();
        if let Some(raw) = &raw {
            graph.collect_animations(raw);
        }
        graph.step_animations(0.0);
        Ok(graph)
    }

    /// GIF scenes (`gifscene.json`) are one image laid out in its own pixel space with an
    /// `auto` projection; the scene is the image's extent, scaled to the screen like any scene
    /// (843532366 is a 480x300 image centered at 240,150).
    fn fit_gif_scene(&mut self) {
        // Transform every layer quad's corners by its WORLD matrix
        // (own rotation/scale/alignment plus the ancestor chain):
        // the axis-aligned origin+anchor+half extent under-measured
        // rotated or parent-transformed GIF images (a 45°-rotated
        // square's extent is √2× its side, not its side). Corner
        // math in f64 so huge-but-finite transforms cannot overflow
        // the extent to infinity mid-fold.
        self.recompute_world();
        let (mut extent_x, mut extent_y) = (0.0f64, 0.0f64);
        for (li, l) in self.layers.iter().enumerate() {
            // Effectively-invisible layers are not part of the visible
            // image extent: a hidden oversized layer (own `visible`, or
            // a hidden ancestor's) skewed the fitted projection.
            if !self.effective_visible(li) {
                continue;
            }
            let m = l.world_matrix.to_cols_array();
            let (hw, hh) = (
                l.transform.size.x as f64 * 0.5,
                l.transform.size.y as f64 * 0.5,
            );
            for (cx, cy) in [(-hw, -hh), (hw, -hh), (-hw, hh), (hw, hh)] {
                let x = m[0] as f64 * cx + m[4] as f64 * cy + m[12] as f64;
                let y = m[1] as f64 * cx + m[5] as f64 * cy + m[13] as f64;
                if x.is_finite() {
                    extent_x = extent_x.max(x);
                }
                if y.is_finite() {
                    extent_y = extent_y.max(y);
                }
            }
        }
        if extent_x >= 1.0 && extent_y >= 1.0 {
            let p = &mut self.scene.general.orthogonalprojection;
            p.auto = false;
            p.width = extent_x.clamp(0.0, f32::MAX as f64) as f32;
            p.height = extent_y.clamp(0.0, f32::MAX as f64) as f32;
            self.resolve_general(false);
            self.recompute_world();
        }
    }

    fn resolve_general(&mut self, perspective: bool) {
        let props = &self.user_props;
        let general = &self.scene.general;
        let raw = &self.general_raw;
        let camera_raw = &self.camera_raw;
        let monitor_ok = self.monitor_size.x.is_finite()
            && self.monitor_size.y.is_finite()
            && self.monitor_size.x > 0.0
            && self.monitor_size.y > 0.0;

        self.scene_size = if perspective {
            if monitor_ok {
                self.monitor_size
            } else {
                DEFAULT_SCENE_SIZE
            }
        } else if general.orthogonalprojection.auto && monitor_ok {
            self.monitor_size
        } else {
            let p = &general.orthogonalprojection;
            if p.width.is_finite() && p.height.is_finite() && p.width > 0.0 && p.height > 0.0 {
                Vec2::new(p.width, p.height)
            } else {
                DEFAULT_SCENE_SIZE
            }
        };

        let projection = if perspective {
            let cam = &self.scene.camera;
            // Per-node puppet attachment offsets (`T(attachment) * pivot`
            // in the graph's world matrices), parent alignment included —
            // the same effective translations `recompute_world` applies.
            // No camera objects: skip the per-node attachment/state
            // vectors entirely (they were built on every refresh).
            let asset = if self.camera_objects.is_empty() {
                None
            } else {
                let cam_attachments: Vec<Vec3> = self
                    .nodes
                    .iter()
                    .map(|node| {
                        if !node.has_attachment {
                            return Vec3::ZERO;
                        }
                        let parent_align = node
                            .parent
                            .and_then(|p| self.nodes.get(p))
                            .map(|pn| alignment_offset(&pn.transform.alignment, pn.transform.size))
                            .unwrap_or(Vec2::ZERO);
                        node.attachment + parent_align.extend(0.0)
                    })
                    .collect();
                active_camera_with_attachments_and_current(
                    &self.camera_objects,
                    &self.scene.objects,
                    props,
                    &cam_attachments,
                    &self.camera_node_states(),
                )
            };
            let nearz = raw_number(raw, "nearz", props)
                .filter(|v| *v > 0.0)
                .unwrap_or(DEFAULT_PERSPECTIVE_NEARZ);
            SceneProjection::Perspective {
                fov_degrees: asset
                    .and_then(|a| a.fov_degrees)
                    .filter(|v| *v > 0.0 && *v < 180.0)
                    .or_else(|| raw_number(raw, "fov", props).filter(|v| *v > 0.0 && *v < 180.0))
                    .unwrap_or(DEFAULT_PERSPECTIVE_FOV_DEGREES),
                aspect: self.scene_size.x / self.scene_size.y.max(1.0),
                nearz,
                farz: raw_number(raw, "farz", props)
                    .filter(|v| *v > nearz)
                    .unwrap_or_else(|| farz_fallback(nearz)),
                view_matrix: asset.and_then(|a| a.view_matrix),
                // Live raw resolution first, from the stored raw
                // `camera` subtree (user-bound eye/center/up
                // re-resolve on every `apply_user_properties`, like
                // fov/nearz above); the general subtree is the legacy
                // fallback, then the schema-parsed strings.
                eye: finite_or_vec3(
                    asset.map_or_else(
                        || {
                            raw_string(camera_raw, "eye", props)
                                .or_else(|| raw_string(raw, "eye", props))
                                .map(|s| parse_vec3_or(&s, Vec3::new(0.0, 0.0, 1.0)))
                                .unwrap_or_else(|| {
                                    parse_vec3_or(&cam.eye, Vec3::new(0.0, 0.0, 1.0))
                                })
                        },
                        |a| a.eye,
                    ),
                    Vec3::new(0.0, 0.0, 1.0),
                ),
                center: finite_or_vec3(
                    asset.map_or_else(
                        || {
                            raw_string(camera_raw, "center", props)
                                .or_else(|| raw_string(raw, "center", props))
                                .map(|s| parse_vec3_or(&s, Vec3::ZERO))
                                .unwrap_or_else(|| parse_vec3_or(&cam.center, Vec3::ZERO))
                        },
                        |a| a.center,
                    ),
                    Vec3::ZERO,
                ),
                up: finite_or_vec3(
                    asset.map_or_else(
                        || {
                            raw_string(camera_raw, "up", props)
                                .or_else(|| raw_string(raw, "up", props))
                                .map(|s| parse_vec3_or(&s, Vec3::Y))
                                .unwrap_or_else(|| parse_vec3_or(&cam.up, Vec3::Y))
                        },
                        |a| a.up,
                    ),
                    Vec3::Y,
                ),
            }
        } else {
            SceneProjection::Orthographic {
                width: self.scene_size.x,
                height: self.scene_size.y,
            }
        };

        let shake = raw_bound(raw.get("camerashake"), value_to_bool, props, false);
        let shake_amp = raw_bound(
            raw.get("camerashakeamplitude"),
            value_to_f32,
            props,
            DEFAULT_SHAKE_AMPLITUDE,
        );
        let shake_rough = raw_bound(
            raw.get("camerashakeroughness"),
            value_to_f32,
            props,
            DEFAULT_SHAKE_ROUGHNESS,
        );
        let shake_speed = raw_bound(
            raw.get("camerashakespeed"),
            value_to_f32,
            props,
            DEFAULT_SHAKE_SPEED,
        );
        let zoom = raw_bound(raw.get("zoom"), value_to_f32, props, 1.0);

        let zoom = opt_f32(&zoom, props, 1.0);
        self.camera = CameraRuntime {
            projection,
            zoom: sane_zoom(zoom),
            parallax_enabled: opt_bool(&general.cameraparallax, props, false),
            parallax_amount: sane_signed_param(
                opt_f32(
                    &general.cameraparallaxamount,
                    props,
                    DEFAULT_PARALLAX_AMOUNT,
                ),
                DEFAULT_PARALLAX_AMOUNT,
            ),
            parallax_delay: sane_nonnegative_param(
                opt_f32(&general.cameraparallaxdelay, props, DEFAULT_PARALLAX_DELAY),
                DEFAULT_PARALLAX_DELAY,
            ),
            parallax_mouse_influence: sane_signed_param(
                opt_f32(
                    &general.cameraparallaxmouseinfluence,
                    props,
                    DEFAULT_PARALLAX_MOUSE_INFLUENCE,
                ),
                DEFAULT_PARALLAX_MOUSE_INFLUENCE,
            ),
            shake_enabled: opt_bool(&shake, props, false),
            shake_amplitude: sane_nonnegative_param(
                opt_f32(&shake_amp, props, DEFAULT_SHAKE_AMPLITUDE),
                DEFAULT_SHAKE_AMPLITUDE,
            ),
            shake_roughness: sane_roughness(
                opt_f32(&shake_rough, props, DEFAULT_SHAKE_ROUGHNESS),
                DEFAULT_SHAKE_ROUGHNESS,
            ),
            shake_speed: sane_nonnegative_param(
                opt_f32(&shake_speed, props, DEFAULT_SHAKE_SPEED),
                DEFAULT_SHAKE_SPEED,
            ),
        };
        self.clear_color = finite_or_vec3(
            parse_vec3_or(&resolve_bound_value(&general.clearcolor, props), Vec3::ZERO),
            Vec3::ZERO,
        );
        // `clearEnabled` may be user-bound in the raw general object
        // (the schema strips it to its default): resolve live like the
        // camera shake/parallax bindings above.
        self.clear_enabled = match raw_bound::<bool>(
            raw.get("clearenabled").or_else(|| raw.get("clearEnabled")),
            value_to_bool,
            props,
            general.clearenabled.unwrap_or(true),
        ) {
            Some(bound) => resolve_bound_bool(&bound, props),
            None => general.clearenabled.unwrap_or(true),
        };
        // Raw-resolve bound ambient/skylight colors and write the live
        // values back onto the schema general object (the renderer's
        // light uniforms read them from there; the schema strips
        // bindings to their defaults). Fallbacks are the pristine
        // schema strings captured at load, never a written-back value.
        let ambient = raw_bound::<String>(
            raw.get("ambientcolor"),
            value_to_string,
            props,
            self.general_schema_colors.0.clone().unwrap_or_default(),
        )
        .map(|b| resolve_bound_value(&b, props));
        let skylight = raw_bound::<String>(
            raw.get("skylightcolor"),
            value_to_string,
            props,
            self.general_schema_colors.1.clone().unwrap_or_default(),
        )
        .map(|b| resolve_bound_value(&b, props));
        if let Some(v) = ambient {
            self.scene.general.ambientcolor = Some(v);
        }
        if let Some(v) = skylight {
            self.scene.general.skylightcolor = Some(v);
        }
    }

    /// Re-resolves the camera (and the rest of `general`) from the
    /// current node states: animation tracks and script write-backs move
    /// or show/hide camera ancestors exactly like authored transforms,
    /// so a camera composed before those writes goes stale. The
    /// projection kind is preserved across the re-resolve.
    fn refresh_camera(&mut self) {
        let perspective = self.camera.projection.is_perspective();
        // Preserve zoom: `step_animations` may have just written the
        // animated zoom timeline value into `camera.zoom`, and
        // `resolve_general` would recompute it from the static
        // `general.zoom` binding, clobbering the animation. (The
        // user-property path calls `resolve_general` directly, so a
        // property-bound zoom still re-resolves there.)
        let zoom = self.camera.zoom;
        self.resolve_general(perspective);
        self.camera.zoom = zoom;
    }

    fn warn(&mut self, msg: String) {
        tracing::warn!("{msg}");
        self.warnings.push(msg);
    }

    fn build_nodes(&mut self, vfs: &WeVirtualFileSystem) {
        let objects = self.scene.objects.clone();
        let mut id_to_index = HashMap::new();
        for (i, obj) in objects.iter().enumerate() {
            if let Some(id) = obj.id {
                id_to_index.entry(id).or_insert(i);
            }
        }

        // Parents by id; missing parents become roots.
        let mut parents: Vec<Option<usize>> = Vec::with_capacity(objects.len());
        for (i, obj) in objects.iter().enumerate() {
            let parent = match obj.parent {
                Some(pid) => match id_to_index.get(&pid) {
                    Some(&p) if p != i => Some(p),
                    Some(_) => {
                        self.warn(format!("object {i} ({}) is its own parent", obj.name));
                        None
                    }
                    None => {
                        self.warn(format!(
                            "object {i} ({}) has missing parent id {pid}; treated as root",
                            obj.name
                        ));
                        None
                    }
                },
                None => None,
            };
            parents.push(parent);
        }
        // Break cycles in O(n), replicating the sequential per-node walks
        // exactly: nodes are processed in index order, and rooting node
        // `i` (parent cleared) is visible to later walks — so in a cycle
        // A->B->A only A (processed first) is rooted and B keeps A as its
        // parent. Memoisation: state 1 = walk terminates (acyclic under
        // every later rooting, which only removes edges), state 2 =
        // cyclic (rooted at its own turn; a state-2 node before the
        // current node is already rooted and terminates a walk). A walk
        // that revisits its own stack roots only its start node; stack
        // nodes beyond a cycle-entry at the start stay unresolved (they
        // may become acyclic once the start is rooted), while a walk
        // entering a downstream cycle marks its whole stack cyclic.
        {
            let n = parents.len();
            let mut state = vec![0u8; n]; // 0 unresolved, 1 acyclic, 2 cyclic
            let mut walk_mark = vec![0u32; n];
            let mut walk_pos = vec![0usize; n];
            let mut walk_id: u32 = 0;
            for i in 0..n {
                if state[i] == 1 {
                    continue;
                }
                if state[i] == 2 {
                    let name = objects[i].name.clone();
                    self.warn(format!(
                        "object {i} ({name}) is part of a parent cycle; treated as root"
                    ));
                    parents[i] = None;
                    continue;
                }
                walk_id += 1;
                let mut stack: Vec<usize> = Vec::new();
                walk_mark[i] = walk_id;
                walk_pos[i] = 0;
                stack.push(i);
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
                        let name = objects[i].name.clone();
                        self.warn(format!(
                            "object {i} ({name}) is part of a parent cycle; treated as root"
                        ));
                        parents[i] = None;
                        state[i] = 2;
                        for &node in &stack[1..] {
                            state[node] = 0;
                        }
                    }
                    Some(k) => {
                        // Downstream cycle: root ONLY the first-processed
                        // cycle member (the entry `stack[k]`, where this
                        // walk entered the cycle). Cutting its parent edge
                        // breaks the loop; the other members keep their
                        // edges and now chain into the rooted entry, and
                        // the stack below the entry (whose chains lead
                        // into the cycle) stays parented to it. Warn only
                        // about the rooted member (state 1 from here so
                        // its own turn does not warn again) — the walk
                        // start `i` is not a cycle member.
                        let root = stack[k];
                        let name = objects[root].name.clone();
                        self.warn(format!(
                            "object {root} ({name}) is part of a parent cycle; treated as root"
                        ));
                        parents[root] = None;
                        for &node in &stack {
                            state[node] = 1;
                        }
                    }
                }
            }
        }

        for (i, obj) in objects.iter().enumerate() {
            let loaded = self.load_layer_kind(vfs, obj, i).or_else(|| {
                // A payload-free (or failed-to-load) object with keyframes or scripts
                // still has to be a layer, or neither reaches it / its children. The
                // scripted check must happen here too: `load_layer_kind` returns `None`
                // for a broken image/particle before reaching its own scripted check.
                (self.animated_objects.contains(&i) || object_has_script(obj))
                    .then_some((SceneLayerKind::Group, Vec2::ZERO))
            });
            let fallback_size = loaded.as_ref().map(|l| l.1).unwrap_or(Vec2::ZERO);
            let transform = resolve_transform_with(
                obj,
                &self.user_props,
                fallback_size,
                &EffectiveObjectStrings::for_object(
                    &self.raw_object_string_bounds,
                    i,
                    obj,
                    &self.user_props,
                ),
            );
            let mut node = SceneNode {
                transform: transform.clone(),
                parent: parents[i],
                world: Mat4::IDENTITY,
                layer: None,
                script_visible: None,
                script_driven: false,
                fallback_size,
                attachment: Vec3::ZERO,
                has_attachment: false,
                attachment_name: None,
                attachment_rig: None,
                attachment_binding: None,
            };
            if let Some((kind, _)) = loaded {
                let layer_index = self.layers.len();
                node.layer = Some(layer_index);
                if let SceneLayerKind::Particle { spec, .. } = &kind {
                    self.particles
                        .push((layer_index, ParticleSystemInstance::new(spec.clone())));
                }
                self.layers.push(SceneLayer {
                    object_index: i,
                    id: obj.id,
                    name: obj.name.clone(),
                    kind,
                    visible: true,
                    alpha: 1.0,
                    brightness: 1.0,
                    color: Vec3::ONE,
                    transform,
                    world_matrix: Mat4::IDENTITY,
                    parent_object: parents[i],
                    parallax_depth: {
                        let (pb, _) =
                            build_object_bounds(&self.raw_object_bounds, i, &self.user_props);
                        resolve_parallax_depth(obj, pb.as_ref(), &self.user_props)
                    },
                    color_blend_mode: {
                        let (_, cb) =
                            build_object_bounds(&self.raw_object_bounds, i, &self.user_props);
                        resolve_color_blend_mode(obj, cb.as_ref(), &self.user_props)
                    },
                    effects: obj.effects.clone(),
                    fallback_size,
                    dup_key: None,
                });
            }
            self.nodes.push(node);
        }
        // Dup keys are scoped like `find_layer` — by key alone, across
        // classes: a text layer and an image layer sharing a name collide
        // in `find_layer`'s by-name match and in script slot keys
        // (`<key>/<prop>`), so the later one needs a unique key regardless
        // of class (class-aware *text* lookup is `find_text_layer`'s job).
        // Generated keys are collision-checked against every existing
        // name/key/id and every previously generated dup key (a layer
        // actually named `x#dup2` must not alias a generated dup key).
        let mut taken: HashSet<String> = HashSet::new();
        for l in &self.layers {
            taken.insert(l.key());
            if !l.name.is_empty() {
                taken.insert(l.name.clone());
            }
            if let Some(id) = l.id {
                taken.insert(id.to_string());
            }
        }
        let mut seen: HashSet<String> = HashSet::new();
        for l in &mut self.layers {
            let base = l.key();
            if !seen.insert(base.clone()) {
                let mut candidate = format!("{}#dup{}", base, l.object_index);
                while taken.contains(&candidate) {
                    candidate.push('#');
                }
                taken.insert(candidate.clone());
                seen.insert(candidate.clone());
                l.dup_key = Some(candidate);
            }
        }
        for li in 0..self.layers.len() {
            self.resolve_layer_values(li);
        }
        self.recompute_world();
    }

    /// Places objects that name a parent puppet's attachment point (`"attachment": "head"`)
    /// relative to that point (see [`crate::scene_attachment`]). The bind-pose
    /// point is stored now; the rig (skeleton + attachments) is retained per
    /// node so `refresh_attachment_points` can re-evaluate the point at the
    /// puppet's animated pose every frame instead of only at load.
    fn apply_attachments(&mut self, vfs: &WeVirtualFileSystem, raw: &Value) {
        let Some(objects) = sole_entry_unwrapped(raw)
            .get("objects")
            .and_then(sole_objects_array)
        else {
            return;
        };
        // Collect (node, attachment name, puppet path) first so rig
        // loading can mutate `self.attachment_rigs` freely.
        let mut wanted: Vec<(usize, String, String)> = Vec::new();
        for (i, obj) in objects.iter().enumerate().take(self.nodes.len()) {
            let obj = sole_entry_unwrapped(obj);
            let Some(attachment_value) = obj.get("attachment") else {
                continue;
            };
            let Some(parent) = self.nodes[i].parent else {
                continue;
            };
            let Some(path) = self.nodes[parent]
                .layer
                .and_then(|li| match &self.layers[li].kind {
                    SceneLayerKind::Image {
                        puppet_path: Some(path),
                        ..
                    } => Some(path.clone()),
                    _ => None,
                })
            else {
                continue;
            };
            // Retain the raw binding so a user-bound name
            // re-resolves live in `apply_user_properties` through
            // the rig loaded below (the graph keeps no VFS).
            self.nodes[i].attachment_binding = Some(attachment_value.clone());
            let Some(name) = resolve_attachment_name(attachment_value, &self.user_props) else {
                continue;
            };
            wanted.push((i, name, path));
        }
        let mut rig_by_path: HashMap<String, Option<usize>> = HashMap::new();
        let mut changed = false;
        for (i, name, path) in wanted {
            let rig_idx = *rig_by_path.entry(path.clone()).or_insert_with(|| {
                let loaded = (|| -> Option<PuppetAttachmentRig> {
                    let bytes = vfs.read_bytes(&path).ok()?;
                    let mesh = truongpaper_we_formats::parse_mdl(&bytes, [0.0, 0.0]).ok()?;
                    let skeleton = crate::puppet::parse_mdl_skeleton(&bytes, &mesh).ok()?;
                    Some(PuppetAttachmentRig {
                        skeleton,
                        attachments: crate::scene_attachment::parse_attachments(&bytes),
                    })
                })();
                loaded.map(|rig| {
                    self.attachment_rigs.push(rig);
                    self.attachment_rigs.len() - 1
                })
            });
            let Some(rig_idx) = rig_idx else {
                continue;
            };
            let point = {
                let rig = &self.attachment_rigs[rig_idx];
                crate::scene_attachment::attachment_point(
                    &rig.skeleton.bones,
                    &rig.attachments,
                    &name,
                )
            };
            self.nodes[i].attachment_rig = Some(rig_idx);
            self.nodes[i].attachment_name = Some(name);
            if let Some(point) = point {
                self.nodes[i].attachment = point;
                self.nodes[i].has_attachment = true;
                changed = true;
            }
        }
        if changed {
            self.recompute_world();
        }
    }

    /// Re-evaluates every attached node's point at the parent puppet's
    /// animated bone pose for `seconds` (the same layered clips the
    /// renderer poses with, resolved against current user properties).
    /// Returns whether any stored point moved. Skinning matrices are
    /// cached per (rig, parent puppet) within the call (several objects
    /// may hang off one puppet; duplicate instances of one rig use
    /// their own parent's animation layers).
    /// Re-resolves user-bound attachment names against the current
    /// properties for nodes whose rig loaded at load (the graph
    /// keeps no VFS, so a binding that never resolved at load stays
    /// unresolved): the posed-point refresh that follows
    /// re-evaluates the possibly-new point, and a name change
    /// clears the stored point first so a point that no longer
    /// resolves cannot linger.
    fn re_resolve_attachment_names(&mut self) {
        for i in 0..self.nodes.len() {
            if self.nodes[i].attachment_rig.is_none() {
                continue;
            }
            let Some(binding) = self.nodes[i].attachment_binding.clone() else {
                continue;
            };
            let Some(name) = resolve_attachment_name(&binding, &self.user_props) else {
                continue;
            };
            if self.nodes[i].attachment_name.as_deref() != Some(name.as_str()) {
                self.nodes[i].attachment_name = Some(name);
                self.nodes[i].attachment = Vec3::ZERO;
                self.nodes[i].has_attachment = false;
            }
        }
    }

    fn refresh_attachment_points(&mut self, seconds: f32) -> bool {
        if self.attachment_rigs.is_empty() {
            return false;
        }
        let seconds = if seconds.is_finite() {
            seconds
        } else {
            self.last_animation_seconds
        };
        // Keyed by (rig, parent node): duplicate puppet instances share
        // the rig file but carry different animation layers on their
        // parent objects, so keying by rig alone served the first
        // instance's clips to every later instance.
        let mut skin_by_key: HashMap<(usize, usize), Vec<Mat4>> = HashMap::new();
        let mut changed = false;
        for i in 0..self.nodes.len() {
            let (Some(rig_idx), Some(name)) = (
                self.nodes[i].attachment_rig,
                self.nodes[i].attachment_name.clone(),
            ) else {
                continue;
            };
            let Some(parent) = self.nodes[i].parent else {
                continue;
            };
            if !skin_by_key.contains_key(&(rig_idx, parent)) {
                let rig = &self.attachment_rigs[rig_idx];
                let configured = self
                    .scene
                    .objects
                    .get(parent)
                    .map(|o| o.animation_layers.as_slice())
                    .unwrap_or(&[]);
                let mut clips: Vec<crate::puppet::PuppetLayer> = configured
                    .iter()
                    .filter(|clip| resolve_bound_bool(&clip.visible, &self.user_props))
                    .map(|clip| crate::puppet::PuppetLayer {
                        animation: clip.animation,
                        blend: resolve_bound_value(&clip.blend, &self.user_props),
                        rate: resolve_bound_value(&clip.rate, &self.user_props),
                        additive: clip.additive,
                    })
                    .collect();
                if configured.is_empty() {
                    if let Some(clip) = rig.skeleton.animations.first() {
                        clips.push(crate::puppet::PuppetLayer {
                            animation: clip.id,
                            blend: 1.0,
                            rate: 1.0,
                            additive: false,
                        });
                    }
                }
                let skin = crate::puppet::layered_bone_matrices(&rig.skeleton, &clips, seconds);
                skin_by_key.insert((rig_idx, parent), skin);
            }
            let point = {
                let rig = &self.attachment_rigs[rig_idx];
                crate::scene_attachment::attachment_point_posed(
                    &rig.skeleton.bones,
                    &rig.attachments,
                    &name,
                    &skin_by_key[&(rig_idx, parent)],
                )
            };
            if let Some(point) = point {
                if point != self.nodes[i].attachment || !self.nodes[i].has_attachment {
                    self.nodes[i].attachment = point;
                    self.nodes[i].has_attachment = true;
                    changed = true;
                }
            }
        }
        changed
    }

    fn load_layer_kind(
        &mut self,
        vfs: &WeVirtualFileSystem,
        obj: &SceneObject,
        object_index: usize,
    ) -> Option<LoadedKind> {
        let label = if obj.name.is_empty() {
            obj.id.map(|i| i.to_string()).unwrap_or_default()
        } else {
            obj.name.clone()
        };
        // Empty/whitespace (and the `"None"` placeholder) image is the
        // editor's no-image spelling, not a path: fall through to the
        // particle/text/sound payloads on the same object instead of
        // failing the model read and skipping the whole object.
        if let Some(model_path) = obj
            .image
            .as_deref()
            .filter(|p| !p.trim().is_empty() && p.trim() != "None")
        {
            // Trimmed once here: an untrimmed `" models/x "` missed
            // the VFS lookup (and keyed `solid_as_image` differently).
            let model_path = model_path.trim();
            return match self.load_model_kind(vfs, model_path) {
                // A solid layer with effects runs them on a white image (tinted by `color`,
                // like any image layer): 3122339805's audio bars are an effect on a solid.
                Ok((SceneLayerKind::Solid { .. }, size)) if !obj.effects.is_empty() => {
                    Some((solid_as_image(model_path), size))
                }
                Ok(k) => Some(k),
                Err(e) => {
                    self.warn(format!("layer '{label}' skipped: {e}"));
                    self.diagnostics
                        .push(format!("Layer '{label}' skipped: asset missing or invalid"));
                    None
                }
            };
        }
        if let Some(mdl) = obj
            .model
            .as_deref()
            .filter(|m| m.trim().to_ascii_lowercase().ends_with(".mdl"))
        {
            return Some((
                SceneLayerKind::Model {
                    mdl_path: mdl.trim().to_string(),
                },
                Vec2::ZERO,
            ));
        }
        // `"None"`/empty is the editor's no-particle placeholder, not a
        // path: reading a file named `None` fails and the early return
        // kept a text/sound payload on the same object from ever
        // becoming a layer. Treat it as absent and fall through.
        if let Some(path) = obj
            .particle
            .as_deref()
            .filter(|p| !p.trim().is_empty() && p.trim() != "None")
        {
            // Trimmed once here: the trimmed spelling is the VFS key
            // and the path recorded on the layer kind.
            let path = path.trim();
            let spec = vfs
                .read_string(path)
                .map_err(|e| format!("cannot read particle {path}: {e}"))
                .and_then(|s| {
                    ParticleFile::from_json_str(&s)
                        .map_err(|e| format!("invalid particle {path}: {e}"))
                });
            return match spec {
                Ok(mut spec) => {
                    spec.resolve_children(&|p| vfs.read_string(p).ok());
                    Some((
                        SceneLayerKind::Particle {
                            path: path.to_string(),
                            spec,
                        },
                        Vec2::ZERO,
                    ))
                }
                Err(e) => {
                    self.warn(format!("layer '{label}' skipped: {e}"));
                    self.diagnostics
                        .push(format!("Layer '{label}' skipped: asset missing or invalid"));
                    None
                }
            };
        }
        // An empty sound array (or one holding only empty/whitespace/
        // `"None"` placeholders) is no payload: it must not create a
        // sound layer (or block a text payload behind it).
        if let Some(paths) = obj.sound.as_ref().filter(|p| {
            p.iter().any(|s| {
                let s = s.trim();
                !s.is_empty() && s != "None"
            })
        }) {
            let fb = self.sound_fallback(object_index);
            let (mode_bound, min_bound, max_bound) = build_object_sound_bounds(
                &self.raw_object_sound_bounds,
                object_index,
                &fb,
                &self.user_props,
            );
            return Some((
                SceneLayerKind::Sound {
                    // Trimmed entries: a padded `" a.ogg "` missed the
                    // VFS lookup downstream.
                    paths: paths.iter().map(|s| s.trim().to_string()).collect(),
                    playbackmode: resolve_sound_playback(
                        &fb.0,
                        mode_bound.as_ref(),
                        &self.user_props,
                    ),
                    volume: opt_f32(&obj.volume, &self.user_props, 1.0),
                    mintime: resolve_sound_time(min_bound.as_ref(), fb.1, &self.user_props),
                    maxtime: resolve_sound_time(max_bound.as_ref(), fb.2, &self.user_props),
                },
                Vec2::ZERO,
            ));
        }
        if let Some(text) = &obj.text {
            return Some((
                SceneLayerKind::Text {
                    text: resolve_bound_value(text, &self.user_props),
                    style: text_style_with(
                        obj,
                        &self.user_props,
                        &EffectiveObjectStrings::for_object(
                            &self.raw_object_string_bounds,
                            object_index,
                            obj,
                            &self.user_props,
                        ),
                    ),
                },
                Vec2::ZERO,
            ));
        }
        if object_has_script(obj) {
            return Some((SceneLayerKind::Group, Vec2::ZERO));
        }
        tracing::debug!("object '{label}' has no drawable payload; kept as a transform node");
        None
    }

    fn load_model_kind(
        &self,
        vfs: &WeVirtualFileSystem,
        model_path: &str,
    ) -> Result<LoadedKind, String> {
        let norm = normalize_path(model_path);
        let is_solid_model = norm == SOLID_MODEL_PATH || norm == SOLID_DEPTHTEST_MODEL_PATH;
        // Segment-suffix like the solid/composition classification
        // below: a prefixed stock path (`assets/models/util/
        // solidlayer.json`) classified solid but errored on a missing
        // file instead of taking the default-model stand-in.
        let stock_utility = is_solid_model
            || path_ends_with_segment(&norm, SOLID_MODEL_PATH)
            || path_ends_with_segment(&norm, SOLID_DEPTHTEST_MODEL_PATH)
            || COMPOSITION_MODEL_PATHS
                .iter()
                .any(|p| path_ends_with_segment(&norm, p));
        let model = match vfs.read_string(model_path) {
            Ok(text) => ModelJsonFile::from_json_str(&text)
                .map_err(|e| format!("invalid model {model_path}: {e}"))?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound && stock_utility => {
                ModelJsonFile::default()
            }
            Err(e) => return Err(format!("cannot read model {model_path}: {e}")),
        };
        let model_size = match (model.width, model.height) {
            (Some(w), Some(h)) if w > 0 && h > 0 => Some(Vec2::new(w as f32, h as f32)),
            _ => None,
        };

        if model.solidlayer == Some(true)
            || is_solid_model
            || path_ends_with_segment(&norm, SOLID_MODEL_PATH)
            || path_ends_with_segment(&norm, SOLID_DEPTHTEST_MODEL_PATH)
        {
            return Ok((
                SceneLayerKind::Solid { color: Vec3::ONE },
                model_size.unwrap_or(self.scene_size),
            ));
        }

        // Composition classification BEFORE the material read: a
        // composition (passthrough/fullscreen/util) layer's identity
        // does not depend on its material file, so a missing/invalid
        // material must not error the whole layer away — it loads as
        // a composition with no material instead. Image layers keep
        // the hard error (their material carries the base texture).
        let is_composition = model.passthrough == Some(true)
            || model.fullscreen == Some(true)
            || COMPOSITION_MODEL_PATHS
                .iter()
                .any(|p| path_ends_with_segment(&norm, p));
        let material = if model.material.trim().is_empty() {
            None
        } else if is_composition {
            match vfs
                .read_string(&model.material)
                .map_err(|e| format!("cannot read material {}: {e}", model.material))
                .and_then(|mtext| {
                    MaterialFile::from_json_str(&mtext)
                        .map_err(|e| format!("invalid material {}: {e}", model.material))
                }) {
                Ok(m) => Some(m),
                Err(e) => {
                    tracing::warn!("composition model material unavailable: {e}");
                    None
                }
            }
        } else {
            let mtext = vfs
                .read_string(&model.material)
                .map_err(|e| format!("cannot read material {}: {e}", model.material))?;
            Some(
                MaterialFile::from_json_str(&mtext)
                    .map_err(|e| format!("invalid material {}: {e}", model.material))?,
            )
        };
        if is_composition {
            return Ok((
                SceneLayerKind::Composition {
                    model_path: model_path.to_string(),
                    model,
                    material,
                },
                model_size.unwrap_or(self.scene_size),
            ));
        }

        let texture_paths: Vec<Option<String>> = material
            .as_ref()
            .and_then(|m| m.passes.first())
            .map(|p| {
                p.textures
                    .iter()
                    .map(|t| {
                        // Slots are trimmed (empty-after-trim is no
                        // texture, position preserved): a padded slot
                        // (`" _rt_FullFrameBuffer "`, `" bg "`) otherwise
                        // missed the `_rt_` prefix test and became a
                        // bogus `materials/_rt_*.tex` asset path.
                        t.as_deref()
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .map(|name| {
                                if name.starts_with("_rt_") {
                                    name.to_string()
                                } else {
                                    material_texture_path(name)
                                }
                            })
                    })
                    .collect()
            })
            .unwrap_or_default();

        let base_tex = texture_paths
            .first()
            .cloned()
            .flatten()
            .filter(|p| !p.starts_with("_rt_"));
        let mut size = model_size;
        // The base texture bytes are only consulted for the fallback
        // size: when the model declares width/height the whole-file
        // read (repeated for every layer using this model) is skipped.
        // The declared-size path still probes existence (open-only, no
        // payload copy): a missing/unreadable base texture errors the
        // layer (skipped with warning upstream) instead of falling
        // through to a white placeholder phantom quad, matching the
        // size-less branch below.
        if size.is_some() {
            if let Some(tex_path) = &base_tex {
                if !vfs.exists(tex_path) {
                    return Err(format!("cannot read texture {tex_path}: file not found"));
                }
            }
        }
        if size.is_none() {
            if let Some(tex_path) = &base_tex {
                let bytes = vfs
                    .read_bytes(tex_path)
                    .map_err(|e| format!("cannot read texture {tex_path}: {e}"))?;
                match parse_tex(&bytes) {
                    Ok(tex) if tex.header.image_width > 0 && tex.header.image_height > 0 => {
                        size = Some(Vec2::new(
                            tex.header.image_width as f32,
                            tex.header.image_height as f32,
                        ));
                    }
                    Ok(_) => {}
                    Err(e) => tracing::warn!("cannot parse texture header {tex_path}: {e}"),
                }
            }
        }

        let puppet_path = model.puppet.clone();
        Ok((
            SceneLayerKind::Image {
                model_path: model_path.to_string(),
                model,
                material,
                texture_paths,
                puppet_path,
            },
            size.unwrap_or(self.scene_size),
        ))
    }

    /// Pristine schema sound values for `i` (the unmodified fallback the
    /// live resolutions read; see `sound_schema_values`).
    fn sound_fallback(&self, i: usize) -> (Option<String>, Option<f32>, Option<f32>) {
        self.sound_schema_values.get(i).cloned().unwrap_or_default()
    }

    /// Re-resolves visible/alpha/brightness/color (and kind-specific bound values) for a layer.
    fn resolve_layer_values(&mut self, li: usize) {
        let props = &self.user_props;
        // Bound parallax/blend modes resolve before the mutable layer
        // borrow (they read the object + raw bounds, both immutable).
        let object_index = self.layers[li].object_index;
        let (parallax_depth, color_blend_mode, object_strings, sound_values, copy_bg) = {
            let obj = &self.scene.objects[object_index];
            let fb = self.sound_fallback(object_index);
            let (pb, cb) = build_object_bounds(&self.raw_object_bounds, object_index, props);
            let (mode_b, min_b, max_b) =
                build_object_sound_bounds(&self.raw_object_sound_bounds, object_index, &fb, props);
            // Live `copybackground`: raw-bound forms resolve against the
            // pristine schema fallback (never a written-back value).
            let copy_bg = self.raw_object_copybackground.get(&object_index).and_then(
                |(raw_val, pristine)| {
                    raw_bound::<bool>(
                        Some(raw_val),
                        value_to_bool,
                        props,
                        pristine.unwrap_or(true),
                    )
                    .map(|b| resolve_bound_bool(&b, props))
                },
            );
            (
                resolve_parallax_depth(obj, pb.as_ref(), props),
                resolve_color_blend_mode(obj, cb.as_ref(), props),
                EffectiveObjectStrings::for_object(
                    &self.raw_object_string_bounds,
                    object_index,
                    obj,
                    props,
                ),
                (
                    resolve_sound_playback(&fb.0, mode_b.as_ref(), props),
                    resolve_sound_time(min_b.as_ref(), fb.1, props),
                    resolve_sound_time(max_b.as_ref(), fb.2, props),
                ),
                copy_bg,
            )
        };
        let layer = &mut self.layers[li];
        let obj = &self.scene.objects[layer.object_index];
        layer.parallax_depth = parallax_depth;
        layer.color_blend_mode = color_blend_mode;
        layer.visible = resolve_bound_bool(&obj.visible, props);
        layer.alpha = finite_or(resolve_bound_value(&obj.alpha, props), 1.0);
        layer.brightness = finite_or(resolve_bound_value(&obj.brightness, props), 1.0);
        layer.color = finite_or_vec3(
            parse_vec3_or(&resolve_bound_value(&obj.color, props), Vec3::ONE),
            Vec3::ONE,
        );
        match &mut layer.kind {
            SceneLayerKind::Solid { color } => *color = layer.color,
            SceneLayerKind::Sound {
                playbackmode,
                volume,
                mintime,
                maxtime,
                ..
            } => {
                *playbackmode = sound_values.0.clone();
                *volume = opt_f32(&obj.volume, props, 1.0);
                *mintime = sound_values.1;
                *maxtime = sound_values.2;
            }
            SceneLayerKind::Text { text, style } => {
                if let Some(t) = &obj.text {
                    *text = resolve_bound_value(t, props);
                }
                *style = text_style_with(obj, props, &object_strings);
            }
            _ => {}
        }
        // Write the live-resolved sound fields back onto the schema
        // object: audio planning clones `scene.objects` and reads
        // `playbackmode`/`mintime`/`maxtime` from the clone, so the
        // resolved (possibly user-bound) values must live there, not
        // only on the layer. Resolution fallbacks read the pristine
        // `sound_fallback` copies, so this never feeds back.
        if matches!(self.layers[li].kind, SceneLayerKind::Sound { .. }) {
            let obj = &mut self.scene.objects[object_index];
            obj.playbackmode = Some(sound_values.0.clone());
            obj.mintime = Some(sound_values.1);
            obj.maxtime = Some(sound_values.2);
        }
        // Same write-back for `copybackground` (composition planning
        // reads the schema object's value).
        if let Some(v) = copy_bg {
            self.scene.objects[object_index].copybackground = Some(v);
        }
    }

    /// Collects every keyframe animation on a layer property and on `general.zoom`.
    fn collect_animations(&mut self, raw: &Value) {
        self.zoom_timeline = sole_entry_unwrapped(raw)
            .get("general")
            .map(sole_entry_unwrapped)
            .and_then(|g| g.get("zoom"))
            .and_then(|z| sole_entry_unwrapped(z).get("animation"))
            .and_then(Timeline::parse);
        let Some(objects) = sole_entry_unwrapped(raw)
            .get("objects")
            .and_then(sole_objects_array)
        else {
            return;
        };
        for (li, layer) in self.layers.iter().enumerate() {
            let Some(obj) = objects.get(layer.object_index) else {
                continue;
            };
            let obj = sole_entry_unwrapped(obj);
            for prop in ScriptProperty::ALL {
                // `visible` keyframes are collected too (applied as
                // 0/1 by `apply_property_value`); only `text` has no
                // numeric timeline form.
                if matches!(prop, ScriptProperty::Text) {
                    continue;
                }
                if let Some(tl) = obj
                    .get(prop.as_str())
                    .and_then(|v| sole_entry_unwrapped(v).get("animation"))
                    .and_then(Timeline::parse)
                {
                    self.animations.push((li, prop, tl));
                }
            }
        }
    }

    /// Whether any property is keyframe-animated.
    pub fn has_animations(&self) -> bool {
        !self.animations.is_empty() || self.zoom_timeline.is_some()
    }

    /// The bound base value a relative timeline's keys are offsets from, resolved from the
    /// scene object (not the layer, whose fields the previous frame's animation overwrote).
    fn animation_base(&self, li: usize, prop: ScriptProperty) -> Vec<f32> {
        let Some(layer) = self.layers.get(li) else {
            return Vec::new();
        };
        let Some(obj) = self.scene.objects.get(layer.object_index) else {
            return Vec::new();
        };
        let props = &self.user_props;
        let object_strings = EffectiveObjectStrings::for_object(
            &self.raw_object_string_bounds,
            layer.object_index,
            obj,
            props,
        );
        match prop {
            ScriptProperty::Origin => {
                resolve_transform_with(obj, props, layer.fallback_size, &object_strings)
                    .origin
                    .to_array()
                    .to_vec()
            }
            ScriptProperty::Scale => {
                resolve_transform_with(obj, props, layer.fallback_size, &object_strings)
                    .scale
                    .to_array()
                    .to_vec()
            }
            ScriptProperty::Angles => {
                resolve_transform_with(obj, props, layer.fallback_size, &object_strings)
                    .angles
                    .to_array()
                    .to_vec()
            }
            ScriptProperty::Size => {
                resolve_transform_with(obj, props, layer.fallback_size, &object_strings)
                    .size
                    .to_array()
                    .to_vec()
            }
            ScriptProperty::Color => {
                parse_vec3_or(&resolve_bound_value(&obj.color, props), Vec3::ONE)
                    .to_array()
                    .to_vec()
            }
            ScriptProperty::Alpha => {
                vec![finite_or(resolve_bound_value(&obj.alpha, props), 1.0)]
            }
            ScriptProperty::Brightness => {
                vec![finite_or(resolve_bound_value(&obj.brightness, props), 1.0)]
            }
            ScriptProperty::Visible | ScriptProperty::Text => Vec::new(),
        }
    }

    /// Applies every keyframe animation at `seconds` after the scene started.
    pub fn step_animations(&mut self, seconds: f32) {
        if let Some(tl) = &self.zoom_timeline {
            // Zoom is a scalar holder: `relative` does not apply (WE only offsets
            // vector/string holders), so no base is passed.
            if let Some(z) = tl
                .sample(seconds)
                .first()
                .copied()
                .filter(|z| *z > 0.0 && z.is_finite())
            {
                self.camera.zoom = sane_zoom(z);
            }
        }
        // Puppet attachment points follow the animated bone pose:
        // re-evaluate them at this frame's pose (even when no keyframe
        // timeline exists — the puppet clips run on scene time).
        if seconds.is_finite() {
            self.last_animation_seconds = seconds;
        }
        let attachment_changed = self.refresh_attachment_points(seconds);
        if self.animations.is_empty() {
            if attachment_changed {
                self.recompute_world();
                self.refresh_camera();
            }
            return;
        }
        let mut transform_changed = false;
        let mut visibility_changed = false;
        let anims = std::mem::take(&mut self.animations);
        for (li, prop, tl) in &anims {
            // Scalar holders (alpha/brightness) ignore `relative` bases; only
            // vector holders (origin/scale/angles/size/color) offset from base.
            let base = match prop {
                ScriptProperty::Alpha | ScriptProperty::Brightness => Vec::new(),
                _ => self.animation_base(*li, *prop),
            };
            let comps = tl.sample_with_base(seconds, &base);
            let value = comps
                .iter()
                .map(|c| c.to_string())
                .collect::<Vec<_>>()
                .join(" ");
            let (ok, moved) = self.apply_property_value(*li, *prop, &value);
            transform_changed |= ok && moved;
            visibility_changed |= ok && *prop == ScriptProperty::Visible;
        }
        self.animations = anims;
        if transform_changed || attachment_changed {
            self.recompute_world();
        }
        // Animated transforms/visibility on a camera ancestor move the
        // composed camera exactly like authored ones: re-resolve it
        // from the post-animation node states. A moved attachment point
        // (e.g. a camera hung off a puppet bone) moves it too.
        if transform_changed || visibility_changed || attachment_changed {
            self.refresh_camera();
        }
    }

    /// Copies layer transforms into the nodes and recomputes every world matrix.
    fn recompute_world(&mut self) {
        for node_index in 0..self.nodes.len() {
            if let Some(li) = self.nodes[node_index].layer {
                self.nodes[node_index].transform = self.layers[li].transform.clone();
            }
        }
        let locals: Vec<Mat4> = self
            .nodes
            .iter()
            .map(|n| layer_model_matrix(&n.transform))
            .collect();
        let pivots: Vec<Mat4> = self
            .nodes
            .iter()
            .map(|n| layer_pivot_matrix(&n.transform))
            .collect();
        // O(n) prefix products instead of an ancestor walk (and a Vec) per node:
        // `prefix[n]` is the chain root..=n with every node contributing its pivot
        // (ancestors contribute their pivot, without the alignment anchor), and node
        // `i`'s world is its parent's prefix times its own anchored local matrix.
        let n = self.nodes.len();
        let mut prefix = vec![Mat4::IDENTITY; n];
        let mut done = vec![false; n];
        // 0 = unseen, 1 = on the current walk's stack, 2 = done (cycle guard in O(1)).
        let mut state = vec![0u8; n];
        let contrib = |nodes: &[SceneNode], idx: usize, own: Mat4| {
            if !nodes[idx].has_attachment {
                own
            } else {
                // The attachment point lives in the parent puppet's mesh
                // (layer-local) space, whose origin sits at the parent's
                // alignment offset in pivot space: the effective
                // translation is `attachment + parent alignment`, computed
                // from the parent's *current* transform each recompute (a
                // script-driven size/alignment change moves it too).
                let parent_align = nodes[idx]
                    .parent
                    .and_then(|p| nodes.get(p))
                    .map(|pn| alignment_offset(&pn.transform.alignment, pn.transform.size))
                    .unwrap_or(Vec2::ZERO);
                let att = nodes[idx].attachment + parent_align.extend(0.0);
                mat4_mul_sane(Mat4::from_translation(att), own)
            }
        };
        for i in 0..n {
            if done[i] {
                continue;
            }
            // Walk up to a finished ancestor (or a root/cycle), then unwind.
            let mut stack: Vec<usize> = Vec::new();
            let mut cur = i;
            let mut acc = Mat4::IDENTITY;
            loop {
                if done[cur] {
                    acc = prefix[cur];
                    break;
                }
                if state[cur] == 1 {
                    break;
                }
                state[cur] = 1;
                stack.push(cur);
                match self.nodes[cur].parent {
                    Some(p) if p < n => cur = p,
                    _ => break,
                }
            }
            while let Some(node) = stack.pop() {
                acc = mat4_mul_sane(acc, contrib(&self.nodes, node, pivots[node]));
                prefix[node] = acc;
                done[node] = true;
                state[node] = 2;
            }
        }
        let worlds: Vec<Mat4> = self
            .nodes
            .iter()
            .enumerate()
            .map(|(i, node)| {
                let parent_prefix = match node.parent {
                    Some(p) if p < n && done[p] => prefix[p],
                    _ => Mat4::IDENTITY,
                };
                mat4_mul_sane(parent_prefix, contrib(&self.nodes, i, locals[i]))
            })
            .collect();
        for (node, world) in self.nodes.iter_mut().zip(worlds) {
            node.world = world;
        }
        for node in &self.nodes {
            if let Some(li) = node.layer {
                self.layers[li].world_matrix = node.world;
            }
        }
    }

    /// World matrix of any `scene.objects` entry (including transform-only parent nodes).
    pub fn object_world_matrix(&self, object_index: usize) -> Option<Mat4> {
        self.nodes.get(object_index).map(|n| n.world)
    }

    /// Whether layer `li` is drawn: its own `visible` and that of every ancestor object (a
    /// hidden parent hides its children, as in Wallpaper Engine; 3299228616 hides per-language
    /// copies of the whole scene through their parent). Transform-only ancestors use their
    /// resolved `visible` binding.
    pub fn effective_visible(&self, li: usize) -> bool {
        let Some(layer) = self.layers.get(li) else {
            return false;
        };
        if !layer.visible {
            return false;
        }
        let mut cur = layer.parent_object;
        let mut hops = 0;
        while let Some(obj) = cur {
            hops += 1;
            if hops > self.nodes.len() {
                break;
            }
            let Some(node) = self.nodes.get(obj) else {
                break;
            };
            let visible = match node.layer {
                Some(pl) => self.layers[pl].visible,
                // Pseudo-layer (no SceneLayer): a script-written visibility
                // (`apply_layer_state`) propagates to descendants here.
                None => node.script_visible.unwrap_or_else(|| {
                    self.scene
                        .objects
                        .get(obj)
                        .is_none_or(|o| resolve_bound_bool(&o.visible, &self.user_props))
                }),
            };
            if !visible {
                return false;
            }
            cur = node.parent;
        }
        true
    }

    /// Whether this layer's tint (alpha/color/brightness) can be rewritten
    /// after load by an animation track or by any script in the scene:
    /// keyframe animations and script layer-state write-backs change the
    /// resolved layer values per frame without carrying a script/user
    /// binding on the tint property itself, so the renderer's direct-draw
    /// eligibility must treat those layers as tint-driven (FBO path).
    /// Scripts read/write *other* layers by name (`getLayer(...)`
    /// cross-writes), so a script on any object — not only this layer's
    /// own — conservatively counts.
    pub fn layer_tint_may_change(&self, layer_index: usize) -> bool {
        if self.animations.iter().any(|(li, prop, _)| {
            *li == layer_index
                && matches!(
                    prop,
                    ScriptProperty::Alpha | ScriptProperty::Color | ScriptProperty::Brightness
                )
        }) {
            return true;
        }
        self.any_object_has_script
    }

    /// Current per-object local TRS + own visibility from the live nodes
    /// (script- and animation-written transforms included), aligned with
    /// `scene.objects` by index. The camera composition reads these so a
    /// scripted/animated ancestor moves the camera exactly as it moves
    /// every other descendant.
    pub fn camera_node_states(&self) -> Vec<Option<(Vec3, Vec3, Vec3, bool)>> {
        self.nodes
            .iter()
            .enumerate()
            .map(|(obj_idx, node)| {
                let visible = match node.layer {
                    Some(pl) => self.layers.get(pl).is_some_and(|l| l.visible),
                    None => node.script_visible.unwrap_or_else(|| {
                        self.scene
                            .objects
                            .get(obj_idx)
                            .is_none_or(|o| resolve_bound_bool(&o.visible, &self.user_props))
                    }),
                };
                Some((
                    node.transform.origin,
                    node.transform.angles,
                    node.transform.scale,
                    visible,
                ))
            })
            .collect()
    }

    /// Resolved parent (`scene.objects` index) of any `scene.objects` entry.
    pub fn object_parent(&self, object_index: usize) -> Option<usize> {
        self.nodes.get(object_index).and_then(|n| n.parent)
    }

    /// Name and local transform of any `scene.objects` entry (including transform-only groups).
    pub fn object_node(&self, object_index: usize) -> Option<(&str, &LayerTransform)> {
        let obj = self.scene.objects.get(object_index)?;
        let node = self.nodes.get(object_index)?;
        Some((obj.name.as_str(), &node.transform))
    }

    /// Index of the layer `key` addresses: the exact `key()` owner wins
    /// per slot, then a name match, then an id-string match. Script slots
    /// are generated from `key()`, so a name-first scan handed a dup-key
    /// query (or a key that collides with another layer's name, e.g. an
    /// unnamed layer whose key is its id string) to the wrong layer.
    pub fn find_layer(&self, key: &str) -> Option<usize> {
        self.layers
            .iter()
            .position(|l| l.key_matches(key))
            .or_else(|| self.layers.iter().position(|l| l.name == key))
            .or_else(|| {
                self.layers
                    .iter()
                    .position(|l| l.id.is_some_and(|i| decimal_eq(key, i as i128)))
            })
    }

    /// Layer index a `text` script targets: the first text layer called `key`. Wallpapers often
    /// reuse one name for a picture and its clock (scene 2187171045), so a plain name lookup
    /// would hand the clock string to the picture.
    pub fn find_text_layer(&self, key: &str) -> Option<usize> {
        self.layers
            .iter()
            .position(|l| matches!(l.kind, SceneLayerKind::Text { .. }) && l.key_matches(key))
            // Class-aware by name too: a text layer sharing its name with an
            // earlier non-text layer carries a cross-class dup key, so the
            // plain name no longer equals its `key()` — a plain
            // `find_layer(name)` would hand the text to the picture.
            .or_else(|| {
                self.layers
                    .iter()
                    .position(|l| matches!(l.kind, SceneLayerKind::Text { .. }) && l.name == key)
            })
            // Id match, text layers only: the old `find_layer` fallback
            // handed the clock string to a non-text layer sharing the
            // key/id with the text one, defeating the kind filter above.
            .or_else(|| {
                self.layers.iter().position(|l| {
                    matches!(l.kind, SceneLayerKind::Text { .. })
                        && l.id.is_some_and(|i| decimal_eq(key, i as i128))
                })
            })
    }

    /// View-projection for an eye offset in scene units.
    pub fn view_projection(&self, eye_offset: Vec2) -> Mat4 {
        let eye_offset = finite_or_vec2(eye_offset, Vec2::ZERO);
        match self.camera.projection {
            SceneProjection::Orthographic { width, height } => {
                let (width, height) = sane_ortho_size(width, height);
                let center = Vec3::new(width * 0.5, height * 0.5, 0.0);
                let zoom = sane_zoom(self.camera.zoom);
                // Sanitised products: a huge scene size times the clamped zoom
                // overflowed this chain in f32 before.
                mat4_mul_sane(
                    mat4_mul_sane(
                        mat4_mul_sane(
                            mat4_mul_sane(
                                scene_orthographic_projection(width, height),
                                Mat4::from_translation(center),
                            ),
                            Mat4::from_scale(Vec3::new(zoom, zoom, 1.0)),
                        ),
                        Mat4::from_translation(-center),
                    ),
                    Mat4::from_translation(Vec3::new(-eye_offset.x, -eye_offset.y, 0.0)),
                )
            }
            SceneProjection::Perspective {
                fov_degrees,
                aspect,
                nearz,
                farz,
                eye,
                center,
                up,
                view_matrix,
            } => {
                let off = Vec3::new(eye_offset.x, eye_offset.y, 0.0);
                // Mirrored camera: the stored inverse world matrix is the
                // view; the parallax eye offset shifts the world eye, so
                // it composes on the world side (`vm * T(-off)`).
                if let Some(vm) = view_matrix.filter(|m| view_matrix_sane(m)) {
                    let (fov_degrees, aspect, nearz, farz, ..) = sane_perspective_params(
                        fov_degrees,
                        aspect,
                        nearz,
                        farz,
                        eye,
                        center,
                        up,
                        None,
                    );
                    return mat4_mul_sane(
                        Mat4::perspective_rh(fov_degrees.to_radians(), aspect, nearz, farz),
                        mat4_mul_sane(vm, Mat4::from_translation(-off)),
                    );
                }
                // Eye/center + offset in f64 (clamped), *then* sanitised: adding
                // in f32 first overflowed a huge eye to infinity before the
                // sanitiser ever saw it. The shifted eye goes back through
                // f32 (its own magnitude is representable), but the view
                // direction travels as the f64 delta's normalised direction:
                // a shifted center cast through f32 at a huge eye magnitude
                // collapses `center - eye` to zero and loses the direction.
                let (eye64, delta64) = shifted_eye_center_f64(eye, center, off);
                let forward_dir = normalized_delta_f64(delta64);
                let shifted_eye = Vec3::new(eye64[0] as f32, eye64[1] as f32, eye64[2] as f32);
                let (fov_degrees, aspect, nearz, farz, eye, center, up) = sane_perspective_params(
                    fov_degrees,
                    aspect,
                    nearz,
                    farz,
                    shifted_eye,
                    shifted_eye,
                    up,
                    forward_dir,
                );
                mat4_mul_sane(
                    Mat4::perspective_rh(fov_degrees.to_radians(), aspect, nearz, farz),
                    look_at_rh_sane_dir(eye, center, up, forward_dir),
                )
            }
        }
    }

    /// Capture/view matrix alone for an eye offset: the projection-free part
    /// of [`Self::view_projection`] (same sanitisation and shifted-eye maths,
    /// minus the projection multiply). Model cull flipping keys to
    /// model × capture determinants, which must exclude the projection —
    /// its upper-3×3 determinant sign (the RH z-flip) says nothing about
    /// framebuffer winding.
    pub fn view_matrix(&self, eye_offset: Vec2) -> Mat4 {
        let eye_offset = finite_or_vec2(eye_offset, Vec2::ZERO);
        match self.camera.projection {
            SceneProjection::Orthographic { width, height } => {
                let (width, height) = sane_ortho_size(width, height);
                let center = Vec3::new(width * 0.5, height * 0.5, 0.0);
                let zoom = sane_zoom(self.camera.zoom);
                mat4_mul_sane(
                    mat4_mul_sane(
                        mat4_mul_sane(
                            Mat4::from_translation(center),
                            Mat4::from_scale(Vec3::new(zoom, zoom, 1.0)),
                        ),
                        Mat4::from_translation(-center),
                    ),
                    Mat4::from_translation(Vec3::new(-eye_offset.x, -eye_offset.y, 0.0)),
                )
            }
            SceneProjection::Perspective {
                fov_degrees,
                aspect,
                nearz,
                farz,
                eye,
                center,
                up,
                view_matrix,
            } => {
                let off = Vec3::new(eye_offset.x, eye_offset.y, 0.0);
                if let Some(vm) = view_matrix.filter(|m| view_matrix_sane(m)) {
                    return mat4_mul_sane(vm, Mat4::from_translation(-off));
                }
                let (eye64, delta64) = shifted_eye_center_f64(eye, center, off);
                let forward_dir = normalized_delta_f64(delta64);
                let shifted_eye = Vec3::new(eye64[0] as f32, eye64[1] as f32, eye64[2] as f32);
                let (_fov_degrees, _aspect, _nearz, _farz, eye, center, up) =
                    sane_perspective_params(
                        fov_degrees,
                        aspect,
                        nearz,
                        farz,
                        shifted_eye,
                        shifted_eye,
                        up,
                        forward_dir,
                    );
                look_at_rh_sane_dir(eye, center, up, forward_dir)
            }
        }
    }

    /// Per-pass matrices for layer `index` (`g_ModelViewProjectionMatrix` etc.), including the
    /// parent chain, parallax (scaled by the layer's `parallaxDepth`) and camera shake.
    pub fn layer_pass_matrices(&self, index: usize, camera: &CameraState) -> PassMatrices {
        // Sanitise the scene size up front: the invalid-index and simple-ortho
        // paths below bypassed `sane_ortho_size`, so a subnormal scene size made
        // the base projection overflow (`2.0 / w` -> inf).
        let (sw, sh) = sane_ortho_size(self.scene_size.x, self.scene_size.y);
        let scene_size = Vec2::new(sw, sh);
        let Some(layer) = self.layers.get(index) else {
            return build_pass_matrices(scene_size, &LayerTransform::default(), Vec2::ZERO);
        };
        let eye = camera.eye_offset(layer.parallax_depth, scene_size);
        let mut base = build_pass_matrices(scene_size, &layer.transform, eye);
        if !base.model_inverse.is_finite() {
            base.model_inverse = finite_inverse(&base.model);
        }
        if !base.model_view_projection_inverse.is_finite() {
            base.model_view_projection_inverse = finite_inverse(&base.model_view_projection);
        }
        let simple_ortho = matches!(self.camera.projection, SceneProjection::Orthographic { width, height }
            if Vec2::new(width, height) == scene_size)
            && self.camera.zoom == 1.0;
        let view_projection = if simple_ortho {
            base.view_projection
        } else {
            self.view_projection(eye)
        };
        let view = if simple_ortho {
            base.view
        } else {
            self.view_matrix(eye)
        };
        let model = layer.world_matrix;
        if view_projection == base.view_projection && model == base.model {
            return base;
        }
        let mvp = mat4_mul_sane(view_projection, model);
        PassMatrices {
            model_view_projection: mvp,
            model_view_projection_inverse: finite_inverse(&mvp),
            model,
            model_inverse: finite_inverse(&model),
            view_projection,
            view,
            capture: base.capture,
        }
    }

    /// Every scripted property (Form D) on every layer.
    pub fn property_scripts(&self) -> Vec<PropertyScriptSlot> {
        let mut out = Vec::new();
        for layer in &self.layers {
            let obj = &self.scene.objects[layer.object_index];
            let key = layer.key();
            let user_props = &self.user_props;
            let mut push = |prop: &str,
                            script: Option<&str>,
                            sp: Option<&HashMap<String, serde_json::Value>>,
                            initial: String| {
                if let Some(script) = script {
                    let resolved: serde_json::Map<String, serde_json::Value> = sp
                        .into_iter()
                        .flatten()
                        .map(|(k, v)| (k.clone(), resolve_json_binding(v, user_props)))
                        .collect();
                    out.push(PropertyScriptSlot {
                        slot_key: format!("{key}/{prop}"),
                        layer_name: layer.name.clone(),
                        property: prop.to_string(),
                        script: script.to_string(),
                        initial_value: initial,
                        script_properties_json: serde_json::Value::Object(resolved).to_string(),
                    });
                }
            };
            push(
                ScriptProperty::Origin.as_str(),
                obj.origin.script(),
                obj.origin.script_properties(),
                obj.origin.default_value().clone(),
            );
            push(
                ScriptProperty::Scale.as_str(),
                obj.scale.script(),
                obj.scale.script_properties(),
                obj.scale.default_value().clone(),
            );
            push(
                ScriptProperty::Angles.as_str(),
                obj.angles.script(),
                obj.angles.script_properties(),
                obj.angles.default_value().clone(),
            );
            push(
                ScriptProperty::Alpha.as_str(),
                obj.alpha.script(),
                obj.alpha.script_properties(),
                obj.alpha.default_value().to_string(),
            );
            push(
                ScriptProperty::Visible.as_str(),
                obj.visible.script(),
                obj.visible.script_properties(),
                obj.visible.default_value().to_string(),
            );
            push(
                ScriptProperty::Color.as_str(),
                obj.color.script(),
                obj.color.script_properties(),
                obj.color.default_value().clone(),
            );
            if let Some(size) = &obj.size {
                push(
                    ScriptProperty::Size.as_str(),
                    size.script(),
                    size.script_properties(),
                    size.default_value().clone(),
                );
            }
            push(
                ScriptProperty::Brightness.as_str(),
                obj.brightness.script(),
                obj.brightness.script_properties(),
                obj.brightness.default_value().to_string(),
            );
            if let Some(text) = &obj.text {
                push(
                    ScriptProperty::Text.as_str(),
                    text.script(),
                    text.script_properties(),
                    text.default_value().clone(),
                );
            }
            // Scripted effect constants (`constantshadervalues`): run so their `init`/`update`
            // side effects (shared state) happen, as in Wallpaper Engine.
            for (ei, effect) in obj.effects.iter().enumerate() {
                // Effect `visible` scripts mostly drive the layer (`thisLayer.visible = ...`)
                // from media events; their return value is the effect flag, applied by the
                // renderer's plan, so only the side effects matter here.
                push(
                    &format!("effectvisible.{ei}"),
                    effect.visible.script(),
                    effect.visible.script_properties(),
                    effect.visible.default_value().to_string(),
                );
                for (pi, pass) in effect.passes.iter().enumerate() {
                    let mut names: Vec<&String> = pass.constantshadervalues.keys().collect();
                    names.sort();
                    for name in names {
                        let bound = &pass.constantshadervalues[name];
                        let initial = match bound.default_value() {
                            serde_json::Value::String(s) => s.clone(),
                            other => other.to_string(),
                        };
                        push(
                            &effect_constant_property(ei, pi, name),
                            bound.script(),
                            bound.script_properties(),
                            initial,
                        );
                    }
                }
            }
        }
        out
    }

    /// Current value of a layer property as a SceneScript-style string.
    pub fn property_value_string(&self, layer: usize, prop: ScriptProperty) -> Option<String> {
        let l = self.layers.get(layer)?;
        Some(match prop {
            ScriptProperty::Origin => fmt_vec3(l.transform.origin),
            ScriptProperty::Scale => fmt_vec3(l.transform.scale),
            ScriptProperty::Angles => fmt_vec3(l.transform.angles),
            ScriptProperty::Alpha => l.alpha.to_string(),
            ScriptProperty::Visible => l.visible.to_string(),
            ScriptProperty::Color => fmt_vec3(l.color),
            ScriptProperty::Size => fmt_vec2(l.transform.size),
            ScriptProperty::Brightness => l.brightness.to_string(),
            ScriptProperty::Text => match &l.kind {
                SceneLayerKind::Text { text, .. } => text.clone(),
                _ => return None,
            },
        })
    }

    /// Applies a stringified SceneScript return value to `slot_key` (`"<layer>/<property>"`).
    /// Vectors accept `"x y z"` strings, JSON arrays or `{x,y,z}` objects (missing components
    /// keep their current value), numbers parse as `f32`, and `visible` accepts
    /// `"true"`/`"false"` or a number. Returns `false` for unknown slots or unparsable values.
    pub fn apply_script_output(&mut self, slot_key: &str, value: &str) -> bool {
        let Some((layer_key, prop_name)) = slot_key.rsplit_once('/') else {
            return false;
        };
        if prop_name.starts_with("effect.") {
            return self.apply_effect_constant_output(layer_key, prop_name, value);
        }
        let Some(prop) = ScriptProperty::parse(prop_name) else {
            return false;
        };
        let li = if prop == ScriptProperty::Text {
            self.find_text_layer(layer_key)
        } else {
            self.find_layer(layer_key)
        };
        let Some(li) = li else {
            return false;
        };
        let (ok, transform_changed) = self.apply_property_value(li, prop, value);
        if transform_changed {
            self.recompute_world();
        }
        if ok && (transform_changed || prop == ScriptProperty::Visible) {
            self.refresh_camera();
        }
        ok
    }

    /// Stores a script's value for the effect constant named by `prop_name`
    /// (`effect.<effect>.<pass>.<constant>`); the renderer reads it every frame.
    fn apply_effect_constant_output(
        &mut self,
        layer_key: &str,
        prop_name: &str,
        value: &str,
    ) -> bool {
        let mut parts = prop_name.splitn(4, '.');
        parts.next();
        let (Some(ei), Some(pi), Some(name)) = (
            parts.next().and_then(|s| s.parse::<usize>().ok()),
            parts.next().and_then(|s| s.parse::<usize>().ok()),
            parts.next(),
        ) else {
            return false;
        };
        let Some(li) = self.find_layer(layer_key) else {
            return false;
        };
        let Some(pass) = self.layers[li]
            .effects
            .get(ei)
            .and_then(|e| e.passes.get(pi))
        else {
            return false;
        };
        // Match the collision-free encoding first, then a raw constant
        // name, then the legacy `/`→`_` spelling (staged, so a legacy
        // slot can never steal a constant the encoded/raw forms name).
        let Some(constant) = pass
            .constantshadervalues
            .keys()
            .find(|k| encode_effect_constant_name(k) == name)
            .or_else(|| {
                pass.constantshadervalues
                    .keys()
                    .find(|k| k.as_str() == name)
            })
            .or_else(|| {
                pass.constantshadervalues
                    .keys()
                    .find(|k| k.replace('/', "_") == name)
            })
            .cloned()
        else {
            return false;
        };
        let Some(v) = script_value_to_json(value) else {
            return false;
        };
        self.effect_overrides
            .entry((li, ei, pi))
            .or_default()
            .insert(constant, v);
        true
    }

    /// Script-driven constants of one effect pass (`None` when no script drives it).
    pub fn effect_constant_overrides(
        &self,
        layer: usize,
        effect: usize,
        pass: usize,
    ) -> Option<&HashMap<String, Value>> {
        self.effect_overrides.get(&(layer, effect, pass))
    }

    /// Applies a stringified value to property `prop` of layer `li`. Returns
    /// `(applied, transform_changed)`; the caller recomputes world matrices.
    fn apply_property_value(
        &mut self,
        li: usize,
        prop: ScriptProperty,
        value: &str,
    ) -> (bool, bool) {
        let raw = value.trim().trim_matches('"');
        let layer = &mut self.layers[li];
        if prop == ScriptProperty::Text {
            return match &mut layer.kind {
                SceneLayerKind::Text { text, .. } => {
                    *text = value.to_string();
                    (true, false)
                }
                _ => (false, false),
            };
        }
        let mut transform_changed = false;
        match prop {
            ScriptProperty::Origin | ScriptProperty::Scale | ScriptProperty::Angles => {
                let mut comps = parse_script_components(value);
                // Slot-preserving parse yields NaN placeholders for bad tokens; a value
                // with no finite component at all applied nothing and reports failure.
                if comps.is_empty() || comps.iter().all(|c| !c.is_finite()) {
                    return (false, false);
                }
                // A script returning a bare number for `scale` scales uniformly.
                if prop == ScriptProperty::Scale && comps.len() == 1 {
                    comps = vec![comps[0]; 3];
                }
                let slot = match prop {
                    ScriptProperty::Origin => &mut layer.transform.origin,
                    ScriptProperty::Scale => &mut layer.transform.scale,
                    _ => &mut layer.transform.angles,
                };
                *slot = apply_components3(*slot, &comps);
                transform_changed = true;
            }
            ScriptProperty::Size => {
                let comps = parse_script_components(value);
                if comps.is_empty() || comps.iter().all(|c| !c.is_finite()) {
                    return (false, false);
                }
                layer.transform.size = apply_components2(layer.transform.size, &comps);
                transform_changed = true;
            }
            ScriptProperty::Color => {
                let comps = parse_script_components(value);
                if comps.is_empty() || comps.iter().all(|c| !c.is_finite()) {
                    return (false, false);
                }
                layer.color = apply_components3(layer.color, &comps);
                if let SceneLayerKind::Solid { color } = &mut layer.kind {
                    *color = layer.color;
                }
            }
            ScriptProperty::Alpha | ScriptProperty::Brightness => {
                let Ok(n) = raw.parse::<f32>() else {
                    return (false, false);
                };
                if !n.is_finite() {
                    return (false, false);
                }
                if prop == ScriptProperty::Alpha {
                    layer.alpha = n;
                } else {
                    layer.brightness = n;
                }
            }
            ScriptProperty::Text => return (false, false),
            ScriptProperty::Visible => {
                layer.visible = match raw {
                    "true" => true,
                    "false" => false,
                    // NaN != 0.0 is true, so a non-finite script result would read as
                    // visible; reject it like a parse failure instead.
                    other => match other.parse::<f32>().ok().filter(|n| n.is_finite()) {
                        Some(n) => n != 0.0,
                        None => return (false, false),
                    },
                };
            }
        }
        (true, transform_changed)
    }

    /// `thisLayer` write-back from SceneScript. Returns `false` when no layer matches `name`.
    #[allow(clippy::too_many_arguments)]
    pub fn apply_layer_state(
        &mut self,
        name: &str,
        origin: Vec3,
        scale: Vec3,
        angles: Vec3,
        size: Vec2,
        color: Vec3,
        alpha: f32,
        visible: bool,
    ) -> bool {
        // Pseudo-layer resolution (only when `find_layer` misses): a
        // transform-only group parent has a node but no layer, so scripted
        // `thisLayer` state for the group was dropped. Resolve it the same
        // way `find_layer` resolves layers (by name, then id string, then
        // `#<object index>`) over *all* scene objects. The `#<index>` form
        // can also address a LAYERED object `find_layer` missed (a named
        // layer's key is its name, not `#index`): those write through the
        // layer path below — writing the node directly was clobbered by
        // `recompute_world`'s node<-layer transform sync.
        let mut pseudo_ni: Option<usize> = None;
        let li = match self.find_layer(name) {
            Some(li) => Some(li),
            None => {
                pseudo_ni = (0..self.scene.objects.len())
                    .find(|&i| self.scene.objects[i].name == name)
                    .or_else(|| {
                        (0..self.scene.objects.len()).find(|&i| {
                            self.scene.objects[i]
                                .id
                                .is_some_and(|id| decimal_eq(name, id as i128))
                        })
                    })
                    .or_else(|| {
                        (0..self.scene.objects.len()).find(|&i| {
                            name.strip_prefix('#')
                                .is_some_and(|rest| decimal_eq(rest, i as i128))
                        })
                    });
                pseudo_ni.and_then(|ni| self.nodes.get(ni).and_then(|n| n.layer))
            }
        };
        let Some(li) = li else {
            // True pseudo-layer (no SceneLayer): write the transform onto
            // its node — children follow through the pivot prefix in
            // `recompute_world` — and record script visibility so
            // `effective_visible` propagates it to descendants. (Colour/
            // alpha have no node storage for a transform-only group.)
            let Some(ni) = pseudo_ni else {
                return false;
            };
            let Some(node) = self.nodes.get_mut(ni) else {
                return false;
            };
            node.transform.origin = finite_or_vec3(origin, node.transform.origin);
            node.transform.scale = finite_or_vec3(scale, node.transform.scale);
            node.transform.angles = finite_or_vec3(angles, node.transform.angles);
            node.transform.size = finite_or_vec2(size, node.transform.size);
            node.script_visible = Some(visible);
            node.script_driven = true;
            self.recompute_world();
            self.refresh_camera();
            return true;
        };
        let layer = &mut self.layers[li];
        layer.transform.origin = finite_or_vec3(origin, layer.transform.origin);
        layer.transform.scale = finite_or_vec3(scale, layer.transform.scale);
        layer.transform.angles = finite_or_vec3(angles, layer.transform.angles);
        layer.transform.size = finite_or_vec2(size, layer.transform.size);
        layer.color = finite_or_vec3(color, layer.color);
        layer.alpha = finite_or(alpha, layer.alpha);
        layer.visible = visible;
        if let SceneLayerKind::Solid { color: c } = &mut layer.kind {
            *c = layer.color;
        }
        self.recompute_world();
        self.refresh_camera();
        true
    }

    /// `thisLayer.text` write-back from SceneScript. Returns `true` when the layer is a text
    /// layer and the string changed.
    pub fn apply_layer_text(&mut self, name: &str, new_text: &str) -> bool {
        let Some(li) = self.find_text_layer(name) else {
            return false;
        };
        match &mut self.layers[li].kind {
            SceneLayerKind::Text { text, .. } if text != new_text => {
                *text = new_text.to_string();
                true
            }
            _ => false,
        }
    }

    /// Merges changed user-property values (JSON object) into the current set and re-resolves
    /// every bound value (layer transforms, visibility, alpha, colors, camera, clear color).
    pub fn apply_user_properties(&mut self, json: &str) -> Result<(), SceneLoadError> {
        let changed = parse_user_properties(json)
            .map_err(|e| SceneLoadError::UserProperties(e.to_string()))?;
        if changed
            .keys()
            .any(|k| self.render_bound_keys.contains(k.as_str()))
        {
            self.render_epoch += 1;
        }
        self.user_props.extend(changed);
        self.resolve_particle_overrides();
        // Refresh node transforms FIRST (including alignments, which the
        // perspective camera resolution reads for attachment offsets):
        // resolving `general` against stale alignments misplaced attached
        // cameras after a property change. Pseudo-layer nodes written by
        // scripts (`apply_layer_state`, no SceneLayer) keep their script
        // transform instead of being clobbered by the authored one.
        for i in 0..self.nodes.len() {
            let fallback = self.nodes[i].fallback_size;
            let object_strings = EffectiveObjectStrings::for_object(
                &self.raw_object_string_bounds,
                i,
                &self.scene.objects[i],
                &self.user_props,
            );
            let t = resolve_transform_with(
                &self.scene.objects[i],
                &self.user_props,
                fallback,
                &object_strings,
            );
            let preserve_script = self.nodes[i].script_driven && self.nodes[i].layer.is_none();
            let script_origin = self.nodes[i].transform.origin;
            let script_scale = self.nodes[i].transform.scale;
            let script_angles = self.nodes[i].transform.angles;
            let script_size = self.nodes[i].transform.size;
            self.nodes[i].transform = t.clone();
            if preserve_script {
                self.nodes[i].transform.origin = script_origin;
                self.nodes[i].transform.scale = script_scale;
                self.nodes[i].transform.angles = script_angles;
                self.nodes[i].transform.size = script_size;
            }
            if let Some(li) = self.nodes[i].layer {
                self.layers[li].transform = t;
            }
        }
        // Layer values BEFORE the camera: `resolve_general`'s camera
        // composition reads each camera ancestor's current visibility
        // from its layer, so resolving `general` first composed the
        // camera against stale visibility after a property change.
        for li in 0..self.layers.len() {
            self.resolve_layer_values(li);
        }
        // User-bound attachment names re-resolve against the
        // just-updated properties first, then attachment poses
        // (animation-layer visibility/blend/rate) resolve at the
        // last stepped scene time, before the camera reads
        // attachment offsets.
        self.re_resolve_attachment_names();
        let _ = self.refresh_attachment_points(self.last_animation_seconds);
        let perspective = self.camera.projection.is_perspective();
        self.resolve_general(perspective);
        self.recompute_world();
        // Re-sample keyframe animations at the last stepped scene time
        // AFTER the resolve above: relative-timeline bases and
        // user-bound keyframe values read the just-updated properties
        // (`animation_base` resolves against `user_props`), so without
        // this the freshly resolved transforms kept the pre-change
        // animation sample until the host's next `step_animations`.
        let last_seconds = self.last_animation_seconds;
        self.step_animations(last_seconds);
        Ok(())
    }

    /// Counter bumped whenever a changed user property feeds a binding the renderer bakes into
    /// its GPU plans (effect visibility / shader constants, bloom). The host calls
    /// `SceneRenderer::load` again when this differs from the value at the last load.
    pub fn render_epoch(&self) -> u64 {
        self.render_epoch
    }

    /// Resolves every particle layer's `instanceoverride` against the current user properties.
    fn resolve_particle_overrides(&mut self) {
        for (li, inst) in &mut self.particles {
            let obj = &self.scene.objects[self.layers[*li].object_index];
            let mut ov = ParticleOverrides::default();
            for (key, raw) in obj.instanceoverride.iter().flatten() {
                // `resolve_bound_*` semantics (like `raw_number`/
                // `fov_value`): nested bindings re-resolve as a whole
                // and wrong-typed/overflow resolutions carry the
                // innermost authored `value` default through, instead
                // of one resolve pass discarding it for 1.0/ONE.
                let num = resolve_bound_number(raw, &self.user_props);
                match key.as_str() {
                    "count" => ov.count = num.unwrap_or(1.0),
                    "rate" => ov.rate = num.unwrap_or(1.0),
                    "size" => ov.size = num.unwrap_or(1.0),
                    "alpha" => ov.alpha = num.unwrap_or(1.0),
                    "lifetime" => ov.lifetime = num.unwrap_or(1.0),
                    "speed" => ov.speed = num.unwrap_or(1.0),
                    "brightness" => ov.brightness = num.unwrap_or(1.0),
                    "colorn" => {
                        if let Some(s) = resolve_bound_string(raw, &self.user_props) {
                            ov.color = parse_vec3_or(&s, Vec3::ONE);
                        }
                    }
                    _ => {}
                }
            }
            inst.set_overrides(ov);
        }
    }

    /// Steps every particle system of a visible layer. `cursor_world` is in scene units and is
    /// converted into each layer's local space for cursor-bound control points.
    pub fn step_particles(&mut self, dt: f32, cursor_world: Vec2) {
        let cursor_world = finite_or_vec2(cursor_world, Vec2::ZERO);
        // Effective visibility (ancestors included), computed before the mutable borrow.
        let visible: Vec<bool> = self
            .particles
            .iter()
            .map(|(li, _)| self.effective_visible(*li))
            .collect();
        for ((li, inst), shown) in self.particles.iter_mut().zip(visible) {
            if !shown {
                continue;
            }
            let Some(layer) = self.layers.get(*li) else {
                continue;
            };
            // Shared f64-guarded inverse: a singular world matrix falls
            // back to identity (world coords), and an overflow-scale
            // matrix whose f32 inverse reads all-zero recovers its true
            // inverse instead of collapsing every cursor point to the
            // layer origin. A non-finite transformed point (overflow
            // product) also falls back to world coords.
            let inv = finite_inverse(&layer.world_matrix);
            let local = inv.transform_point3(cursor_world.extend(0.0));
            let local = if local.is_finite() {
                local
            } else {
                cursor_world.extend(0.0)
            };
            inst.step(dt, local);
        }
    }

    /// Particle system of a particle layer.
    pub fn particle_system(&self, layer: usize) -> Option<&ParticleSystemInstance> {
        self.particles
            .iter()
            .find(|(li, _)| *li == layer)
            .map(|(_, p)| p)
    }

    /// `(layer index, system)` for every particle layer.
    pub fn particle_systems(&self) -> impl Iterator<Item = (usize, &ParticleSystemInstance)> {
        self.particles.iter().map(|(li, p)| (*li, p))
    }
}

/// Collision-free slot encoding of an effect-constant name: `_` escapes
/// to `__`, `/` (the slot-key separator) to `_s` and `.` (the property
/// field separator) to `_d`, so `a/b` and `a_b` encode distinctly
/// (`a_sb` / `a__b`) instead of sharing one slot key.
fn encode_effect_constant_name(constant: &str) -> String {
    let mut out = String::with_capacity(constant.len());
    for c in constant.chars() {
        match c {
            '_' => out.push_str("__"),
            '/' => out.push_str("_s"),
            '.' => out.push_str("_d"),
            c => out.push(c),
        }
    }
    out
}

/// Slot property name of a scripted effect constant: `effect.<effect>.<pass>.<constant>`.
pub fn effect_constant_property(effect: usize, pass: usize, constant: &str) -> String {
    format!(
        "effect.{effect}.{pass}.{}",
        encode_effect_constant_name(constant)
    )
}

/// Collects every user-property name bound anywhere in a raw bound
/// form (`{"user": "x", "value": {"user": "y", …}}`, conditional
/// `{"user": {"name": …, "condition": …}}` included), depth-capped like
/// `raw_bound`'s binding-chain walk.
fn collect_raw_bound_user_names(v: &Value, keys: &mut HashSet<String>, depth: usize) {
    if depth > 32 {
        return;
    }
    match v {
        Value::Object(entries) => {
            for (key, val) in entries {
                if key == "user" {
                    // Sole-element array user specs (`{"user": ["x"]}`,
                    // `{"user": [{"name": …}]}`) and sole-`value`
                    // wrappers around them carry the same spec as their
                    // sole element — strip both layers first (mirroring
                    // `raw_bound`'s user-spec walk).
                    let mut user_val = val;
                    loop {
                        match user_val {
                            Value::Array(items) if items.len() == 1 => user_val = &items[0],
                            Value::Object(wrap_entries)
                                if !wrap_entries.is_empty()
                                    && wrap_entries.iter().all(|(k, _)| k == "value") =>
                            {
                                match wrap_entries.last() {
                                    Some((_, inner)) => user_val = inner,
                                    None => break,
                                }
                            }
                            _ => break,
                        }
                    }
                    // Name-present refusal (mirroring `raw_bound`): a
                    // conditional spec carrying its own `name` is read
                    // from that name below — `condition_name_string`'s
                    // failure-unwrap would otherwise surface its scalar
                    // `value` member as the property name instead.
                    let has_name = matches!(user_val, Value::Object(entries)
                        if entries.iter().any(|(k, _) | k == "name"));
                    // Same forms as `condition_name_string` (wrapped
                    // `{"value": …}`, numeric and bool scalars), not
                    // bare strings only — a wrapped/numeric binding name
                    // otherwise never bumped the render epoch.
                    let scalar_name = if has_name {
                        None
                    } else {
                        condition_name_string(user_val)
                    };
                    if let Some(name) = scalar_name {
                        keys.insert(name);
                    } else if let Value::Object(_) = user_val {
                        // Conditional spec, possibly sole-`value`-wrapped
                        // (`{"user": {"value": {"name": …, …}}}`): unwrap
                        // repeated all-`value` wrappers first, then read
                        // the conditional's `name` (itself in any
                        // `condition_name_string` form).
                        let mut unwrapped = user_val;
                        loop {
                            match unwrapped {
                                // Sole-element array layer inside the
                                // conditional-spec unwrap chain.
                                Value::Array(items) if items.len() == 1 => {
                                    unwrapped = &items[0];
                                }
                                Value::Object(wrap_entries)
                                    if !wrap_entries.is_empty()
                                        && wrap_entries.iter().all(|(k, _)| k == "value") =>
                                {
                                    match wrap_entries.last() {
                                        Some((_, inner)) => unwrapped = inner,
                                        None => break,
                                    }
                                }
                                // Failure-unwrap (mirroring `raw_bound`):
                                // a multi-key wrapper with no `name` of
                                // its own carries the conditional spec in
                                // its `value` member.
                                Value::Object(wrap_entries)
                                    if wrap_entries.iter().any(|(k, _)| k == "value")
                                        && !wrap_entries.iter().any(|(k, _)| k == "name") =>
                                {
                                    match wrap_entries.iter().rev().find(|(k, _)| k == "value") {
                                        Some((_, inner)) => {
                                            unwrapped = crate::scene_assets::unwrap_value(inner)
                                        }
                                        None => break,
                                    }
                                }
                                _ => break,
                            }
                        }
                        if let Value::Object(user_entries) = unwrapped {
                            for (uk, uv) in user_entries {
                                if uk == "name" {
                                    if let Some(name) = condition_name_string(uv) {
                                        keys.insert(name);
                                    }
                                }
                            }
                        }
                    }
                }
                collect_raw_bound_user_names(val, keys, depth + 1);
            }
        }
        Value::Array(items) => {
            for item in items {
                collect_raw_bound_user_names(item, keys, depth + 1);
            }
        }
        _ => {}
    }
}

/// User property names used by bindings the renderer bakes into its GPU plans.
fn collect_render_bound_keys(
    scene: &SceneFile,
    vfs: &WeVirtualFileSystem,
    raw_object_bounds: &HashMap<usize, (Option<Value>, Option<Value>)>,
    raw_object_string_bounds: &HashMap<
        usize,
        (
            Option<Value>,
            Option<Value>,
            Option<Value>,
            Option<Value>,
            Option<Value>,
        ),
    >,
    raw_object_sound_bounds: &HashMap<usize, (Option<Value>, Option<Value>, Option<Value>)>,
    raw_object_copybackground: &HashMap<usize, (Value, Option<bool>)>,
) -> HashSet<String> {
    let mut keys = HashSet::new();
    // User-bound `colorBlendMode` (live-resolved per object, but baked
    // into the GPU plan's blend state): the schema strips the binding
    // to its default, so collect its names (outer and nested inner
    // bindings) from the raw forms — without them a live blend toggle
    // never bumped `render_epoch` and no-opped. (Collected before the
    // `add` closure captures `keys`.)
    for (_, (_, blend)) in raw_object_bounds {
        if let Some(raw_blend) = blend {
            collect_raw_bound_user_names(raw_blend, &mut keys, 0);
        }
    }
    // User-bound alignment/font/align/anchor strings (live-resolved
    // per object; font/alignment changes re-plan text/uploads):
    // collect their names from the raw forms the same way.
    for (_, (alignment, font, halign, valign, anchor)) in raw_object_string_bounds {
        for raw_string in [alignment, font, halign, valign, anchor] {
            if let Some(raw_string) = raw_string {
                collect_raw_bound_user_names(raw_string, &mut keys, 0);
            }
        }
    }
    // User-bound sound playbackmode/mintime/maxtime (live-resolved per
    // object like volume): collect their names the same way so a
    // property change re-resolves the sound layer.
    for (_, (mode, mintime, maxtime)) in raw_object_sound_bounds {
        for raw_value in [mode, mintime, maxtime] {
            if let Some(raw_value) = raw_value {
                collect_raw_bound_user_names(raw_value, &mut keys, 0);
            }
        }
    }
    // User-bound `copybackground` (live-resolved per object, but baked
    // into composition planning): collect its names the same way so a
    // toggle bumps `render_epoch` and replans.
    for (_, (raw_value, _)) in raw_object_copybackground {
        collect_raw_bound_user_names(raw_value, &mut keys, 0);
    }
    let mut add = |name: Option<&str>| {
        if let Some(n) = name {
            keys.insert(n.to_string());
        }
    };
    // Effect files already read for condition names (many layers can
    // share one effect).
    let mut seen_effect_files: HashSet<String> = HashSet::new();
    for obj in &scene.objects {
        for effect in &obj.effects {
            add(effect.visible.user_property_name());
            for pass in &effect.passes {
                for bound in pass.constantshadervalues.values() {
                    add(bound.user_property_name());
                }
            }
            // Condition names from the effect.json itself (pass/FBO/
            // bind conditions): a property used only there gates a
            // pass/FBO the plan bakes in, so changing it must bump
            // `render_epoch` (replan) instead of staying stale until
            // reload. Condition names resolve against combos first,
            // then user properties — collecting the name either way
            // is the safe over-approximation.
            let file = effect.file.trim();
            if !file.is_empty() && seen_effect_files.insert(file.to_string()) {
                if let Some(parsed) = vfs
                    .read_string(file)
                    .ok()
                    .and_then(|s| EffectFile::from_json_str(&s).ok())
                {
                    for fbo in &parsed.fbos {
                        for c in &fbo.conditions {
                            add(Some(c.name.as_str()));
                        }
                    }
                    for pass in &parsed.passes {
                        for c in &pass.conditions {
                            add(Some(c.name.as_str()));
                        }
                        for bind in &pass.bind {
                            for c in &bind.conditions {
                                add(Some(c.name.as_str()));
                            }
                        }
                    }
                }
            }
        }
    }
    let g = &scene.general;
    add(g.bloom.as_ref().and_then(|b| b.user_property_name()));
    add(g
        .bloomstrength
        .as_ref()
        .and_then(|b| b.user_property_name()));
    add(g
        .bloomthreshold
        .as_ref()
        .and_then(|b| b.user_property_name()));
    keys
}

#[cfg(test)]
mod round2_tests {
    use super::*;

    #[test]
    fn tiny_up_with_vertical_view_picks_a_horizontal_axis() {
        // View straight down -Y with a zero up vector: Y would be parallel to the view.
        let up = sane_up(Vec3::ZERO, Vec3::new(0.0, -10.0, 0.0), Vec3::ZERO);
        assert_eq!(up, Vec3::X);
        // Ordinary view keeps the given up.
        let up = sane_up(Vec3::new(0.0, 0.0, 5.0), Vec3::ZERO, Vec3::Y);
        assert_eq!(up, Vec3::Y);
    }

    #[test]
    fn round37_angled_look_at_maps_eye_to_origin_and_forward_to_neg_z() {
        // Angled camera (the axis-aligned case cannot distinguish the
        // transposed column assembly): view(eye) == origin and the view
        // direction maps to -Z, matching glam's `look_at_rh`.
        let eye = Vec3::new(5.0, 3.0, 5.0);
        let center = Vec3::new(1.0, 0.5, -2.0);
        let view = look_at_rh_sane(eye, center, Vec3::Y);
        let eye_view = view.transform_point3(eye);
        assert!(eye_view.length() < 1e-4, "eye maps to origin: {eye_view:?}");
        let forward = (center - eye).normalize();
        let fwd_view = view.transform_vector3(forward);
        assert!(
            (fwd_view - Vec3::NEG_Z).length() < 1e-4,
            "forward maps to -Z: {fwd_view:?}"
        );
        // Cross-check against glam on the same angled triple.
        let glam_view = Mat4::look_at_rh(eye, center, Vec3::Y);
        let delta = view.to_cols_array();
        let glam_delta = glam_view.to_cols_array();
        for (a, b) in delta.iter().zip(glam_delta.iter()) {
            assert!((a - b).abs() < 1e-5, "columns differ: {a} vs {b}");
        }
    }

    #[test]
    fn round37_user_only_binding_is_retained_with_caller_fallback() {
        // No `value` key at all: the binding must survive with the
        // caller's fallback default, and a live property wins over it.
        let v = Value::parse(r#"{"user":"zoomprop"}"#).unwrap();
        let bound = raw_bound(Some(&v), value_to_f32, &UserPropertyMap::new(), 1.0);
        assert!(bound.is_some(), "user-only binding retained");
        assert_eq!(opt_f32(&bound, &UserPropertyMap::new(), 9.0), 1.0);
        let mut props = UserPropertyMap::new();
        props.insert("zoomprop".into(), serde_json::json!(2.5));
        assert_eq!(opt_f32(&bound, &props, 9.0), 2.5);
        // Unconvertible authored `value` likewise retains the binding.
        let v = Value::parse(r#"{"user":"zoomprop","value":"junk"}"#).unwrap();
        let bound = raw_bound(Some(&v), value_to_f32, &props, 1.0);
        assert!(bound.is_some(), "unconvertible-value binding retained");
        assert_eq!(opt_f32(&bound, &props, 9.0), 2.5);
        assert_eq!(opt_f32(&bound, &UserPropertyMap::new(), 9.0), 1.0);
        // No user spec and no convertible value: still `None`.
        let v = Value::parse(r#"{"value":"junk"}"#).unwrap();
        assert!(raw_bound(Some(&v), value_to_f32, &props, 1.0).is_none());
    }

    #[test]
    fn round18_raw_number_carries_authored_default_through_nesting() {
        // Nested binding whose outer live property is wrong-typed
        // (Bool): the inner binding's default (33) must survive,
        // not the hard-coded caller fallbacks.
        let v = Value::parse(r#"{"nearz":{"user":"flag","value":{"user":"missing","value":33}}}"#)
            .unwrap();
        let mut props = UserPropertyMap::new();
        props.insert("flag".into(), serde_json::json!(true));
        assert_eq!(raw_number(&v, "nearz", &props), Some(33.0));
        // Wrong-typed (array) live property takes the binding default.
        let v = Value::parse(r#"{"farz":{"user":"arr","value":1234}}"#).unwrap();
        props.insert("arr".into(), serde_json::json!([1, 2]));
        assert_eq!(raw_number(&v, "farz", &props), Some(1234.0));
        // Nested binding's live property beats its stale default.
        let v = Value::parse(r#"{"fov":{"user":"missing","value":{"user":"cam","value":50}}}"#)
            .unwrap();
        props.insert("cam".into(), serde_json::json!(70));
        assert_eq!(raw_number(&v, "fov", &props), Some(70.0));
    }

    #[test]
    fn round21_raw_bound_carries_nested_inner_default() {
        // Binding whose `value` is itself a binding: the inner
        // authored default (2.5) is carried as the outer default
        // instead of dropping the field to the hard-coded 1.0.
        let v = Value::parse(r#"{"user":"zprop","value":{"user":"inner","value":2.5}}"#).unwrap();
        let bound = raw_bound(Some(&v), value_to_f32, &UserPropertyMap::new(), 0.0);
        assert!(bound.is_some(), "nested bound must not drop to None");
        let props = UserPropertyMap::new();
        assert_eq!(opt_f32(&bound, &props, 1.0), 2.5);
        // The outer live property still wins when present.
        let mut props = UserPropertyMap::new();
        props.insert("zprop".into(), serde_json::json!(3.0));
        assert_eq!(opt_f32(&bound, &props, 1.0), 3.0);
        // User-less wrapper passes the inner binding through intact.
        let v = Value::parse(r#"{"value":{"user":"inner","value":4.5}}"#).unwrap();
        let bound = raw_bound(Some(&v), value_to_f32, &UserPropertyMap::new(), 0.0);
        let props = UserPropertyMap::new();
        assert_eq!(opt_f32(&bound, &props, 1.0), 4.5);
        // Nested bool (shake/clearEnabled shape) carries its default.
        let v = Value::parse(r#"{"user":"sprop","value":{"user":"inner","value":true}}"#).unwrap();
        let bound = raw_bound(Some(&v), value_to_bool, &UserPropertyMap::new(), false);
        assert!(opt_bool(&bound, &UserPropertyMap::new(), false));
        // (37) The inner binding resolves against user values at build
        // time: a live inner property becomes the outer default when
        // the outer property is absent; a wrong-typed inner value
        // falls back to the inner authored default.
        let v = Value::parse(r#"{"user":"zprop","value":{"user":"inner","value":2.5}}"#).unwrap();
        let mut props = UserPropertyMap::new();
        props.insert("inner".into(), serde_json::json!(7.0));
        let bound = raw_bound(Some(&v), value_to_f32, &props, 0.0);
        assert_eq!(opt_f32(&bound, &props, 1.0), 7.0);
        let mut props = UserPropertyMap::new();
        props.insert("inner".into(), serde_json::json!("junk"));
        let bound = raw_bound(Some(&v), value_to_f32, &props, 0.0);
        assert_eq!(opt_f32(&bound, &props, 1.0), 2.5);
        // Plain and single-level shapes are unchanged.
        let v = Value::parse(r#"{"user":"z","value":9.0}"#).unwrap();
        let bound = raw_bound(Some(&v), value_to_f32, &UserPropertyMap::new(), 0.0);
        assert_eq!(opt_f32(&bound, &UserPropertyMap::new(), 1.0), 9.0);
        let v = Value::parse("7.0").unwrap();
        let bound = raw_bound(Some(&v), value_to_f32, &UserPropertyMap::new(), 0.0);
        assert_eq!(opt_f32(&bound, &UserPropertyMap::new(), 1.0), 7.0);
    }

    #[test]
    fn round23_raw_bound_nested_live_and_fractional_i32() {
        // (44/48) Inner live value is a full project object: unwrapped
        // through `user_prop_value` semantics, not read raw.
        let v = Value::parse(r#"{"user":"outer","value":{"user":"inner","value":2.5}}"#).unwrap();
        let mut props = UserPropertyMap::new();
        props.insert(
            "inner".into(),
            serde_json::json!({"value": 8.0, "type": "slider"}),
        );
        let bound = raw_bound(Some(&v), value_to_f32, &props, 0.0);
        assert_eq!(opt_f32(&bound, &props, 1.0), 8.0);
        // Nested bool with a live `"true"` string coerces (typed resolver).
        let v = Value::parse(r#"{"user":"sprop","value":{"user":"inner","value":false}}"#).unwrap();
        let mut props = UserPropertyMap::new();
        props.insert("inner".into(), serde_json::json!("true"));
        let bound = raw_bound(Some(&v), value_to_bool, &props, false);
        assert!(opt_bool(&bound, &props, false));
        // Conditional inner binding evaluates its condition.
        let v = Value::parse(
            r#"{"user":"sprop","value":{"user":{"name":"mode","condition":"2"},"value":false}}"#,
        )
        .unwrap();
        let mut props = UserPropertyMap::new();
        props.insert("mode".into(), serde_json::json!(2));
        let bound = raw_bound(Some(&v), value_to_bool, &props, false);
        assert!(opt_bool(&bound, &props, false));
        // (46) Fractional i32 rejects instead of truncating.
        assert_eq!(value_to_i32(&Value::parse("1.9").unwrap()), None);
        assert_eq!(value_to_i32(&Value::parse("2").unwrap()), Some(2));
        assert_eq!(value_to_i32(&Value::parse("2.0").unwrap()), Some(2));
    }

    #[test]
    fn farz_fallback_never_overflows() {
        assert!(farz_fallback(0.01) > 0.01);
        let v = farz_fallback(1e38);
        assert!(v.is_finite() && v >= 1e38, "{v}");
        assert!(farz_fallback(f32::MAX).is_finite());
    }

    #[test]
    fn script_components_preserve_slots() {
        let comps = parse_script_components("960 bogus 0");
        assert_eq!(comps.len(), 3);
        assert_eq!(comps[0], 960.0);
        assert!(comps[1].is_nan());
        assert_eq!(comps[2], 0.0);
        let applied = apply_components3(Vec3::new(1.0, 2.0, 3.0), &comps);
        assert_eq!(applied, Vec3::new(960.0, 2.0, 0.0));
        let comps = parse_script_components("1 inf 3");
        assert!(comps[1].is_nan());
    }

    #[test]
    fn round19_key_matches_without_allocating() {
        fn layer(name: &str, id: Option<i32>, object_index: usize) -> SceneLayer {
            SceneLayer {
                object_index,
                id,
                name: name.to_string(),
                kind: SceneLayerKind::Group,
                visible: true,
                alpha: 1.0,
                brightness: 1.0,
                color: Vec3::ONE,
                transform: LayerTransform::default(),
                world_matrix: Mat4::IDENTITY,
                parent_object: None,
                parallax_depth: Vec2::ZERO,
                color_blend_mode: 0,
                effects: Vec::new(),
                fallback_size: Vec2::ZERO,
                dup_key: None,
            }
        }
        let named = layer("Clock", Some(7), 3);
        assert!(named.key_matches("Clock"));
        assert!(!named.key_matches("7"));
        assert_eq!(named.key(), "Clock");
        let by_id = layer("", Some(-42), 3);
        assert!(by_id.key_matches("-42"));
        assert!(!by_id.key_matches("42"));
        assert!(!by_id.key_matches("#3"));
        assert_eq!(by_id.key(), "-42");
        let by_index = layer("", None, 12);
        assert!(by_index.key_matches("#12"));
        assert!(!by_index.key_matches("#012"));
        assert!(!by_index.key_matches("12"));
        assert_eq!(by_index.key(), "#12");
        let mut dup = layer("Clock", Some(7), 3);
        dup.dup_key = Some("Clock #2".into());
        assert!(dup.key_matches("Clock #2"));
        assert!(!dup.key_matches("Clock"));
    }

    #[test]
    fn round30_raw_bound_condition_normalization_and_float_string_i32() {
        // (15) Numeric/bool conditions normalize to strings (mirroring
        // `de_condition`); absent/`null` conditions stay a conditional
        // spec with no condition, but a non-scalar array/object
        // condition FAILS the whole spec (user dropped, authored
        // default kept) — outer `None` below marks that case.
        for (cond_json, expected) in [
            ("2", Some(Some("2"))),
            ("2.5", Some(Some("2.5"))),
            ("true", Some(Some("true"))),
            ("false", Some(Some("false"))),
            ("\"on\"", Some(Some("on"))),
            ("null", Some(None)),
            // Sole-array layers unwrap like the schema's `de_condition`
            // (`[1]` -> `"1"`; see the round32 parity test) — only a
            // non-scalar that survives unwrapping fails the spec.
            ("[1]", Some(Some("1"))),
            ("{\"a\":1}", None),
            // `de_condition` unwraps single-key `{"value": …}` layers.
            ("{\"value\":2}", Some(Some("2"))),
            ("{\"value\":{\"value\":true}}", Some(Some("true"))),
            ("{\"value\":null}", Some(None)),
            // Multi-key wrapper: failure-unwrap (mirrors
            // `de_condition`'s conversion-failure branch) — the
            // round32 parity test compares against the schema parse.
            ("{\"value\":2,\"x\":1}", Some(Some("2"))),
        ] {
            let src =
                format!(r#"{{"user":{{"name":"mode","condition":{cond_json}}},"value":"x"}}"#);
            let v = Value::parse(&src).unwrap();
            let props = UserPropertyMap::new();
            let bound = raw_bound(Some(&v), value_to_string, &props, String::new()).unwrap();
            match (bound, expected) {
                (
                    UserBoundValue::Bound {
                        user: Some(UserConditionSpec::Conditional { condition, .. }),
                        ..
                    },
                    Some(expected),
                ) => assert_eq!(condition.as_deref(), expected, "{cond_json}"),
                (UserBoundValue::Bound { user: None, .. } | UserBoundValue::Plain(_), None) => {}
                other => panic!("unexpected bound for {cond_json}: {other:?}"),
            }
        }
        // (17) Integral float strings parse as i32; fractional reject.
        assert_eq!(value_to_i32(&Value::parse("\"2.0\"").unwrap()), Some(2));
        assert_eq!(value_to_i32(&Value::parse("\"2.5\"").unwrap()), None);
        assert_eq!(value_to_i32(&Value::parse("\" 3e0 \"").unwrap()), Some(3));
        assert_eq!(value_to_i32(&Value::parse("\"-4.0\"").unwrap()), Some(-4));
    }

    #[test]
    fn round31_sane_perspective_preserves_tiny_direction() {
        // (15) A tiny nonzero eye→center delta (squared length between
        // EPSILON² and EPSILON) keeps its direction instead of
        // collapsing to the -Z fallback.
        let (_, _, _, _, _, center, _) = sane_perspective_params(
            50.0,
            1.0,
            0.01,
            100.0,
            Vec3::ZERO,
            Vec3::new(1e-5, 0.0, 0.0),
            Vec3::Y,
            None,
        );
        assert!(
            center.x > 0.9 && center.y.abs() < 1e-6 && center.z.abs() < 1e-6,
            "tiny +X direction lost: {center:?}"
        );
        // A zero delta still falls back to -Z.
        let (_, _, _, _, _, center0, _) = sane_perspective_params(
            50.0,
            1.0,
            0.01,
            100.0,
            Vec3::ZERO,
            Vec3::ZERO,
            Vec3::Y,
            None,
        );
        assert!(center0.z < -0.9, "zero delta fallback: {center0:?}");
    }

    #[test]
    fn round32_raw_bound_mirrors_de_condition_and_dup_value_keys() {
        // (14) `raw_bound`'s condition normalization mirrors
        // `de_condition` (we-formats) exactly — same condition string,
        // same evaluation: numeric cond 2 with mode 1/3 does NOT
        // enable; mode 2 does. Compared against the schema-deserialized
        // bound for the same JSON text.
        // `Some(condition)` for a conditional spec, `None` for the
        // spec-failure fallback (non-scalar conditions fail the whole
        // spec in `de_condition`, dropping the user spec like the
        // schema's untagged fallback to the authored default).
        let condition_of = |b: &UserBoundValue<bool>| match b {
            UserBoundValue::Bound {
                user: Some(UserConditionSpec::Conditional { condition, .. }),
                ..
            } => Some(condition.clone()),
            UserBoundValue::Bound { user: None, .. } | UserBoundValue::Plain(_) => None,
            other => panic!("unexpected bound: {other:?}"),
        };
        for cond_json in [
            "2",
            "2.5",
            "true",
            "false",
            "\"on\"",
            "null",
            "[1]",
            "{\"a\":1}",
            "{\"value\":2}",
            "{\"value\":{\"value\":true}}",
            "{\"value\":null}",
            "{\"value\":2,\"x\":1}",
            // (18) Duplicate `value` keys: serde dedupes last-wins to a
            // single entry (unwrap -> "2"); the Vec-backed object keeps
            // both, so the renderer unwraps all-`value` objects by the
            // last entry regardless of count.
            "{\"value\":1,\"value\":2}",
        ] {
            let src =
                format!(r#"{{"user":{{"name":"mode","condition":{cond_json}}},"value":true}}"#);
            let props = UserPropertyMap::new();
            let raw = raw_bound(
                Some(&Value::parse(&src).unwrap()),
                value_to_bool,
                &props,
                false,
            )
            .unwrap();
            let schema: UserBoundValue<bool> = serde_json::from_str(&src).unwrap();
            assert_eq!(
                condition_of(&raw),
                condition_of(&schema),
                "condition mismatch for {cond_json}"
            );
            for (mode, expected) in [(1, false), (2, true), (3, false)] {
                let mut p = UserPropertyMap::new();
                p.insert("mode".into(), serde_json::json!(mode));
                let raw_bound =
                    raw_bound(Some(&Value::parse(&src).unwrap()), value_to_bool, &p, false)
                        .unwrap();
                assert_eq!(
                    resolve_bound_bool(&raw_bound, &p),
                    resolve_bound_bool(&schema, &p),
                    "bool eval mismatch cond={cond_json} mode={mode}"
                );
                if cond_json == "2" {
                    assert_eq!(
                        resolve_bound_bool(&raw_bound, &p),
                        expected,
                        "numeric cond 2, mode {mode}"
                    );
                }
            }
        }
    }

    #[test]
    fn round33_skin_cache_keyed_by_rig_and_parent() {
        // (32) Duplicate puppet instances share one rig file but their
        // parent objects carry different animation layers: the skin
        // cache keyed by rig alone served instance A's clips to
        // instance B's attached child. Keyed by (rig, parent), each
        // child follows its own puppet's pose.
        use crate::puppet::{
            PuppetAnimation, PuppetAnimationMode, PuppetBone, PuppetFrame, PuppetSkeleton,
        };
        let frame = |x: f32| PuppetFrame {
            position: Vec3::new(x, 0.0, 0.0),
            angle: Vec3::ZERO,
            scale: Vec3::ONE,
        };
        let anim = |id: i32, x: f32| PuppetAnimation {
            id,
            name: String::new(),
            mode: PuppetAnimationMode::Loop,
            fps: 1.0,
            length: 1,
            bone_frames: vec![vec![frame(x)]],
        };
        let skeleton = PuppetSkeleton {
            version: 4,
            bones: vec![PuppetBone {
                name: String::new(),
                parent: None,
                transform: Mat4::IDENTITY,
            }],
            animations: vec![anim(1, 10.0), anim(2, 20.0)],
            offsets: vec![Mat4::IDENTITY],
        };
        let scene: SceneFile = serde_json::from_str(
            r#"{"objects":[
                {"animationlayers":[{"animation":1}]},
                {"animationlayers":[{"animation":2}]},
                {},
                {}
            ]}"#,
        )
        .unwrap();
        let node = |parent: Option<usize>| SceneNode {
            transform: crate::scene_math::LayerTransform::default(),
            parent,
            world: Mat4::IDENTITY,
            layer: None,
            script_visible: None,
            script_driven: false,
            fallback_size: Vec2::ZERO,
            attachment: Vec3::ZERO,
            has_attachment: false,
            attachment_name: None,
            attachment_rig: None,
            attachment_binding: None,
        };
        let mut nodes: Vec<SceneNode> = (0..4).map(|_| node(None)).collect();
        nodes[2].parent = Some(0);
        nodes[3].parent = Some(1);
        for child in nodes[2..].iter_mut() {
            child.attachment_name = Some("head".to_string());
            child.attachment_rig = Some(0);
        }
        let mut graph = SceneGraph {
            scene_path: String::new(),
            scene,
            general_raw: Value::Null,
            camera_raw: Value::Null,
            user_props: UserPropertyMap::new(),
            monitor_size: Vec2::ZERO,
            scene_size: Vec2::new(100.0, 100.0),
            camera: CameraRuntime::default(),
            clear_color: Vec3::ZERO,
            clear_enabled: true,
            layers: Vec::new(),
            warnings: Vec::new(),
            diagnostics: DiagnosticsLog::default(),
            nodes,
            particles: Vec::new(),
            render_bound_keys: HashSet::new(),
            render_epoch: 0,
            animations: Vec::new(),
            zoom_timeline: None,
            effect_overrides: HashMap::new(),
            camera_objects: Vec::new(),
            animated_objects: HashSet::new(),
            raw_object_bounds: HashMap::new(),
            raw_object_string_bounds: HashMap::new(),
            raw_object_sound_bounds: HashMap::new(),
            sound_schema_values: Vec::new(),
            general_schema_colors: (None, None),
            raw_object_copybackground: HashMap::new(),
            any_object_has_script: false,
            attachment_rigs: vec![PuppetAttachmentRig {
                skeleton,
                attachments: vec![crate::scene_attachment::PuppetAttachment {
                    name: "head".to_string(),
                    bone: 0,
                    local: Mat4::IDENTITY,
                }],
            }],
            last_animation_seconds: 0.0,
        };
        assert!(graph.refresh_attachment_points(0.0));
        assert_eq!(graph.nodes[2].attachment, Vec3::new(10.0, 0.0, 0.0));
        assert_eq!(graph.nodes[3].attachment, Vec3::new(20.0, 0.0, 0.0));
    }
}

#[cfg(test)]
mod round52_tests {
    use super::*;

    #[test]
    fn round52_sole_entry_placeholder_gate_and_sole_array_user_specs() {
        // Real spec keys (`visible`) keep the wrapper verbatim…
        let v = Value::parse(r#"{"value":{"id":1},"visible":false}"#).unwrap();
        let kept = sole_entry_unwrapped(&v);
        assert_eq!(kept.get("visible"), Some(&Value::Bool(false)));
        // …while a filler-only wrapper unwraps to its entry.
        let v = Value::parse(r#"{"value":{"id":1},"extra":2}"#).unwrap();
        let unwrapped = sole_entry_unwrapped(&v);
        assert_eq!(
            unwrapped.get("id").and_then(Value::as_f64),
            Some(1.0),
            "{unwrapped:?}"
        );
        // Sole-array user spec collects its name (mirrors `raw_bound`).
        let mut keys = HashSet::new();
        let v = Value::parse(r#"{"user":["x"],"value":5}"#).unwrap();
        collect_raw_bound_user_names(&v, &mut keys, 0);
        assert!(keys.contains("x"), "{keys:?}");
        // Name-present refusal: a conditional spec's own `name` wins
        // over its scalar `value` member.
        let mut keys = HashSet::new();
        let v = Value::parse(r#"{"user":{"name":"outer","value":"inner-scalar"}}"#).unwrap();
        collect_raw_bound_user_names(&v, &mut keys, 0);
        assert!(keys.contains("outer"), "{keys:?}");
        assert!(!keys.contains("inner-scalar"), "{keys:?}");
    }
}

#[cfg(test)]
mod round54_tests {
    use super::*;

    #[test]
    fn round54_sole_objects_bare_object_wrap_and_entry_keys() {
        // Bare single object (`objects` held as one entry) wraps as
        // a one-object list at index 0.
        let v = Value::parse(r#"{"id":7,"visible":true}"#).unwrap();
        let objects = sole_objects_array(&v).expect("bare object wraps");
        assert_eq!(objects.len(), 1);
        assert_eq!(objects[0].get("id").and_then(Value::as_f64), Some(7.0));
        // Failure wrapper whose value is one entry wraps that entry.
        let v = Value::parse(r#"{"value":{"id":9},"extra":1}"#).unwrap();
        let objects = sole_objects_array(&v).expect("wrapper entry wraps");
        assert_eq!(objects.len(), 1);
        assert_eq!(objects[0].get("id").and_then(Value::as_f64), Some(9.0));
        // A genuine array stays borrowed/verbatim.
        let v = Value::parse(r#"[{"id":1},{"id":2}]"#).unwrap();
        let objects = sole_objects_array(&v).expect("array");
        assert_eq!(objects.len(), 2);
        // `animationlayers`/`instanceoverride` are real entry keys:
        // a wrapper carrying them is data, not a placeholder to unwrap.
        let v = Value::parse(r#"{"value":{"id":1},"animationlayers":[]}"#).unwrap();
        let kept = sole_entry_unwrapped(&v);
        assert!(kept.get("animationlayers").is_some(), "{kept:?}");
        let v = Value::parse(r#"{"value":{"id":1},"instanceoverride":{}}"#).unwrap();
        let kept = sole_entry_unwrapped(&v);
        assert!(kept.get("instanceoverride").is_some(), "{kept:?}");
    }

    #[test]
    fn round54_condition_name_sole_array_and_raw_bound_failure_reunwrap() {
        // Sole-element array names read as the bare scalar.
        assert_eq!(
            condition_name_string(&Value::parse(r#"["x"]"#).unwrap()),
            Some("x".to_string())
        );
        assert_eq!(
            condition_name_string(&Value::parse(r#"[[{"value":"y"}]]"#).unwrap()),
            Some("y".to_string())
        );
        // Failure wrapper whose value member is a sole array.
        assert_eq!(
            condition_name_string(&Value::parse(r#"{"value":["z"],"extra":1}"#).unwrap()),
            Some("z".to_string())
        );
        // Multi-element arrays are still no name.
        assert_eq!(
            condition_name_string(&Value::parse(r#"["a","b"]"#).unwrap()),
            None
        );
        // raw_bound: a condition held behind a multi-key failure
        // wrapper whose value is a sole-element array still resolves
        // (sole re-unwrap after the failure landing).
        let props = UserPropertyMap::new();
        let v = Value::parse(
            r#"{"user":{"name":"p","condition":{"value":["on"],"extra":1}},"value":3}"#,
        )
        .unwrap();
        let bound = raw_bound(Some(&v), value_to_f32, &props, 0.0).expect("bound retained");
        match bound {
            UserBoundValue::Bound { user, .. } => {
                assert!(matches!(user, Some(UserConditionSpec::Conditional { .. })));
            }
            other => panic!("expected Bound, got {other:?}"),
        }
    }

    #[test]
    fn round54_stock_utility_segment_suffix() {
        // Prefixed stock paths classify as stock utilities (the
        // segment-suffix match the solid/composition checks use).
        assert!(path_ends_with_segment(
            "assets/models/util/solidlayer.json",
            SOLID_MODEL_PATH
        ));
        assert!(path_ends_with_segment(
            "assets/models/util/composelayer.json",
            "models/util/composelayer.json"
        ));
        assert!(!path_ends_with_segment(
            "mymodels/util/solidlayer.json",
            SOLID_MODEL_PATH
        ));
    }
}

#[cfg(test)]
mod round55_tests {
    use super::*;

    #[test]
    fn round55_raw_string_user_bound_camera_fields() {
        // Bound camera strings re-resolve live; the authored default
        // carries when the property is unset.
        let v = Value::parse(r#"{"eye":{"user":"cam_eye","value":"0 5 3"}}"#).unwrap();
        let mut props = UserPropertyMap::new();
        props.insert("cam_eye".into(), serde_json::json!("1 2 3"));
        assert_eq!(raw_string(&v, "eye", &props).as_deref(), Some("1 2 3"));
        assert_eq!(
            raw_string(&v, "eye", &UserPropertyMap::new()).as_deref(),
            Some("0 5 3")
        );
        assert_eq!(raw_string(&v, "missing", &props), None);
        let v = Value::parse(r#"{"eye":"9 9 9"}"#).unwrap();
        assert_eq!(raw_string(&v, "eye", &props).as_deref(), Some("9 9 9"));
    }

    #[test]
    fn round55_user_bound_attachment_name_re_resolves() {
        let scene: SceneFile = serde_json::from_str(r#"{"objects":[{},{}]}"#).unwrap();
        let node = |parent: Option<usize>| SceneNode {
            transform: crate::scene_math::LayerTransform::default(),
            parent,
            world: Mat4::IDENTITY,
            layer: None,
            script_visible: None,
            script_driven: false,
            fallback_size: Vec2::ZERO,
            attachment: Vec3::ZERO,
            has_attachment: false,
            attachment_name: None,
            attachment_rig: None,
            attachment_binding: None,
        };
        let mut nodes = vec![node(None), node(Some(0))];
        nodes[1].attachment_name = Some("head".to_string());
        nodes[1].attachment_rig = Some(0);
        nodes[1].attachment_binding =
            Some(Value::parse(r#"{"user":"ap","value":"head"}"#).unwrap());
        nodes[1].attachment = Vec3::new(9.0, 9.0, 9.0);
        nodes[1].has_attachment = true;
        // A rig-less node keeps its load-time name (no VFS to load
        // a rig when the property later resolves).
        nodes[0].attachment_name = Some("head".to_string());
        nodes[0].attachment_binding =
            Some(Value::parse(r#"{"user":"ap","value":"head"}"#).unwrap());
        let skeleton = crate::puppet::PuppetSkeleton {
            version: 4,
            bones: vec![crate::puppet::PuppetBone {
                name: String::new(),
                parent: None,
                transform: Mat4::IDENTITY,
            }],
            animations: Vec::new(),
            offsets: vec![Mat4::IDENTITY],
        };
        let mut graph = SceneGraph {
            scene_path: String::new(),
            scene,
            general_raw: Value::Null,
            camera_raw: Value::Null,
            user_props: UserPropertyMap::new(),
            monitor_size: Vec2::ZERO,
            scene_size: Vec2::new(100.0, 100.0),
            camera: CameraRuntime::default(),
            clear_color: Vec3::ZERO,
            clear_enabled: true,
            layers: Vec::new(),
            warnings: Vec::new(),
            diagnostics: DiagnosticsLog::default(),
            nodes,
            particles: Vec::new(),
            render_bound_keys: HashSet::new(),
            render_epoch: 0,
            animations: Vec::new(),
            zoom_timeline: None,
            effect_overrides: HashMap::new(),
            camera_objects: Vec::new(),
            animated_objects: HashSet::new(),
            raw_object_bounds: HashMap::new(),
            raw_object_string_bounds: HashMap::new(),
            raw_object_sound_bounds: HashMap::new(),
            sound_schema_values: Vec::new(),
            general_schema_colors: (None, None),
            raw_object_copybackground: HashMap::new(),
            any_object_has_script: false,
            attachment_rigs: vec![PuppetAttachmentRig {
                skeleton,
                attachments: Vec::new(),
            }],
            last_animation_seconds: 0.0,
        };
        graph
            .user_props
            .insert("ap".into(), serde_json::json!("leg"));
        graph.re_resolve_attachment_names();
        assert_eq!(graph.nodes[1].attachment_name.as_deref(), Some("leg"));
        assert!(!graph.nodes[1].has_attachment);
        assert_eq!(graph.nodes[1].attachment, Vec3::ZERO);
        assert_eq!(graph.nodes[0].attachment_name.as_deref(), Some("head"));
    }
}
