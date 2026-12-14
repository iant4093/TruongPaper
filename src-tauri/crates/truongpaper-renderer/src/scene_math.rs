//! Scene coordinate system and `g_ModelViewProjectionMatrix` construction.
//! Pure `glam` math.
//!
//! The doc gives prose, not code; these functions transcribe it directly:
//! - Projection: `Mat4::orthographic_rh(0, w, 0, h, -1000, 1000)`; `(0,0)` is bottom-left.
//! - Model: `"origin"`, `"scale"`, `"angles"` (radians), `"size"`, plus the `"alignment"` anchor
//!   offset (`center = (0,0)`, `top-left = (+w/2, -h/2)`, `bottom-left = (+w/2, +h/2)`; the
//!   remaining anchors follow the same sign pattern).
//! - Camera parallax: eye offset `(g_PointerPosition - 0.5) * amount * influence`.

use glam::{DMat4, EulerRot, Mat4, Quat, Vec2, Vec3};

/// Default `scene.general.orthogonalprojection` when absent.
pub const DEFAULT_SCENE_SIZE: Vec2 = Vec2::new(1920.0, 1080.0);
pub const SCENE_Z_NEAR: f32 = -1000.0;
pub const SCENE_Z_FAR: f32 = 1000.0;

/// Orthographic projection for a WE scene of `width x height` units.
pub fn scene_orthographic_projection(width: f32, height: f32) -> Mat4 {
    // Same sanitation as `sane_ortho_size` in scene_graph: a subnormal positive
    // size passed the old `> 0.0` check and made `2.0 / w` overflow to infinity
    // in the projection; floor tiny positives, default non-finite/non-positive.
    let sane = |v: f32, default: f32| {
        if v.is_finite() && v > 0.0 {
            v.max(1e-3)
        } else {
            default
        }
    };
    let (w, h) = (
        sane(width, DEFAULT_SCENE_SIZE.x),
        sane(height, DEFAULT_SCENE_SIZE.y),
    );
    Mat4::orthographic_rh(0.0, w, 0.0, h, SCENE_Z_NEAR, SCENE_Z_FAR)
}

/// `a * b` with the product accumulated in f64 and clamped to the finite f32
/// range when the plain f32 product overflows: huge-but-finite layer transforms
/// (origins/scales near f32::MAX) otherwise multiplied to inf/NaN world matrices
/// that uploaded poisoned uniforms. Sane products keep the exact f32 result.
pub fn mat4_mul_sane(a: Mat4, b: Mat4) -> Mat4 {
    let p = a * b;
    if p.is_finite() {
        return p;
    }
    let (a, b) = (a.to_cols_array(), b.to_cols_array());
    let mut out = [0f32; 16];
    for c in 0..4 {
        for r in 0..4 {
            let mut v = 0.0f64;
            for k in 0..4 {
                v += a[k * 4 + r] as f64 * b[c * 4 + k] as f64;
            }
            out[c * 4 + r] = if v.is_nan() {
                0.0
            } else {
                v.clamp(f32::MIN as f64, f32::MAX as f64) as f32
            };
        }
    }
    Mat4::from_cols_array(&out)
}

/// Anchor offset (local units) applied for a layer `"alignment"` value. Unknown values -> center.
pub fn alignment_offset(alignment: &str, size: Vec2) -> Vec2 {
    let hw = size.x * 0.5;
    let hh = size.y * 0.5;
    // Length check BEFORE any scan: an over-long input rejects on its
    // byte length alone (O(1), no trim scan over a crafted multi-MB
    // string). The cap keeps generous whitespace padding working
    // (the round-32 padded form) while bounding the trim below to a
    // 4 KiB slice.
    if alignment.len() > 4096 {
        return Vec2::ZERO;
    }
    // Case-insensitive anchor match on the trimmed slice, no
    // whole-string lowercase copy: the longest anchor is 12 bytes
    // ("bottom-right"), so anything longer cannot match and falls to
    // the center default without scanning the input per anchor. The
    // trim runs only on the bounded slice above.
    let a = alignment.trim();
    if a.len() > "bottom-right".len() {
        return Vec2::ZERO;
    }
    if a.eq_ignore_ascii_case("top-left") || a.eq_ignore_ascii_case("topleft") {
        Vec2::new(hw, -hh)
    } else if a.eq_ignore_ascii_case("top") {
        Vec2::new(0.0, -hh)
    } else if a.eq_ignore_ascii_case("top-right") || a.eq_ignore_ascii_case("topright") {
        Vec2::new(-hw, -hh)
    } else if a.eq_ignore_ascii_case("left") {
        Vec2::new(hw, 0.0)
    } else if a.eq_ignore_ascii_case("right") {
        Vec2::new(-hw, 0.0)
    } else if a.eq_ignore_ascii_case("bottom-left") || a.eq_ignore_ascii_case("bottomleft") {
        Vec2::new(hw, hh)
    } else if a.eq_ignore_ascii_case("bottom") {
        Vec2::new(0.0, hh)
    } else if a.eq_ignore_ascii_case("bottom-right") || a.eq_ignore_ascii_case("bottomright") {
        Vec2::new(-hw, hh)
    } else {
        Vec2::ZERO
    }
}

/// Layer transform inputs parsed from `scene.json` (`"origin"`, `"scale"`, `"angles"`, `"size"`).
#[derive(Debug, Clone, PartialEq)]
pub struct LayerTransform {
    pub origin: Vec3,
    pub scale: Vec3,
    /// Euler angles in radians (`"angles": "RX RY RZ"`).
    pub angles: Vec3,
    pub size: Vec2,
    pub alignment: String,
}

impl Default for LayerTransform {
    fn default() -> Self {
        Self {
            origin: Vec3::new(DEFAULT_SCENE_SIZE.x * 0.5, DEFAULT_SCENE_SIZE.y * 0.5, 0.0),
            scale: Vec3::ONE,
            angles: Vec3::ZERO,
            size: DEFAULT_SCENE_SIZE,
            alignment: "center".into(),
        }
    }
}

/// Model matrix mapping a layer quad in local units (`±size/2`) into scene space:
/// `T(origin) * R(angles) * S(scale) * T(alignment_offset)`.
pub fn layer_model_matrix(t: &LayerTransform) -> Mat4 {
    let anchor = alignment_offset(&t.alignment, t.size);
    mat4_mul_sane(
        layer_pivot_matrix(t),
        Mat4::from_translation(anchor.extend(0.0)),
    )
}

/// `T(origin) * R(angles) * S(scale)` without the alignment anchor: the space children live in.
/// A child's `origin` is relative to its parent's origin point whatever the parent's
/// `alignment` (alignment only moves the parent's own quad), as in Wallpaper Engine.
pub fn layer_pivot_matrix(t: &LayerTransform) -> Mat4 {
    let rot = Quat::from_euler(EulerRot::ZYX, t.angles.z, t.angles.y, t.angles.x);
    Mat4::from_scale_rotation_translation(t.scale, rot, t.origin)
}

/// Camera parallax eye offset: `(pointer - 0.5) * amount * mouse_influence` (pointer in `[0,1]`).
pub fn parallax_eye_offset(pointer: Vec2, amount: f32, mouse_influence: f32) -> Vec2 {
    (pointer - Vec2::splat(0.5)) * amount * mouse_influence
}

/// View matrix for an eye shifted by `eye_offset` in the XY plane.
pub fn scene_view_matrix(eye_offset: Vec2) -> Mat4 {
    // Sanitise the stored view at the source: a non-finite eye offset
    // (parallax product overflow, NaN pointer) otherwise stored inf/NaN
    // translation in `PassMatrices.view` even where the surrounding
    // products were clamped.
    let sane = |v: f32| if v.is_finite() { v } else { 0.0 };
    Mat4::from_translation(Vec3::new(-sane(eye_offset.x), -sane(eye_offset.y), 0.0))
}

/// Per-pass matrices bound as built-in uniforms.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PassMatrices {
    /// `g_ModelViewProjectionMatrix` (also `g_EffectModelViewProjectionMatrix`).
    pub model_view_projection: Mat4,
    /// `g_ModelViewProjectionMatrixInverse`.
    pub model_view_projection_inverse: Mat4,
    /// `g_ModelMatrix`.
    pub model: Mat4,
    /// `g_ModelMatrixInverse`.
    pub model_inverse: Mat4,
    /// `g_ViewProjectionMatrix`.
    pub view_projection: Mat4,
    /// Capture/view matrix alone (the projection-free part of
    /// `view_projection`): model draws key their cull flip to
    /// model × capture determinants, which must exclude the projection.
    pub view: Mat4,
    /// Group/capture premultiply folded into `model_view_projection` and
    /// `view_projection` for this pass (identity except inside composition
    /// groups, where `scene_renderer::draw_layer` premultiplies by the
    /// group capture). Model draws must include `det(capture)` in their
    /// mirrored (front-face flip) key — folding it into the MVP alone
    /// flipped winding under a mirrored group without flipping cull.
    pub capture: Mat4,
}

/// `m.inverse()` sanitised: a finite inverse with a nonzero entry, else
/// the f64 recomputation (where the determinant of even an
/// f32::MAX-entry matrix stays finite and cofactors cannot overflow
/// the quotient), else identity. The f32 inverse of an overflow-scale
/// matrix otherwise came back as an all-zero *finite* matrix (its f32
/// determinant overflowed to infinity, so every cofactor/det quotient
/// rounded to 0), which a finiteness-only check passed through as a
/// bogus zero inverse. A zero/non-finite f64 determinant is genuinely
/// singular here and keeps the identity fallback.
pub fn finite_inverse(m: &Mat4) -> Mat4 {
    let inv = m.inverse();
    if inv.is_finite() && inv.to_cols_array().iter().any(|v| *v != 0.0) {
        // Roundtrip/diagonal verification: a finite f32 inverse with some
        // nonzero entries can still have lost a nonzero diagonal entry to
        // overflow/underflow in its determinant/cofactor quotients (the
        // mixed-scale case the all-zero check above misses). The f64
        // product against the identity exposes any lost entry (its
        // diagonal lands at 0 instead of 1), and a diagonal matrix whose
        // inverse diagonal entry rounded to zero is caught directly.
        let cols = m.to_cols_array();
        let is_diagonal = (0..4).all(|c| (0..4).all(|r| r == c || cols[c * 4 + r] == 0.0));
        let lost_diagonal = is_diagonal
            && (0..4).any(|i| cols[i * 4 + i] != 0.0 && inv.to_cols_array()[i * 4 + i] == 0.0);
        if !lost_diagonal {
            let m64 = DMat4::from_cols_array(&cols.map(|v| v as f64));
            let inv64 = DMat4::from_cols_array(&inv.to_cols_array().map(|v| v as f64));
            let prod = m64 * inv64;
            let pcols = prod.to_cols_array();
            let roundtrip_ok = (0..4).all(|c| {
                (0..4).all(|r| {
                    let want = if r == c { 1.0 } else { 0.0 };
                    (pcols[c * 4 + r] - want).abs() <= 1e-3
                })
            });
            if roundtrip_ok {
                return inv;
            }
        }
    }
    let m64 = DMat4::from_cols_array(&m.to_cols_array().map(|v| v as f64));
    let det64 = m64.determinant();
    if !det64.is_finite() || det64 == 0.0 {
        return Mat4::IDENTITY;
    }
    let inv64 = m64.inverse();
    if !inv64.is_finite() {
        return Mat4::IDENTITY;
    }
    let mut out = [0.0f32; 16];
    for (i, v) in inv64.to_cols_array().iter().enumerate() {
        out[i] = v.clamp(f32::MIN as f64, f32::MAX as f64) as f32;
    }
    let inv = Mat4::from_cols_array(&out);
    if inv.is_finite() {
        inv
    } else {
        Mat4::IDENTITY
    }
}

/// Builds every matrix uniform for a layer pass.
pub fn build_pass_matrices(
    scene_size: Vec2,
    layer: &LayerTransform,
    eye_offset: Vec2,
) -> PassMatrices {
    let projection = scene_orthographic_projection(scene_size.x, scene_size.y);
    let view = scene_view_matrix(eye_offset);
    let view_projection = mat4_mul_sane(projection, view);
    let model = layer_model_matrix(layer);
    let mvp = mat4_mul_sane(view_projection, model);
    // Sanitise the inverses at the source (shared f64-guarded helper):
    // a singular/huge layer transform inverts to inf/NaN entries, which
    // uploaded as poisoned uniforms for every direct caller of this
    // builder (not just the scene-graph path that re-checked
    // finiteness afterwards). Identity is the finite fallback.
    PassMatrices {
        model_view_projection: mvp,
        model_view_projection_inverse: finite_inverse(&mvp),
        model,
        model_inverse: finite_inverse(&model),
        view_projection,
        view,
        capture: Mat4::IDENTITY,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round12_stored_view_matrix_is_sanitised() {
        assert_eq!(
            scene_view_matrix(Vec2::new(f32::INFINITY, f32::NAN)),
            Mat4::IDENTITY
        );
        let m = build_pass_matrices(
            Vec2::new(800.0, 600.0),
            &LayerTransform::default(),
            Vec2::new(f32::INFINITY, 5.0),
        );
        assert!(m.view.is_finite());
        assert_eq!(m.view, Mat4::from_translation(Vec3::new(0.0, -5.0, 0.0)));
    }

    #[test]
    fn round32_alignment_offset_is_bounded_whole_string_match() {
        // (23) Anchors are whole-string (trimmed, case-insensitive)
        // matches scanned allocation-free: text longer than the
        // longest anchor ("bottom-right", 12) or merely CONTAINING an
        // anchor is not an anchor and defaults to center.
        let size = Vec2::new(200.0, 100.0);
        assert_eq!(alignment_offset("TOP-LEFT", size), Vec2::new(100.0, -50.0));
        assert_eq!(
            alignment_offset("  bottom-right  ", size),
            Vec2::new(-100.0, 50.0)
        );
        assert_eq!(alignment_offset("xxxtop-left", size), Vec2::ZERO);
        assert_eq!(alignment_offset("top-leftxxx", size), Vec2::ZERO);
        let long = "x".repeat(1_000_000);
        assert_eq!(alignment_offset(&long, size), Vec2::ZERO);
        let padded = format!("{}top-left{}", " ".repeat(1000), " ".repeat(1000));
        assert_eq!(alignment_offset(&padded, size), Vec2::new(100.0, -50.0));
    }

    #[test]
    fn round40_finite_inverse_recovers_overflow_scale_zero_inverse() {
        // f32 det overflows (1e76) so the f32 inverse is all-zero finite;
        // the f64 path must recover the true tiny inverse, not pass the
        // zero matrix (or identity) through.
        let m = Mat4::from_scale(Vec3::new(1e38, 1e38, 1.0));
        let inv = finite_inverse(&m);
        assert!(inv.is_finite());
        assert_ne!(inv, Mat4::IDENTITY);
        assert!((inv.x_axis.x - 1e-38).abs() < 1e-44, "{inv}");
        assert!((inv.y_axis.y - 1e-38).abs() < 1e-44, "{inv}");
        // Genuinely singular keeps identity.
        assert_eq!(
            finite_inverse(&Mat4::from_scale(Vec3::ZERO)),
            Mat4::IDENTITY
        );
    }

    #[test]
    fn round49_finite_inverse_roundtrips_mixed_scale_diagonals() {
        // Mixed extreme scales: whatever path `finite_inverse` takes, the
        // result must roundtrip (a diagonal entry lost to f32
        // overflow/underflow shows up as a 0 on the product diagonal).
        for scale in [
            Vec3::new(1e38, 1.0, 1e-38),
            Vec3::new(1e38, 1e38, 1.0),
            Vec3::new(1e-38, 1e38, 1e20),
            Vec3::new(1e30, 1e-30, 1.0),
        ] {
            let m = Mat4::from_scale(scale);
            let inv = finite_inverse(&m);
            assert!(inv.is_finite(), "{scale:?} -> {inv}");
            let prod = DMat4::from_cols_array(&m.to_cols_array().map(|v| v as f64))
                * DMat4::from_cols_array(&inv.to_cols_array().map(|v| v as f64));
            let p = prod.to_cols_array();
            for i in 0..4 {
                let want = 1.0;
                assert!(
                    (p[i * 4 + i] - want).abs() < 1e-3,
                    "{scale:?} diagonal {i} product {} (inv {inv})",
                    p[i * 4 + i]
                );
            }
        }
    }

    #[test]
    fn singular_layer_inverses_are_finite_identity_at_the_source() {
        let layer = LayerTransform {
            scale: Vec3::ZERO,
            ..LayerTransform::default()
        };
        let m = build_pass_matrices(Vec2::new(800.0, 600.0), &layer, Vec2::ZERO);
        assert!(m.model_inverse.is_finite());
        assert_eq!(m.model_inverse, Mat4::IDENTITY);
        assert!(m.model_view_projection_inverse.is_finite());
        assert_eq!(m.model_view_projection_inverse, Mat4::IDENTITY);
    }
}
