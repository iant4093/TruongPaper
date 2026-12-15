//! Spritesheet (`TEXS` frame table) animation.
//!
//! A `.tex` with the IsGif flag stores several animation frames packed into one texture, plus a
//! table giving each frame's pixel rectangle and display time. The base image shader maps the
//! layer's 0..1 UVs into the current frame through `g_Texture0Rotation` / `g_Texture0Translation`.

use glam::{Vec2, Vec4};
use truongpaper_we_formats::TexFrameInfo;

#[derive(Debug, Clone, PartialEq)]
pub struct SpriteFrame {
    /// Frame origin in texture pixels.
    pub origin: Vec2,
    /// Frame U axis in texture pixels (x, y components).
    pub u_axis: Vec2,
    /// Frame V axis in texture pixels (x, y components).
    pub v_axis: Vec2,
    /// Display time in seconds.
    pub duration: f32,
}

#[derive(Debug, Clone, PartialEq)]
pub struct SpriteSheet {
    frames: Vec<SpriteFrame>,
    texture_size: Vec2,
    total: f64,
}

/// Most frames one sheet may hold: mirrors the TEXS parser cap in
/// `truongpaper-we-formats` (65,536), enforced here too so this
/// constructor's collect (and `frame_index`'s linear scan per call)
/// stays bounded no matter what a caller hands it.
pub const MAX_SPRITE_FRAMES: usize = 65_536;

impl SpriteSheet {
    /// Builds a sheet from a parsed frame table. Returns `None` when there is nothing to animate
    /// (fewer than two frames), the frame count exceeds
    /// [`MAX_SPRITE_FRAMES`], or the texture size is degenerate.
    pub fn new(frames: &[TexFrameInfo], texture_width: u32, texture_height: u32) -> Option<Self> {
        if frames.len() < 2
            || frames.len() > MAX_SPRITE_FRAMES
            || texture_width == 0
            || texture_height == 0
        {
            return None;
        }
        let finite = |v: f32| if v.is_finite() { v } else { 0.0 };
        let bounds = Vec2::new(texture_width as f32, texture_height as f32);
        let frames: Vec<SpriteFrame> = frames
            .iter()
            .map(|f| {
                // Intersect the frame rect (origin, +v, +v+u corners,
                // measured from the RAW origin so texel alignment is
                // preserved) with the texture: a hostile/lying table
                // sampled outside the texture through the frame UV mapping.
                let origin_raw = Vec2::new(finite(f.x), finite(f.y));
                let origin = origin_raw.clamp(Vec2::ZERO, bounds);
                let v_axis_raw = Vec2::new(finite(f.height_x), finite(f.height));
                let v_end = (origin_raw + v_axis_raw).clamp(Vec2::ZERO, bounds);
                let v_axis = v_end - origin;
                let u_axis_raw = Vec2::new(finite(f.width), finite(f.width_y));
                let u_end = (origin_raw + v_axis_raw + u_axis_raw).clamp(Vec2::ZERO, bounds);
                let u_axis = u_end - v_end;
                // The origin+u corner (`uv (1, 0)`) must lie inside the
                // texture too: clamping origin and origin+v+u does not
                // imply it for skewed frames (`origin + u_axis` can run
                // past the edge when v_end was clamped the other way).
                // Pulling u_axis back to the clamped corner keeps the
                // (1, 1) corner inside as well (componentwise: the shift
                // is toward the origin corner's clamped position).
                let u_axis = (origin + u_axis).clamp(Vec2::ZERO, bounds) - origin;
                // Zero-area frames (dropped/out-of-range rects) collapse
                // to a single texel point at the origin instead of
                // mapping the whole quad onto their authored texel.
                // A rect WHOLLY outside the texture (every corner past
                // one edge, like `AtlasPacker`'s slot test) collapses
                // the same way: clamping it to the boundary left a
                // degenerate rect on the texture edge — a one-texel
                // streak sampled along the whole quad edge.
                // Corners in f64 BEFORE projection: the f32 sums overflowed
                // to ±inf for huge-but-finite components (1e38 + 1e38),
                // collapsing every SAT comparison below to inf <= inf.
                let (ox, oy) = (origin_raw.x as f64, origin_raw.y as f64);
                let (ux, uy) = (u_axis_raw.x as f64, u_axis_raw.y as f64);
                let (vx, vy) = (v_axis_raw.x as f64, v_axis_raw.y as f64);
                let corners = [
                    (ox, oy),
                    (ox + vx, oy + vy),
                    (ox + ux, oy + uy),
                    (ox + ux + vx, oy + uy + vy),
                ];
                // Separating-axis test of the frame parallelogram vs the
                // texture rect: separated on ANY axis (x, y, or either
                // edge normal) means wholly outside — the diagonal case
                // (a sliver past a texture corner whose bounding box
                // still overlaps the texture) slipped the old axis-only
                // folds and streaked along the edge. Touching counts as
                // outside (zero-area intersection), mirroring the folds.
                let wholly_outside = {
                    let rect_corners = [
                        (0.0f64, 0.0f64),
                        (bounds.x as f64, 0.0),
                        (0.0, bounds.y as f64),
                        (bounds.x as f64, bounds.y as f64),
                    ];
                    let mut outside = false;
                    for axis in [
                        Vec2::X,
                        Vec2::Y,
                        Vec2::new(-u_axis_raw.y, u_axis_raw.x),
                        // V-edge normal is (-v.y, v.x) — perpendicular
                        // to the v axis. The old (-v.x, v.y) is not an
                        // edge normal at all (it is the v axis with x
                        // negated), so the SAT test along it separated
                        // on a wrong axis and could both miss a truly
                        // outside sliver and condemn an inside frame.
                        Vec2::new(-v_axis_raw.y, v_axis_raw.x),
                    ] {
                        if axis == Vec2::ZERO {
                            continue;
                        }
                        // Projections in f64: huge-but-finite frame
                        // components (1e30+) overflowed f32 products
                        // to ±inf, collapsing every comparison.
                        let proj = |p: (f64, f64)| p.0 * axis.x as f64 + p.1 * axis.y as f64;
                        let q_min = corners.iter().map(|&c| proj(c)).fold(f64::MAX, f64::min);
                        let q_max = corners.iter().map(|&c| proj(c)).fold(f64::MIN, f64::max);
                        let r_min = rect_corners
                            .iter()
                            .map(|&c| proj(c))
                            .fold(f64::MAX, f64::min);
                        let r_max = rect_corners
                            .iter()
                            .map(|&c| proj(c))
                            .fold(f64::MIN, f64::max);
                        if q_max <= r_min || r_max <= q_min {
                            outside = true;
                            break;
                        }
                    }
                    outside
                };
                // Any zero axis — or collinear axes in EITHER
                // direction — collapses the frame to a point: the old
                // both-zero test left a single-axis (line-degenerate)
                // rect mapping the whole quad onto a one-texel streak
                // along the edge, and the same-direction-only test
                // kept antiparallel frames (a zero-area parallelogram
                // whose clamp folds land on a line inside the
                // texture) mapping onto that line. The cross products
                // run in f64 like the SAT test.
                // Detection runs on BOTH the raw axes and the clamped
                // axes actually sampled: clamping can zero or collinear-
                // fold an axis whose raw form was fine (frame edge past
                // the texture), and that folded line must collapse too.
                let cross_raw = u_axis_raw.x as f64 * v_axis_raw.y as f64
                    - u_axis_raw.y as f64 * v_axis_raw.x as f64;
                let cross_clamped =
                    u_axis.x as f64 * v_axis.y as f64 - u_axis.y as f64 * v_axis.x as f64;
                let degenerate = u_axis_raw == Vec2::ZERO
                    || v_axis_raw == Vec2::ZERO
                    || u_axis == Vec2::ZERO
                    || v_axis == Vec2::ZERO
                    || cross_raw == 0.0
                    || cross_clamped == 0.0;
                let (origin, u_axis, v_axis) = if wholly_outside || degenerate {
                    (Vec2::ZERO, Vec2::ZERO, Vec2::ZERO)
                } else {
                    (origin, u_axis, v_axis)
                };
                SpriteFrame {
                    origin,
                    u_axis,
                    v_axis,
                    // Cap each frametime so a hostile table cannot overflow the total.
                    duration: if f.frametime.is_finite() {
                        f.frametime.clamp(0.0, 86_400.0)
                    } else {
                        0.0
                    },
                }
            })
            .collect();
        // Saturating total in f64, clamped to the finite f32 range: many large finite
        // frametimes summed in f32 overflowed to infinity (`rem_euclid(inf)` poisoned
        // every frame lookup).
        let total = frames
            .iter()
            .map(|f| f.duration as f64)
            .sum::<f64>()
            .clamp(0.0, f32::MAX as f64);
        Some(Self {
            frames,
            texture_size: Vec2::new(texture_width as f32, texture_height as f32),
            total,
        })
    }

    pub fn frame_count(&self) -> usize {
        self.frames.len()
    }

    /// Index of the frame shown at `time` seconds (the animation loops).
    pub fn frame_index(&self, time: f32) -> usize {
        if self.total <= 0.0 || !time.is_finite() {
            return 0;
        }
        // Accumulate frame boundaries in f64: subtracting each duration
        // from the running f32 remainder drifted across long sheets
        // (many frames / large durations), landing a frame early/late.
        let t = (time as f64).rem_euclid(self.total);
        let mut acc = 0.0f64;
        for (i, f) in self.frames.iter().enumerate() {
            let next = acc + f.duration as f64;
            if t < next {
                return i;
            }
            acc = next;
        }
        self.frames.len() - 1
    }

    /// `(g_Texture0Rotation, g_Texture0Translation)` for the frame shown at `time`:
    /// `uv' = (dot(uv, rot.xy), dot(uv, rot.zw)) + translation`.
    pub fn uniforms(&self, time: f32) -> (Vec4, Vec2) {
        self.frame_uniforms(self.frame_index(time))
    }

    /// Maps a 0..1 quad uv into the texture region of `frame` (clamped to the last frame).
    pub fn map_uv(&self, frame: usize, uv: [f32; 2]) -> [f32; 2] {
        let (rot, trans) = self.frame_uniforms(frame);
        [
            uv[0] * rot.x + uv[1] * rot.y + trans.x,
            uv[0] * rot.z + uv[1] * rot.w + trans.y,
        ]
    }

    /// Like [`Self::uniforms`] for a given frame index.
    pub fn frame_uniforms(&self, frame: usize) -> (Vec4, Vec2) {
        let f = &self.frames[frame.min(self.frames.len() - 1)];
        let t = self.texture_size;
        (
            Vec4::new(
                f.u_axis.x / t.x,
                f.v_axis.x / t.x,
                f.u_axis.y / t.y,
                f.v_axis.y / t.y,
            ),
            f.origin / t,
        )
    }
}

/// Largest packed sheet side. wgpu's default `max_texture_dimension_2d` is 8192.
pub const MAX_PACKED_DIMENSION: u32 = 8192;
/// Largest packed RGBA sheet in bytes; bigger sheets are downscaled by powers of two.
pub const MAX_PACKED_BYTES: usize = 64 * 1024 * 1024;

/// Number of atlas images a frame table refers to (`max(image_id) + 1`).
pub fn sprite_atlas_count(frames: &[TexFrameInfo]) -> usize {
    frames
        .iter()
        .map(|f| f.image_id.max(0) as usize + 1)
        .max()
        .unwrap_or(1)
}

/// Several atlas images packed into one RGBA texture.
#[derive(Debug, Clone, PartialEq)]
pub struct PackedAtlas {
    pub rgba: Vec<u8>,
    pub width: u32,
    pub height: u32,
}

/// Most atlas images a sprite sheet may be packed from.
pub const MAX_ATLAS_IMAGES: usize = 16;

/// Packs the atlas images of a multi-image sprite sheet into one texture, one part at a time
/// (see [`pack_sprite_atlases`]): the peak is the output plus the part being added.
pub struct AtlasPacker {
    rgba: Vec<u8>,
    cols: u32,
    sw: u32,
    sh: u32,
    out_w: u32,
    shift: u32,
    n: u32,
    w: u32,
    h: u32,
}

impl AtlasPacker {
    /// `w` x `h` is the first atlas's size, `n` the atlas count. `None` when the layout is
    /// impossible or `n` is 0 or above [`MAX_ATLAS_IMAGES`].
    pub fn new(w: u32, h: u32, n: usize) -> Option<AtlasPacker> {
        if w == 0 || h == 0 || n == 0 || n > MAX_ATLAS_IMAGES {
            return None;
        }
        let n = n as u32;
        let mut shift = 0u32;
        let (cols, rows, sw, sh) = loop {
            if shift >= 32 {
                return None;
            }
            let (sw, sh) = (w >> shift, h >> shift);
            if sw == 0 || sh == 0 {
                return None;
            }
            // u64 math: with huge atlas dims the u32 products wrap and would pass the
            // limits with a bogus layout (then panic indexing the tiny buffer in `add`).
            // Consider every layout that fits both the dimension and byte budgets at
            // this resolution before downscaling: the min-max-side layout can waste
            // cells past the byte budget while another grid fits it at full resolution.
            let best = (1..=n)
                .map(|cols| (cols, n.div_ceil(cols)))
                .filter(|(c, r)| {
                    u64::from(*c) * u64::from(sw) <= u64::from(MAX_PACKED_DIMENSION)
                        && u64::from(*r) * u64::from(sh) <= u64::from(MAX_PACKED_DIMENSION)
                        && u64::from(*c) * u64::from(sw) * (u64::from(*r) * u64::from(sh)) * 4
                            <= MAX_PACKED_BYTES as u64
                })
                .min_by_key(|(c, r)| {
                    (u64::from(*c) * u64::from(sw)).max(u64::from(*r) * u64::from(sh))
                });
            if let Some((c, r)) = best {
                break (c, r, sw, sh);
            }
            shift += 1;
        };
        let (out_w, out_h) = (cols * sw, rows * sh);
        Some(AtlasPacker {
            rgba: vec![0u8; out_w as usize * out_h as usize * 4],
            cols,
            sw,
            sh,
            out_w,
            shift,
            n,
            w,
            h,
        })
    }

    /// Box-filters part `i` (`pw` x `ph`, RGBA8) into its slot. `false` when the part does
    /// not fit the slot grid or its buffer is too short.
    pub fn add(&mut self, i: usize, src: &[u8], pw: u32, ph: u32) -> bool {
        // Checked: `pw * ph * 4` in usize wraps for huge parts and would pass the
        // length guard with a too-short buffer, then panic on indexing below.
        let needed = (pw as usize)
            .checked_mul(ph as usize)
            .and_then(|a| a.checked_mul(4));
        // Checked cast: `i as u32` wrapped an index ≥ u32::MAX back into
        // a valid-looking slot and packed into the wrong cell.
        let Some(i) = u32::try_from(i).ok() else {
            return false;
        };
        if i >= self.n || pw > self.w || ph > self.h || needed.is_none_or(|n| src.len() < n) {
            return false;
        }
        let step = 1usize << self.shift;
        let (col, row) = (i % self.cols, i / self.cols);
        let (dw, dh) = (pw as usize / step, ph as usize / step);
        let area = (step as u64) * (step as u64);
        if step == 1 {
            // No downscale: copy whole rows.
            for y in 0..dh {
                let dst = (((row * self.sh) as usize + y) * self.out_w as usize
                    + (col * self.sw) as usize)
                    * 4;
                let from = y * pw as usize * 4;
                self.rgba[dst..dst + dw * 4].copy_from_slice(&src[from..from + dw * 4]);
            }
            return true;
        }
        for y in 0..dh {
            for x in 0..dw {
                let mut acc = [0u64; 4];
                for sy in 0..step {
                    let base = ((y * step + sy) * pw as usize + x * step) * 4;
                    for sx in 0..step {
                        for (c, a) in acc.iter_mut().enumerate() {
                            *a += src[base + sx * 4 + c] as u64;
                        }
                    }
                }
                let dst = (((row * self.sh) as usize + y) * self.out_w as usize
                    + (col * self.sw) as usize
                    + x)
                    * 4;
                for (c, a) in acc.iter().enumerate() {
                    self.rgba[dst + c] = (a / area) as u8;
                }
            }
        }
        true
    }

    /// Moves the frame rectangles into their slots and returns the packed texture.
    pub fn finish(self, frames: &mut [TexFrameInfo]) -> PackedAtlas {
        // Floor-consistent scaling: `add` box-filters whole `step x step` blocks and
        // drops the remainder pixels, so frame origins/edges map through floor division
        // by the same step. A fractional `v / step` rectangle would sample past the
        // copied pixels into the slot padding (or the next slot).
        let step = (1usize << self.shift) as f32;
        // Quotients stay in f64 end-to-end (no f32 cast): clamping each
        // floored quotient to the f32 range saturated huge corners to
        // ±f32::MAX, whose differences collapsed the SAT test below to a
        // spurious axis-touch (or overflowed back to infinity).
        let floor_div = |v: f32| -> f64 {
            if v.is_finite() {
                (v as f64 / step as f64).floor()
            } else {
                0.0
            }
        };
        // Component sums in f64: `x + w + hx` in f32 overflowed to infinity for
        // huge-but-finite frame components, and floor_div(inf) collapsed the far
        // corner to 0 relative — dragging the residual adjustment with it.
        let floor_div_sum = |a: f32, b: f32, c: f32| -> f64 {
            let v = a as f64 + b as f64 + c as f64;
            if v.is_finite() {
                (v / step as f64).floor()
            } else {
                0.0
            }
        };
        for f in frames.iter_mut() {
            // A frame naming an atlas that was not packed has no slot:
            // zero-size it (invisible) instead of clamping its id to the
            // last slot and sampling that atlas's region. The unstacked
            // fallback drops such frames entirely; zero-size is the
            // slice-preserving equivalent here.
            if !(0..self.n as i32).contains(&f.image_id) {
                // Collapse the UV rect to a single texel point at the
                // origin (zero-area): keeping the authored origin with
                // zero axes mapped the whole quad onto that one authored
                // texel (clamped into the texture by `SpriteSheet`).
                f.x = 0.0;
                f.y = 0.0;
                f.width = 0.0;
                f.width_y = 0.0;
                f.height_x = 0.0;
                f.height = 0.0;
                continue;
            }
            let id = f.image_id as u32;
            // Sanitize components first: a non-finite component used to floor to 0
            // only via the sums below, collapsing that axis (origin and far edge
            // both landed on 0) even when the other component was finite.
            let sane = |v: f32| if v.is_finite() { v } else { 0.0 };
            let (x, y) = (sane(f.x), sane(f.y));
            let (w_comp, wy_comp) = (sane(f.width), sane(f.width_y));
            let (hx_comp, h_comp) = (sane(f.height_x), sane(f.height));
            let (nx, ny) = (floor_div(x), floor_div(y));
            // Floor all four mapped corners, not just the axis endpoints: for a
            // rotated/sheared frame the far corner (origin + both axes) must land
            // on its own floored position, or the implied far corner drifts by a
            // scaled pixel into the slot padding. The axis endpoints keep their
            // floored edges; any far-corner residual is absorbed by the V axis.
            // The residual arithmetic runs in f64 throughout (quotients
            // included): their *differences* (and the residual sums below)
            // overflowed f32 back to infinity.
            let clamp_f32 = |v: f64| -> f32 {
                if v.is_nan() {
                    0.0
                } else {
                    v.clamp(f32::MIN as f64, f32::MAX as f64) as f32
                }
            };
            let (mut nx64, mut ny64) = (nx, ny);
            let mut width = floor_div_sum(x, w_comp, 0.0) - nx64;
            let mut width_y = floor_div_sum(y, wy_comp, 0.0) - ny64;
            let mut height_x = floor_div_sum(x, hx_comp, 0.0) - nx64;
            let mut height = floor_div_sum(y, h_comp, 0.0) - ny64;
            let far_x = floor_div_sum(x, w_comp, hx_comp) - nx64;
            let far_y = floor_div_sum(y, wy_comp, h_comp) - ny64;
            height_x = height_x + (far_x - (width + height_x));
            width_y = width_y + (far_y - (height + width_y));
            // A rect wholly outside the slot (every corner past one edge)
            // collapses like a dropped frame (zero-area UV at the slot
            // origin): clamping it to the boundary line left a degenerate
            // rect on the slot edge sampling the neighbouring slot.
            {
                // Separating-axis test of the mapped parallelogram vs
                // the slot rect (f64 throughout), mirroring
                // `SpriteSheet::new`: the old bbox-only test let a
                // diagonal sliver past a slot corner (bbox still
                // overlapping, parallelogram fully outside) slip
                // through and sample the neighbouring slot. Axes are
                // x, y, and both edge normals of the mapped frame
                // (U = (width, width_y), V = (height_x, height)).
                let (sw0, sh0) = (self.sw as f64, self.sh as f64);
                let corners = [
                    (nx64, ny64),
                    (nx64 + height_x, ny64 + height),
                    (nx64 + width, ny64 + width_y),
                    (nx64 + width + height_x, ny64 + height + width_y),
                ];
                let rect = [(0.0, 0.0), (sw0, 0.0), (0.0, sh0), (sw0, sh0)];
                let mut outside = false;
                for (ax, ay) in [
                    (1.0f64, 0.0f64),
                    (0.0, 1.0),
                    (-width_y, width),
                    (-height, height_x),
                ] {
                    if ax == 0.0 && ay == 0.0 {
                        continue;
                    }
                    let proj = |p: (f64, f64)| p.0 * ax + p.1 * ay;
                    let q_min = corners.iter().map(|&c| proj(c)).fold(f64::MAX, f64::min);
                    let q_max = corners.iter().map(|&c| proj(c)).fold(f64::MIN, f64::max);
                    let r_min = rect.iter().map(|&c| proj(c)).fold(f64::MAX, f64::min);
                    let r_max = rect.iter().map(|&c| proj(c)).fold(f64::MIN, f64::max);
                    if q_max <= r_min || r_max <= q_min {
                        outside = true;
                        break;
                    }
                }
                if outside {
                    f.x = clamp_f32((id % self.cols * self.sw) as f64);
                    f.y = clamp_f32((id / self.cols * self.sh) as f64);
                    f.width = 0.0;
                    f.width_y = 0.0;
                    f.height_x = 0.0;
                    f.height = 0.0;
                    continue;
                }
            }
            // Clamp *every* corner into the slot rect (local slot spans
            // [0, sw] x [0, sh] before the slot offset), origins included:
            // clamping only the far corner left a frame whose origin fell
            // outside the slot sampling neighbouring slots. Each component
            // is clamped to the intersection of its own corner interval
            // and the far-corner interval given the already-clamped sibling
            // component (the origin corner itself is clamped first).
            let (sw, sh) = (self.sw as f64, self.sh as f64);
            // Visible intersection, origin+size clamped *jointly*: clamp the
            // origin and each far edge into the slot, then derive the size
            // from the clamped edges. Clamping the origin alone (then the
            // size into the remaining span) shifted a partially-outside
            // frame wholly into the slot at its original size, sampling
            // pixels that were never in the visible part of the frame.
            let ox = nx64.clamp(0.0, sw);
            let oy = ny64.clamp(0.0, sh);
            width = (nx64 + width).clamp(0.0, sw) - ox;
            height = (ny64 + height).clamp(0.0, sh) - oy;
            height_x = (nx64 + height_x).clamp(0.0, sw) - ox;
            width_y = (ny64 + width_y).clamp(0.0, sh) - oy;
            nx64 = ox;
            ny64 = oy;
            height_x = height_x.clamp(
                (-nx64).max(-nx64 - width),
                (sw - nx64).min(sw - nx64 - width),
            );
            width_y = width_y.clamp(
                (-ny64).max(-ny64 - height),
                (sh - ny64).min(sh - ny64 - height),
            );
            f.x = clamp_f32(nx64 + (id % self.cols * self.sw) as f64);
            f.y = clamp_f32(ny64 + (id / self.cols * self.sh) as f64);
            f.width = clamp_f32(width);
            f.width_y = clamp_f32(width_y);
            f.height_x = clamp_f32(height_x);
            f.height = clamp_f32(height);
        }
        PackedAtlas {
            width: self.out_w,
            height: self.rgba.len() as u32 / 4 / self.out_w.max(1),
            rgba: self.rgba,
        }
    }
}

/// Packs the atlas images of a multi-image sprite sheet (frames carry an `image_id`) into one
/// texture: a grid of `w x h` slots (the first atlas's size; a smaller atlas is padded with
/// transparency), downscaled by a power of two when the result would exceed
/// [`MAX_PACKED_DIMENSION`] or [`MAX_PACKED_BYTES`]. Frame rectangles are moved into their
/// slot and scaled to match. `None` when the atlases cannot be packed (frames unchanged).
pub fn pack_sprite_atlases(
    parts: &[(Vec<u8>, u32, u32)],
    frames: &mut [TexFrameInfo],
) -> Option<PackedAtlas> {
    let &(_, w, h) = parts.first()?;
    let mut packer = AtlasPacker::new(w, h, parts.len())?;
    for (i, (src, pw, ph)) in parts.iter().enumerate() {
        if !packer.add(i, src, *pw, *ph) {
            return None;
        }
    }
    Some(packer.finish(frames))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame(x: f32, y: f32, w: f32, h: f32, t: f32) -> TexFrameInfo {
        TexFrameInfo {
            image_id: 0,
            frametime: t,
            x,
            y,
            width: w,
            width_y: 0.0,
            height_x: 0.0,
            height: h,
        }
    }

    #[test]
    fn round17_frame_count_above_cap_is_rejected() {
        let frames = vec![frame(0.0, 0.0, 8.0, 8.0, 0.1); MAX_SPRITE_FRAMES + 1];
        assert!(SpriteSheet::new(&frames, 16, 16).is_none());
        let frames = vec![frame(0.0, 0.0, 8.0, 8.0, 0.1); MAX_SPRITE_FRAMES];
        assert!(SpriteSheet::new(&frames, 16, 16).is_some());
    }

    #[test]
    fn single_frame_is_not_animated() {
        assert!(SpriteSheet::new(&[frame(0.0, 0.0, 8.0, 8.0, 0.1)], 16, 16).is_none());
    }

    #[test]
    fn frame_index_advances_and_loops() {
        let s = SpriteSheet::new(
            &[
                frame(0.0, 0.0, 8.0, 8.0, 0.1),
                frame(8.0, 0.0, 8.0, 8.0, 0.2),
                frame(0.0, 8.0, 8.0, 8.0, 0.1),
            ],
            16,
            16,
        )
        .unwrap();
        assert_eq!(s.frame_index(0.0), 0);
        assert_eq!(s.frame_index(0.15), 1);
        assert_eq!(s.frame_index(0.35), 2);
        assert_eq!(s.frame_index(0.45), 0);
        assert_eq!(s.frame_count(), 3);
    }

    #[test]
    fn uniforms_map_uv_into_frame() {
        let s = SpriteSheet::new(
            &[
                frame(0.0, 0.0, 8.0, 8.0, 1.0),
                frame(8.0, 0.0, 8.0, 4.0, 1.0),
            ],
            16,
            16,
        )
        .unwrap();
        let (rot, tr) = s.uniforms(1.5);
        assert_eq!(rot, Vec4::new(0.5, 0.0, 0.0, 0.25));
        assert_eq!(tr, Vec2::new(0.5, 0.0));
    }

    #[test]
    fn round14_frame_rects_clamp_to_texture() {
        // Frame 1 starts inside but extends past the right/bottom edges;
        // frame 2 starts off-texture. Both clamp into the 16x16 texture.
        let s = SpriteSheet::new(
            &[
                frame(8.0, 8.0, 32.0, 32.0, 1.0),
                frame(-4.0, 0.0, 8.0, 8.0, 1.0),
                frame(0.0, 0.0, 4.0, 4.0, 1.0),
            ],
            16,
            16,
        )
        .unwrap();
        let (rot, tr) = s.frame_uniforms(0);
        assert_eq!(tr, Vec2::new(0.5, 0.5));
        assert_eq!(rot, Vec4::new(0.5, 0.0, 0.0, 0.5), "8px clamped axes");
        let (rot, tr) = s.frame_uniforms(1);
        assert_eq!(tr, Vec2::ZERO);
        assert_eq!(rot.x, 4.0 / 16.0, "left part clipped to the texture");
    }

    #[test]
    fn round15_skewed_frame_origin_plus_u_corner_clamps() {
        // Skewed frame whose origin+u corner (250, 50) lies far outside
        // the 100x100 texture while origin, origin+v and origin+v+u
        // clamp inside: the (1, 0) UV corner must not sample outside.
        // Round56: its axes are antiparallel (zero-area), so the frame
        // now collapses to a point instead of mapping the quad onto
        // the clamped line segment.
        let skewed = TexFrameInfo {
            image_id: 0,
            frametime: 1.0,
            x: 100.0,
            y: 50.0,
            width: 150.0,
            width_y: 0.0,
            height_x: -150.0,
            height: 0.0,
        };
        let s = SpriteSheet::new(&[skewed, frame(0.0, 0.0, 4.0, 4.0, 1.0)], 100, 100).unwrap();
        let (rot, tr) = s.frame_uniforms(0);
        assert_eq!(rot, Vec4::ZERO, "antiparallel frame must collapse");
        assert_eq!(tr, Vec2::ZERO);
        assert_eq!(s.map_uv(0, [1.0, 0.0]), [0.0, 0.0]);
    }

    #[test]
    fn round56_antiparallel_and_clamped_collinear_frames_collapse() {
        // Antiparallel axes fully inside the texture: a zero-area
        // parallelogram (segment (8,8)-(16,8)-(0,8)) must collapse,
        // not map the quad onto the segment.
        let anti = TexFrameInfo {
            image_id: 0,
            frametime: 1.0,
            x: 8.0,
            y: 8.0,
            width: 8.0,
            width_y: 0.0,
            height_x: -8.0,
            height: 0.0,
        };
        let s = SpriteSheet::new(&[anti, frame(0.0, 0.0, 4.0, 4.0, 1.0)], 16, 16).unwrap();
        let (rot, tr) = s.frame_uniforms(0);
        assert_eq!(rot, Vec4::ZERO);
        assert_eq!(tr, Vec2::ZERO);
        // Raw axes are not collinear, but clamping folds the U axis
        // to zero (origin+v+u clamps back onto origin+v): the
        // sampled axes are degenerate and must collapse too.
        let folded = TexFrameInfo {
            image_id: 0,
            frametime: 1.0,
            x: 12.0,
            y: 0.0,
            width: 8.0,
            width_y: 8.0,
            height_x: 8.0,
            height: -8.0,
        };
        let s = SpriteSheet::new(&[folded, frame(0.0, 0.0, 4.0, 4.0, 1.0)], 16, 16).unwrap();
        let (rot, tr) = s.frame_uniforms(0);
        assert_eq!(rot, Vec4::ZERO, "clamped-zero U axis must collapse");
        assert_eq!(tr, Vec2::ZERO);
    }

    #[test]
    fn round40_wholly_outside_diagonal_frame_collapses() {
        // Parallelogram past the texture's top-right corner along the
        // `x - y = 270 > 256` diagonal: its bounding box overlaps the
        // 256x256 texture, but the rect itself is wholly outside, so it
        // collapses zero-area instead of streaking along the edge.
        let sliver = TexFrameInfo {
            image_id: 0,
            frametime: 1.0,
            x: 250.0,
            y: -20.0,
            width: 100.0,
            width_y: 100.0,
            height_x: -20.0,
            height: -20.0,
        };
        let s = SpriteSheet::new(&[sliver, frame(0.0, 0.0, 4.0, 4.0, 1.0)], 256, 256).unwrap();
        let (rot, tr) = s.frame_uniforms(0);
        assert_eq!(
            rot,
            Vec4::ZERO,
            "diagonal wholly-outside frame must collapse"
        );
        assert_eq!(tr, Vec2::ZERO);
        // Axis-wholly-outside still collapses the same way.
        let right = TexFrameInfo {
            x: 300.0,
            ..frame(0.0, 0.0, 8.0, 8.0, 1.0)
        };
        let s = SpriteSheet::new(&[right, frame(0.0, 0.0, 4.0, 4.0, 1.0)], 256, 256).unwrap();
        let (rot, tr) = s.frame_uniforms(0);
        assert_eq!(rot, Vec4::ZERO);
        assert_eq!(tr, Vec2::ZERO);
    }

    #[test]
    fn round41_v_edge_axis_and_packer_diagonal_collapse() {
        // Parallelogram wholly past the top-right corner along the
        // V-edge normal (-v.y, v.x) = (30, 10): every corner projects
        // past the rect's (100, 100) corner (4050 > 4000), while the
        // bounding box still overlaps and neither the U-normal nor
        // the old wrong V axis (-v.x, v.y) separates. Only the true
        // V-edge normal collapses it.
        let sliver = TexFrameInfo {
            image_id: 0,
            frametime: 1.0,
            x: 95.0,
            y: 120.0,
            width: 35.0,
            width_y: -10.0,
            height_x: 10.0,
            height: -30.0,
        };
        let s =
            SpriteSheet::new(&[sliver.clone(), frame(0.0, 0.0, 4.0, 4.0, 1.0)], 100, 100).unwrap();
        let (rot, tr) = s.frame_uniforms(0);
        assert_eq!(rot, Vec4::ZERO, "V-normal-separated frame must collapse");
        assert_eq!(tr, Vec2::ZERO);
        // Huge components: projections in f64 separate where f32
        // products overflowed to infinities (same geometry × 1e30).
        let huge = TexFrameInfo {
            x: 95.0e30,
            y: 120.0e30,
            width: 35.0e30,
            width_y: -10.0e30,
            height_x: 10.0e30,
            height: -30.0e30,
            ..sliver.clone()
        };
        let s = SpriteSheet::new(&[huge, frame(0.0, 0.0, 4.0, 4.0, 1.0)], 100, 100).unwrap();
        let (rot, tr) = s.frame_uniforms(0);
        assert_eq!(rot, Vec4::ZERO, "huge-component frame must collapse");
        assert_eq!(tr, Vec2::ZERO);
        // AtlasPacker finish: same diagonal slip through a slot
        // collapses to the slot origin instead of sampling the
        // neighbouring slot.
        let packer = AtlasPacker::new(100, 100, 1).unwrap();
        let mut frames = [TexFrameInfo {
            x: 95.0,
            y: 120.0,
            width: 35.0,
            width_y: -10.0,
            height_x: 10.0,
            height: -30.0,
            ..frame(0.0, 0.0, 4.0, 4.0, 1.0)
        }];
        packer.finish(&mut frames);
        assert_eq!(
            (
                frames[0].x,
                frames[0].y,
                frames[0].width,
                frames[0].width_y,
                frames[0].height_x,
                frames[0].height
            ),
            (0.0, 0.0, 0.0, 0.0, 0.0, 0.0),
            "diagonal slot slip must collapse"
        );
    }

    #[test]
    fn zero_durations_stay_on_first_frame() {
        let s = SpriteSheet::new(
            &[
                frame(0.0, 0.0, 8.0, 8.0, 0.0),
                frame(8.0, 0.0, 8.0, 8.0, 0.0),
            ],
            16,
            16,
        )
        .unwrap();
        assert_eq!(s.frame_index(5.0), 0);
    }

    #[test]
    fn every_base_image_vertex_shader_applies_the_frame_mapping() {
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../resources/core-assets/assets/shaders");
        for name in [
            "genericimage.vert",
            "genericimage2.vert",
            "genericimage3.vert",
            "genericimage4.vert",
        ] {
            let src = std::fs::read_to_string(dir.join(name)).unwrap();
            assert!(src.contains("g_Texture0Rotation"), "{name}");
            assert!(src.contains("g_Texture0Translation"), "{name}");
        }
    }
    fn atlas_frame(id: i32, x: f32, y: f32) -> TexFrameInfo {
        TexFrameInfo {
            image_id: id,
            ..frame(x, y, 2.0, 2.0, 0.1)
        }
    }

    #[test]
    fn round37_dropped_frame_collapses_to_origin_texel_point() {
        // Out-of-range image_id: rect collapses to the origin point
        // (zero-area UV), not the authored origin texel.
        let parts = vec![(vec![7; 4 * 4 * 4], 4, 4)];
        let mut frames = [atlas_frame(9, 3.0, 2.0)];
        pack_sprite_atlases(&parts, &mut frames).unwrap();
        assert_eq!(
            (
                frames[0].x,
                frames[0].y,
                frames[0].width,
                frames[0].width_y,
                frames[0].height_x,
                frames[0].height
            ),
            (0.0, 0.0, 0.0, 0.0, 0.0, 0.0)
        );
        // And a zero-area sheet frame-uniforms to that same point.
        let sheet = SpriteSheet::new(
            &[
                TexFrameInfo {
                    width: 0.0,
                    width_y: 0.0,
                    height_x: 0.0,
                    height: 0.0,
                    ..frame(5.0, 6.0, 8.0, 8.0, 0.1)
                },
                frame(0.0, 0.0, 8.0, 8.0, 0.1),
            ],
            16,
            16,
        )
        .unwrap();
        let (rot, tr) = sheet.frame_uniforms(0);
        assert_eq!(rot, Vec4::ZERO);
        assert_eq!(tr, Vec2::ZERO);
    }

    #[test]
    fn atlas_count_follows_highest_image_id() {
        let frames = [atlas_frame(0, 0.0, 0.0), atlas_frame(2, 0.0, 0.0)];
        assert_eq!(sprite_atlas_count(&frames), 3);
        assert_eq!(sprite_atlas_count(&[]), 1);
    }

    #[test]
    fn packs_atlases_into_slots_and_moves_frames() {
        let parts = vec![(vec![1; 4 * 4 * 4], 4, 4), (vec![2; 4 * 2 * 4], 4, 2)];
        let mut frames = [atlas_frame(0, 2.0, 0.0), atlas_frame(1, 0.0, 2.0)];
        let p = pack_sprite_atlases(&parts, &mut frames).unwrap();
        // Two 4x4 slots stacked (ties keep one column); the short second atlas is padded.
        assert_eq!((p.width, p.height), (4, 8));
        assert_eq!(p.rgba[4 * 4 * 4], 2);
        assert_eq!(p.rgba[7 * 4 * 4], 0);
        assert_eq!((frames[0].x, frames[0].y), (2.0, 0.0));
        assert_eq!((frames[1].x, frames[1].y), (0.0, 6.0));
    }

    #[test]
    fn oversized_sheets_are_downscaled() {
        // 16384-wide atlases exceed the side limit, so they are halved and stacked.
        let w = MAX_PACKED_DIMENSION * 2;
        let parts = vec![
            (vec![255; w as usize * 2 * 4], w, 2),
            (vec![0; w as usize * 2 * 4], w, 2),
        ];
        let mut frames = [atlas_frame(1, 64.0, 0.0)];
        let p = pack_sprite_atlases(&parts, &mut frames).unwrap();
        assert_eq!((p.width, p.height), (MAX_PACKED_DIMENSION, 2));
        assert_eq!(frames[0].width, 1.0);
        assert_eq!((frames[0].x, frames[0].y), (32.0, 1.0));
        assert_eq!(p.rgba[0], 255);
        assert_eq!(p.rgba[MAX_PACKED_DIMENSION as usize * 4], 0);
    }

    #[test]
    fn larger_later_atlas_is_rejected() {
        let parts = vec![(vec![0; 2 * 2 * 4], 2, 2), (vec![0; 4 * 4 * 4], 4, 4)];
        let mut frames = [atlas_frame(1, 1.0, 1.0)];
        assert!(pack_sprite_atlases(&parts, &mut frames).is_none());
        assert_eq!(frames[0].x, 1.0);
    }

    #[test]
    fn packer_rejects_too_many_atlases() {
        assert!(AtlasPacker::new(4, 4, MAX_ATLAS_IMAGES + 1).is_none());
        assert!(AtlasPacker::new(4, 4, 0).is_none());
        assert!(AtlasPacker::new(0, 4, 2).is_none());
        // Huge dims must not wrap the u32 layout math into a bogus tiny layout.
        assert!(AtlasPacker::new(u32::MAX, 1, MAX_ATLAS_IMAGES).is_none());
    }

    #[test]
    fn non_finite_frame_geometry_becomes_zero() {
        let s = SpriteSheet::new(
            &[
                frame(f32::NAN, 0.0, f32::INFINITY, 8.0, 1.0),
                frame(8.0, 0.0, 8.0, 8.0, 1.0),
            ],
            16,
            16,
        )
        .unwrap();
        let (rot, tr) = s.uniforms(0.0);
        assert!(rot.to_array().iter().all(|v| v.is_finite()));
        assert!(tr.to_array().iter().all(|v| v.is_finite()));
    }

    #[test]
    fn packed_sheet_never_exceeds_the_byte_budget() {
        // Four 8192x8192 atlases would be 1 GiB; the layout must shrink to the budget.
        let p = AtlasPacker::new(8192, 8192, 4);
        let p = p.unwrap();
        assert!(p.rgba.len() <= MAX_PACKED_BYTES);
    }

    #[test]
    fn incremental_packing_matches_the_batch_helper() {
        let parts = vec![
            (vec![200u8; 4 * 4 * 4], 4, 4),
            (vec![10u8; 4 * 4 * 4], 4, 4),
        ];
        let mut f1 = [atlas_frame(1, 1.0, 1.0)];
        let mut f2 = [atlas_frame(1, 1.0, 1.0)];
        let batch = pack_sprite_atlases(&parts, &mut f1).unwrap();
        let mut packer = AtlasPacker::new(4, 4, 2).unwrap();
        for (i, (src, w, h)) in parts.iter().enumerate() {
            assert!(packer.add(i, src, *w, *h));
        }
        assert_eq!(packer.finish(&mut f2), batch);
        assert_eq!(f1[0].x, f2[0].x);
    }

    #[test]
    fn row_copy_fast_path_places_pixels_in_their_slots() {
        let a: Vec<u8> = (0..16u8).collect(); // 2x2
        let b: Vec<u8> = (100..116u8).collect();
        let mut packer = AtlasPacker::new(2, 2, 2).unwrap();
        assert!(packer.add(0, &a, 2, 2));
        assert!(packer.add(1, &b, 2, 2));
        let mut frames = [atlas_frame(1, 0.0, 0.0)];
        let out = packer.finish(&mut frames);
        let (fx, fy) = (frames[0].x as usize, frames[0].y as usize);
        let px = |x: usize, y: usize| {
            let o = (y * out.width as usize + x) * 4;
            out.rgba[o..o + 4].to_vec()
        };
        assert_eq!(px(0, 0), a[0..4]);
        assert_eq!(px(1, 1), a[12..16]);
        assert_eq!(px(fx, fy), b[0..4]);
        assert_eq!(px(fx + 1, fy + 1), b[12..16]);
    }

    #[test]
    fn add_rejects_parts_whose_byte_size_would_wrap() {
        let mut packer = AtlasPacker::new(16, 16, 1).unwrap();
        assert!(!packer.add(0, &[], u32::MAX, u32::MAX));
        assert!(!packer.add(0, &[0u8; 16], 2, 2_000_000));
    }

    #[test]
    fn finish_floors_frame_rectangles_to_the_downscale_step() {
        // step = 4 (shift 2): origins and far edges floor through the same division,
        // matching the whole blocks `add` actually copied.
        let mut packer = AtlasPacker {
            rgba: Vec::new(),
            cols: 1,
            sw: 2,
            sh: 2,
            out_w: 2,
            shift: 2,
            n: 1,
            w: 8,
            h: 8,
        };
        let mut frame = atlas_frame(0, 1.0, 2.0);
        frame.width = 5.0;
        frame.height = 5.0;
        let mut frames = [frame];
        packer.finish(&mut frames);
        assert_eq!((frames[0].x, frames[0].y), (0.0, 0.0));
        assert_eq!((frames[0].width, frames[0].height), (1.0, 1.0));
    }

    #[test]
    fn layout_search_fits_the_byte_budget_before_downscaling() {
        // 11 parts of 700x2100: the min-max-side grids (12+ cells) exceed the byte
        // budget, but the single-row 11x1 grid fits it at full resolution.
        let packer = AtlasPacker::new(700, 2100, 11).unwrap();
        assert_eq!(packer.shift, 0);
        assert_eq!((packer.out_w, packer.cols), (7700, 11));
    }
}
