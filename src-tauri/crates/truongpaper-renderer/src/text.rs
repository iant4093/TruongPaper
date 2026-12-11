//! Text layers: font loading, layout and CPU rasterization into an RGBA bitmap.
//!
//! Layout is device-free and generic over [`TextMetrics`] so it can be tested without a font
//! file; [`rasterize`] draws white glyph coverage into the alpha channel (the layer color,
//! brightness and alpha are applied by the GPU when the bitmap is composited).

use ab_glyph::{point, Font, FontRef, FontVec, OutlineCurve, OutlinedGlyph, PxScale, ScaleFont};
use std::collections::HashMap;
use std::rc::Rc;
use truongpaper_we_formats::WeVirtualFileSystem;

/// Largest bitmap side in pixels; larger layers are scaled by the sampler.
pub const MAX_TEXT_BITMAP_DIMENSION: u32 = 4096;
/// Largest bitmap area in pixels (4096x4096). The per-side cap alone allowed the full
/// 16.7 Mpx on every text layer; the aggregate cap scales oversized boxes down.
pub const MAX_TEXT_BITMAP_PIXELS: u64 = 4096 * 4096;

/// Scales `(width, height)` down proportionally until both the per-side cap
/// ([`MAX_TEXT_BITMAP_DIMENSION`]) and the area fit
/// ([`MAX_TEXT_BITMAP_PIXELS`], never below 1x1). The area cap alone let a
/// `100000 x 10` box through at full width.
fn cap_bitmap_dims(width: u32, height: u32) -> (u32, u32) {
    let (mut w, mut h) = (width.max(1) as u64, height.max(1) as u64);
    let max_side = w.max(h);
    if max_side > MAX_TEXT_BITMAP_DIMENSION as u64 {
        let side_scale = MAX_TEXT_BITMAP_DIMENSION as f64 / max_side as f64;
        w = ((w as f64 * side_scale).floor() as u64).max(1);
        h = ((h as f64 * side_scale).floor() as u64).max(1);
    }
    if w * h <= MAX_TEXT_BITMAP_PIXELS {
        return (w as u32, h as u32);
    }
    let scale = (MAX_TEXT_BITMAP_PIXELS as f64 / (w * h) as f64).sqrt();
    w = ((w as f64 * scale).floor() as u64).max(1);
    h = ((h as f64 * scale).floor() as u64).max(1);
    if w * h > MAX_TEXT_BITMAP_PIXELS {
        // One direct proportional rescale (plus a hair under 1 for rounding)
        // instead of shaving a pixel per iteration, which spins for a long
        // time when the overshoot is large. Flooring can only shrink further.
        let over = ((w * h) as f64 / MAX_TEXT_BITMAP_PIXELS as f64).sqrt() * 1.000_001;
        w = (((w as f64 / over).floor()) as u64).max(1);
        h = (((h as f64 / over).floor()) as u64).max(1);
        if w * h > MAX_TEXT_BITMAP_PIXELS {
            // Degenerate 1xN/Nx1 shapes: cap the long side directly.
            if w > h {
                w = (MAX_TEXT_BITMAP_PIXELS / h.max(1)).max(1);
            } else {
                h = (MAX_TEXT_BITMAP_PIXELS / w.max(1)).max(1);
            }
        }
    }
    (w as u32, h as u32)
}
/// Point size used when the scene gives none.
pub const DEFAULT_POINT_SIZE: f32 = 32.0;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum HAlign {
    Left,
    #[default]
    Center,
    Right,
}

impl HAlign {
    pub fn parse(s: Option<&str>) -> Self {
        match s.map(|s| s.trim().to_ascii_lowercase()).as_deref() {
            Some("left") => HAlign::Left,
            Some("right") => HAlign::Right,
            _ => HAlign::Center,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum VAlign {
    Top,
    #[default]
    Center,
    Bottom,
}

impl VAlign {
    pub fn parse(s: Option<&str>) -> Self {
        match s.map(|s| s.trim().to_ascii_lowercase()).as_deref() {
            Some("top") => VAlign::Top,
            Some("bottom") => VAlign::Bottom,
            _ => VAlign::Center,
        }
    }
}

/// Everything besides the string, size and color that affects the rasterized text.
#[derive(Debug, Clone, PartialEq)]
pub struct TextStyle {
    pub pointsize: f32,
    /// `systemfont_*` name or a VFS path to a font file.
    pub font: Option<String>,
    pub halign: HAlign,
    pub valign: VAlign,
    pub padding: f32,
    /// Whether `padding` may inset the text inside its box (see [`layout_text`]). Off for a
    /// box hung from its origin by the text alignment, whose text edge stays on the origin.
    pub inset_padding: bool,
}

impl Default for TextStyle {
    fn default() -> Self {
        Self {
            pointsize: DEFAULT_POINT_SIZE,
            font: None,
            halign: HAlign::Center,
            valign: VAlign::Center,
            padding: 0.0,
            inset_padding: true,
        }
    }
}

/// Font measurements at a fixed pixel size.
pub trait TextMetrics {
    fn advance(&self, c: char) -> f32;
    /// Distance from the baseline up to the top of the line (positive).
    fn ascent(&self) -> f32;
    /// Distance from the baseline down to the bottom of the line (negative).
    fn descent(&self) -> f32;
    fn line_gap(&self) -> f32;
    fn kern(&self, _left: char, _right: char) -> f32 {
        0.0
    }

    fn line_height(&self) -> f32 {
        self.ascent() - self.descent() + self.line_gap()
    }

    fn line_width(&self, line: &str) -> f32 {
        let mut width = 0.0;
        let mut prev: Option<char> = None;
        for c in line.chars() {
            if let Some(p) = prev {
                width += self.kern(p, c);
            }
            width += self.advance(c);
            prev = Some(c);
        }
        width
    }
}

/// One laid-out line: `x` is the left edge and `baseline` the baseline, in bitmap pixels
/// (y down).
#[derive(Debug, Clone, PartialEq)]
pub struct LaidOutLine {
    pub text: String,
    pub x: f32,
    pub baseline: f32,
    pub width: f32,
}

fn lines_of(text: &str) -> Vec<&str> {
    text.split('\n')
        .map(|l| l.strip_suffix('\r').unwrap_or(l))
        .collect()
}

/// A usable padding value: finite and non-negative, else none. (An infinite padding
/// would otherwise inflate every measured box and push text out of its layer.)
fn sane_padding(padding: f32) -> f32 {
    if padding.is_finite() && padding > 0.0 {
        padding
    } else {
        0.0
    }
}

fn finite_or(v: f32, default: f32) -> f32 {
    if v.is_finite() {
        v
    } else {
        default
    }
}

/// Natural `(width, height)` of `text` including `padding` on every side.
pub fn measure_text(metrics: &impl TextMetrics, text: &str, padding: f32) -> (f32, f32) {
    let padding = sane_padding(padding);
    let lines = lines_of(text);
    let w = lines
        .iter()
        .map(|l| finite_or(metrics.line_width(l), 0.0))
        .fold(0.0f32, f32::max);
    let line_h = finite_or(metrics.line_height(), 0.0).max(0.0);
    (
        w + 2.0 * padding,
        lines.len() as f32 * line_h + 2.0 * padding,
    )
}

/// Places every line of `text` inside a `size` box according to the style's alignment.
///
/// The saved `size` of a text layer is the editor's measured box. Newer scenes save it as the
/// text plus `2 * padding` (2134765860: a 302 x 226 clock with padding 82 next to its 202 x 126
/// shadow with padding 32, both right-aligned to the same edge), older ones as the bare text
/// (3122339805: 23-unit headers with padding 32). So the inset is the padding only as far as
/// the box has room for it around the text block: `clamp((size.h - block_h) / 2, 0, padding)`,
/// and per line never more than the horizontal slack, so text never leaves its box.
pub fn layout_text(
    metrics: &impl TextMetrics,
    text: &str,
    size: (f32, f32),
    style: &TextStyle,
) -> Vec<LaidOutLine> {
    let size = (
        finite_or(size.0, 0.0).max(0.0),
        finite_or(size.1, 0.0).max(0.0),
    );
    let lines = lines_of(text);
    let line_h = finite_or(metrics.line_height(), 0.0).max(0.0);
    let block_h = lines.len() as f32 * line_h;
    let max_pad = if style.inset_padding {
        sane_padding(style.padding)
    } else {
        0.0
    };
    let pad = ((size.1 - block_h) / 2.0).clamp(0.0, max_pad);
    let avail_w = (size.0 - 2.0 * pad).max(0.0);
    let avail_h = (size.1 - 2.0 * pad).max(0.0);
    let top = match style.valign {
        VAlign::Top => pad,
        VAlign::Center => pad + (avail_h - block_h) / 2.0,
        VAlign::Bottom => size.1 - pad - block_h,
    };
    lines
        .iter()
        .enumerate()
        .map(|(i, line)| {
            let width = finite_or(metrics.line_width(line), 0.0);
            let pad_x = pad.min(((size.0 - width) / 2.0).max(0.0));
            let x = match style.halign {
                HAlign::Left => pad_x,
                HAlign::Center => pad + (avail_w - width) / 2.0,
                HAlign::Right => size.0 - pad_x - width,
            };
            LaidOutLine {
                text: (*line).to_string(),
                x,
                baseline: top + i as f32 * line_h + finite_or(metrics.ascent(), 0.0),
                width,
            }
        })
        .collect()
}

/// Scene units per em for one text `pointsize` point. Wallpaper Engine rasterizes text at
/// 300 DPI (`300 / 72` units per point): across the sampled Workshop scenes a one-line text
/// box is ~4.2 x pointsize x the font's line-height ratio.
pub const TEXT_UNITS_PER_POINT: f32 = 300.0 / 72.0;

/// [`TextMetrics`] for an `ab_glyph` font at a Wallpaper Engine `pointsize`.
pub struct FontMetrics<'a> {
    font: &'a FontVec,
    scale: PxScale,
    /// Pointsize before any cap scaling (the value `text_px_scale` clamped).
    base_pointsize: f32,
    /// Cap shrink applied *outside* the [`text_px_scale`] clamp (1.0 normally).
    scale_factor: f32,
}

impl<'a> FontMetrics<'a> {
    pub fn new(font: &'a FontVec, pointsize: f32) -> Self {
        Self {
            font,
            scale: PxScale::from(text_px_scale(font, pointsize)),
            base_pointsize: pointsize,
            scale_factor: 1.0,
        }
    }

    /// Measurements at `pointsize` shrunk by `cap_scale`, applied outside the
    /// [`text_px_scale`] clamp: scaling the pointsize first let the clamp
    /// `[1, 4096]` swallow the shrink for out-of-range pointsizes (a huge
    /// pointsize stayed at the 4096 ceiling however far it was scaled down,
    /// a tiny one stayed at the 1.0 floor), so layout and glyphs never moved.
    pub fn with_cap_scale(font: &'a FontVec, pointsize: f32, cap_scale: f32) -> Self {
        let factor = if cap_scale.is_finite() {
            cap_scale.clamp(0.0, 1.0)
        } else {
            1.0
        };
        Self {
            font,
            scale: PxScale::from(text_px_scale(font, pointsize) * factor),
            base_pointsize: pointsize,
            scale_factor: factor,
        }
    }
}

/// `ab_glyph` scale (ascent-to-descent height in units) for `pointsize`.
pub fn text_px_scale<F: Font>(font: &F, pointsize: f32) -> f32 {
    let pointsize = if pointsize.is_finite() && pointsize > 0.0 {
        pointsize
    } else {
        DEFAULT_POINT_SIZE
    };
    let em = pointsize * TEXT_UNITS_PER_POINT;
    let ratio = font
        .units_per_em()
        .filter(|u| *u > 0.0)
        .map(|u| font.height_unscaled() / u)
        .filter(|r| r.is_finite() && *r > 0.0)
        .unwrap_or(1.0);
    (em * ratio).clamp(1.0, 4096.0)
}

impl TextMetrics for FontMetrics<'_> {
    fn advance(&self, c: char) -> f32 {
        let f = self.font.as_scaled(self.scale);
        if let Some(fb) = fallback_font_for(self.font, c) {
            let fs = fb.as_scaled(PxScale::from(
                text_px_scale(fb, self.base_pointsize) * self.scale_factor,
            ));
            return fs.h_advance(fs.glyph_id(c));
        }
        f.h_advance(f.glyph_id(c))
    }
    fn ascent(&self) -> f32 {
        self.font.as_scaled(self.scale).ascent()
    }
    fn descent(&self) -> f32 {
        self.font.as_scaled(self.scale).descent()
    }
    fn line_gap(&self) -> f32 {
        self.font.as_scaled(self.scale).line_gap()
    }
    fn kern(&self, left: char, right: char) -> f32 {
        if fallback_font_for(self.font, left).is_some()
            || fallback_font_for(self.font, right).is_some()
        {
            return 0.0;
        }
        let f = self.font.as_scaled(self.scale);
        f.kern(f.glyph_id(left), f.glyph_id(right))
    }
}

/// Straight-alpha RGBA pixels (RGB is white, coverage in alpha).
#[derive(Debug, Clone, PartialEq)]
pub struct TextBitmap {
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
}

impl TextBitmap {
    pub fn blank(width: u32, height: u32) -> Self {
        let (width, height) = cap_bitmap_dims(width.max(1), height.max(1));
        let len = (width as usize)
            .saturating_mul(height as usize)
            .saturating_mul(4);
        let mut rgba = vec![255u8; len];
        for px in rgba.chunks_exact_mut(4) {
            px[3] = 0;
        }
        Self {
            width,
            height,
            rgba,
        }
    }
}

/// Grows a text box that is too small for `text` (scripts often write longer strings than the
/// editor text the box was sized for; Wallpaper Engine does not clip them). The box grows away
/// from the text alignment: left-aligned text grows to the right, top-aligned text downward,
/// centered text on both sides. Returns `(size, center offset)` in layer units (y up).
pub fn grow_text_box(
    metrics: &impl TextMetrics,
    text: &str,
    style: &TextStyle,
    size: (f32, f32),
) -> ((f32, f32), (f32, f32)) {
    let size = (
        finite_or(size.0, 0.0).max(0.0),
        finite_or(size.1, 0.0).max(0.0),
    );
    let (mw, mh) = measure_text(metrics, text, 0.0);
    let (w, h) = (size.0.max(mw.ceil()), size.1.max(mh.ceil()));
    let (gw, gh) = (w - size.0, h - size.1);
    let dx = match style.halign {
        HAlign::Left => gw / 2.0,
        HAlign::Center => 0.0,
        HAlign::Right => -gw / 2.0,
    };
    let dy = match style.valign {
        VAlign::Top => -gh / 2.0,
        VAlign::Center => 0.0,
        VAlign::Bottom => gh / 2.0,
    };
    ((w, h), (dx, dy))
}

/// Native (pre-cap) bitmap box for a layer: the grown layer box, or the
/// measured text when the layer has none. [`bitmap_size`] caps this into
/// the allocatable bitmap; [`rasterize`] takes this native box and caps
/// the bitmap itself, so layout starts from the pre-cap layer box instead
/// of the already-shrunk one.
pub fn native_bitmap_size(
    font: &FontVec,
    text: &str,
    style: &TextStyle,
    layer: (f32, f32),
) -> (u32, u32) {
    // Saturate into u32 range before the cast: a >u32::MAX magnitude `as u32`
    // would wrap to a tiny side and distort the bitmap (the caps in
    // `bitmap_size` would then see the wrapped value, not the real one).
    let raw = |v: f32| (v.ceil().max(1.0) as u64).max(1).min(u32::MAX as u64) as u32;
    let valid = |v: f32| v.is_finite() && v >= 1.0;
    let (mut w, mut h) = layer;
    if valid(w) && valid(h) {
        let ((gw, gh), _) =
            grow_text_box(&FontMetrics::new(font, style.pointsize), text, style, layer);
        return (raw(gw), raw(gh));
    }
    let (mw, mh) = measure_text(
        &FontMetrics::new(font, style.pointsize),
        text,
        style.padding,
    );
    if !valid(w) {
        w = mw;
    }
    if !valid(h) {
        h = mh;
    }
    (raw(w), raw(h))
}

/// Bitmap size for a layer: the layer size, or the measured text when the layer has none.
pub fn bitmap_size(font: &FontVec, text: &str, style: &TextStyle, layer: (f32, f32)) -> (u32, u32) {
    // Area cap first (proportional), then the per-side cap (also proportional):
    // clamping each side independently first distorts the aspect ratio before
    // the area cap ever sees the real shape.
    let sized = |nw: u32, nh: u32| -> (u32, u32) {
        let (w, h) = cap_bitmap_dims(nw, nh);
        let (mut w, mut h) = (w as u64, h as u64);
        let side_scale = (MAX_TEXT_BITMAP_DIMENSION as f64 / w as f64)
            .min(MAX_TEXT_BITMAP_DIMENSION as f64 / h as f64)
            .min(1.0);
        if side_scale < 1.0 {
            w = ((w as f64 * side_scale).floor() as u64).max(1);
            h = ((h as f64 * side_scale).floor() as u64).max(1);
        }
        (w as u32, h as u32)
    };
    let (nw, nh) = native_bitmap_size(font, text, style, layer);
    sized(nw, nh)
}

/// Draws `text` into a `width` x `height` bitmap.
pub fn rasterize(
    font: &FontVec,
    text: &str,
    width: u32,
    height: u32,
    style: &TextStyle,
) -> TextBitmap {
    let (native_w, native_h) = (width.max(1), height.max(1));
    let (width, height) = cap_bitmap_dims(native_w, native_h);
    let mut bitmap = TextBitmap::blank(width, height);
    // The bitmap cap shrinks the box proportionally, but glyphs were laid out and
    // rasterised at the *native* pointsize and simply clipped into the smaller
    // bitmap (overflowing text lost its right/bottom). When the cap shrank the
    // bitmap, scale the pointsize (and padding) by the same factor so layout and
    // glyphs shrink together into the capped box.
    //
    // Callers pass the *native* (pre-cap) box (`native_bitmap_size`) and the
    // cap is applied here, so the layout below grows from the pre-cap layer
    // box: deriving it from the already-capped dims made any text measured
    // at the native pointsize look oversized and shrink twice. Scale by
    // capped-box / layout-box from that native layout.
    let native_scale =
        ((width as f64 / native_w as f64).min(height as f64 / native_h as f64)).clamp(0.0, 1.0);
    let mut scaled_style = style.clone();
    // Substitute the default for a zero/non-finite pointsize consistently:
    // `text_px_scale` already renders those at `DEFAULT_POINT_SIZE`, but the
    // style kept the invalid value and skipped the cap scaling below.
    if !(scaled_style.pointsize.is_finite() && scaled_style.pointsize > 0.0) {
        scaled_style.pointsize = DEFAULT_POINT_SIZE;
    }
    let ((layout_w, layout_h), _) = grow_text_box(
        &FontMetrics::new(font, scaled_style.pointsize),
        text,
        &scaled_style,
        (native_w as f32, native_h as f32),
    );
    let layout_scale =
        if layout_w.is_finite() && layout_h.is_finite() && layout_w > 0.0 && layout_h > 0.0 {
            ((width as f64 / layout_w as f64).min(height as f64 / layout_h as f64)).clamp(0.0, 1.0)
        } else {
            1.0
        };
    let cap_scale = native_scale.min(layout_scale) as f32;
    // Apply the shrink outside the `text_px_scale` clamp (see
    // `FontMetrics::with_cap_scale`): the style pointsize is still scaled
    // for padding/layout bookkeeping, but the actual glyph scale is the
    // clamped native scale times this factor.
    let base_pointsize = scaled_style.pointsize;
    let cap_factor = if cap_scale < 1.0 { cap_scale } else { 1.0 };
    if cap_scale < 1.0 && scaled_style.pointsize.is_finite() && scaled_style.pointsize > 0.0 {
        scaled_style.pointsize *= cap_scale;
        scaled_style.padding *= cap_scale;
    }
    let style = &scaled_style;
    let metrics = FontMetrics::with_cap_scale(font, base_pointsize, cap_factor);
    let scaled = font.as_scaled(metrics.scale);
    // Total rasterized-pixel budget for this `rasterize` call, shared by
    // every glyph blit below (see `blit`): a pathological string (millions
    // of zero-advance combining marks over one spot) must not rasterize
    // unboundedly just because each individual glyph is small.
    let mut raster_budget: u64 = MAX_TOTAL_RASTER_PIXELS;
    let mut outline_cache = OutlineCache::default();
    for line in layout_text(&metrics, text, (width as f32, height as f32), style) {
        let mut x = line.x;
        let mut prev: Option<ab_glyph::GlyphId> = None;
        for c in line.text.chars() {
            if let Some(fb) = fallback_font_for(font, c) {
                // The scene's font lacks this glyph (CJK): draw it from a system font.
                let fscale = PxScale::from(text_px_scale(fb, base_pointsize) * cap_factor);
                let fs = fb.as_scaled(fscale);
                let id = fs.glyph_id(c);
                prev = None;
                let glyph = id.with_scale_and_position(fscale, point(x, line.baseline));
                let adv = fs.h_advance(id);
                x += adv;
                // Budget exhausted: skip the outline parse/raster entirely
                // (for zero-advance repeats and for advancing glyphs alike):
                // `outline_glyph` itself parses the outline curves, so
                // checking only in `blit` still paid that per glyph.
                if raster_budget == 0 {
                    continue;
                }
                if let Some(outlined) =
                    cached_outline_glyph(fb, glyph, &mut outline_cache, &mut raster_budget)
                {
                    blit(
                        &mut bitmap,
                        &outlined.outlined,
                        outlined.curve_count,
                        &mut raster_budget,
                    );
                }
                continue;
            }
            let id = scaled.glyph_id(c);
            if let Some(p) = prev {
                x += scaled.kern(p, id);
            }
            prev = Some(id);
            let glyph = id.with_scale_and_position(metrics.scale, point(x, line.baseline));
            let adv = scaled.h_advance(id);
            x += adv;
            // Budget exhausted: skip the outline parse for every glyph —
            // zero-advance repeats, kern-cancelled repeats (`adv + kern ==
            // 0`, the pen never moved), and plain advancing glyphs alike.
            // The pen advance above is already applied, so layout is
            // unaffected; only the (already unaffordable) raster is skipped.
            if raster_budget == 0 {
                continue;
            }
            let Some(outlined) =
                cached_outline_glyph(font, glyph, &mut outline_cache, &mut raster_budget)
            else {
                continue;
            };
            blit(
                &mut bitmap,
                &outlined.outlined,
                outlined.curve_count,
                &mut raster_budget,
            );
        }
    }
    bitmap
}

/// Total rasterized pixels one [`rasterize`] call may plot across all
/// glyphs (about 4x the largest bitmap area, for legitimately overlapping
/// glyphs). Charged per glyph by its *intersection* with the bitmap, so a
/// glyph mostly outside the bitmap costs only its visible part.
pub const MAX_TOTAL_RASTER_PIXELS: u64 = 64_000_000;

/// Cache key for a memoised outline parse: (font identity, glyph id,
/// scale, pen position). Position is part of the key because the parsed
/// outline is translated by it (subpixel coverage differs).
type OutlineCacheKey = (usize, u32, u32, u32, u32, u32);

/// Per-`rasterize` outline cache with retained-curve byte accounting:
/// the entry cap alone let thousands of composite-expanded glyphs
/// retain unbounded curve memory for the call's duration.
#[derive(Default)]
struct OutlineCache {
    /// `None` entries are negative-cache rejections (expansion bomb,
    /// missing outline, over the curve cap): without them every repeat
    /// of a rejected glyph within one rasterize re-paid the full
    /// parse (or the raw-table expansion walk) per occurrence.
    map: HashMap<OutlineCacheKey, Option<Rc<CachedOutline>>>,
    bytes: usize,
}

/// A cached outline plus its curve-segment count: `OutlinedGlyph` does
/// not expose its curves, but every `blit` replays them through the
/// rasterizer, so the count travels with the cached value to charge
/// each draw (cache hits included) for the replay.
struct CachedOutline {
    outlined: OutlinedGlyph,
    curve_count: usize,
}

/// Curve segments one glyph outline may expand to (composite components
/// included) before it is skipped: legitimate CJK-class glyphs stay far
/// below this; a crafted composite table expands past it immediately.
const MAX_OUTLINE_CURVES: usize = 16_384;
/// Retained outline-curve bytes one `rasterize` call may cache.
const MAX_OUTLINE_CACHE_BYTES: usize = 64 * 1024 * 1024;
/// Flat parse-attempt charge drained from the raster budget on every
/// cache-miss `outline()` call (on top of the per-point curve cost), so
/// rejected/fully-outside glyphs cannot parse unboundedly for free.
const OUTLINE_PARSE_BASE_COST: u64 = 64;

/// Expanded composite-component nodes one glyph's `glyf` component tree
/// may touch before the outline parse is refused outright.
const MAX_EXPANDED_GLYPH_COMPONENTS: usize = 1024;
/// Expanded outline points one glyph may touch (simple-glyph point
/// counts summed per component reference): a single simple glyph can
/// declare 65535 points in a few hundred bytes, which the node count
/// alone never sees. 16384 aligns with [`MAX_OUTLINE_CURVES`], past
/// which the post-parse cap rejects the outline anyway.
const MAX_EXPANDED_GLYPH_POINTS: usize = 16_384;

fn sfnt_be_u16(data: &[u8], at: usize) -> Option<u16> {
    let b = data.get(at..at + 2)?;
    Some(u16::from_be_bytes([b[0], b[1]]))
}

fn sfnt_be_u32(data: &[u8], at: usize) -> Option<u32> {
    let b = data.get(at..at + 4)?;
    Some(u32::from_be_bytes([b[0], b[1], b[2], b[3]]))
}

/// `(offset, end)` of an sfnt table in a raw face slice, bounds-checked.
/// `None` for anything unrecognised (CFF faces without the table,
/// malformed directories) — callers fail open to the post-parse curve
/// cap.
/// `sfnt_table_range_at` for the face starting at `base` (TTC face offsets
/// are absolute from the file start). Duplicate records resolve LAST
/// wins, mirroring ttf-parser's `collect_tables` (each record
/// overwrites the previous assignment): a crafted first `glyf` record
/// pointing at a benign table must not shadow the last record the
/// parser actually parses outlines from.
fn sfnt_table_range_at(data: &[u8], base: usize, tag: &[u8; 4]) -> Option<(usize, usize)> {
    if base == 0 && data.get(..4) == Some(b"ttcf".as_slice()) {
        return None;
    }
    let num_tables = sfnt_be_u16(data, base.checked_add(4)?)? as usize;
    let mut found: Option<(usize, usize)> = None;
    let mut seen = false;
    for i in 0..num_tables {
        let rec = base.checked_add(12)?.checked_add(i.checked_mul(16)?)?;
        let Some(rec_tag) = data.get(rec..rec + 4) else {
            break;
        };
        if rec_tag != tag {
            continue;
        }
        seen = true;
        found = None;
        let (Some(off), Some(len)) = (sfnt_be_u32(data, rec + 8), sfnt_be_u32(data, rec + 12))
        else {
            continue;
        };
        let (off, len) = (off as usize, len as usize);
        if let Some(end) = off.checked_add(len) {
            if end <= data.len() {
                found = Some((off, end));
            }
        }
    }
    if seen {
        found
    } else {
        None
    }
}

/// Whether `glyph_id`'s composite expansion in the raw `glyf` table
/// exceeds [`MAX_EXPANDED_GLYPH_COMPONENTS`] visited component nodes —
/// checked *before* `font.outline()` expands the tree, since a small
/// crafted composite DAG (`A` contains `B` twice, `B` contains `C`
/// twice, …) expands exponentially while the file stays tiny, and the
/// post-parse curve-count cap only fires after that work is paid.
/// `ab_glyph` exposes no component metadata (`Font::glyph_bounds` is
/// layout bounds, not outline components), so the count comes from the
/// raw face tables (`head`/`maxp`/`loca`/`glyf`); any table shape this
/// cannot read (CFF outlines, TTC faces, malformed offsets) fails open
/// to the existing post-parse caps. The visit counter bounds the check
/// itself, cycles included.
fn glyph_expansion_exceeds_cap(data: &[u8], glyph_id: u32) -> bool {
    // Every face of a TTC container is checked (bounded at 64 faces,
    // mirroring `font_faces_from_bytes`): `font_data()` yields the
    // whole container without the face index, so a bomb in any face's
    // same-id glyph refuses the parse — conservative, and legit faces
    // sharing a glyph id never approach the caps.
    let mut bases: Vec<usize> = Vec::new();
    if data.get(..4) == Some(b"ttcf".as_slice()) {
        let num_faces = sfnt_be_u32(data, 8).unwrap_or(0).min(64) as usize;
        for i in 0..num_faces {
            if let Some(off) = sfnt_be_u32(data, 12 + 4 * i) {
                bases.push(off as usize);
            }
        }
        if bases.is_empty() {
            return false;
        }
    } else {
        bases.push(0);
    }
    bases
        .iter()
        .any(|&base| glyph_expansion_exceeds_cap_in_face(data, base, glyph_id))
}

fn glyph_expansion_exceeds_cap_in_face(data: &[u8], base: usize, glyph_id: u32) -> bool {
    let Some((glyf_off, glyf_end)) = sfnt_table_range_at(data, base, b"glyf") else {
        // No glyf table: a CFF face bounds its charstring expansion
        // instead (see `cff_expansion_exceeds_cap`).
        return match sfnt_table_range_at(data, base, b"CFF ") {
            Some((cff_off, cff_end)) => {
                cff_expansion_exceeds_cap(&data[cff_off..cff_end], glyph_id)
            }
            None => false,
        };
    };
    let Some((loca_off, loca_end)) = sfnt_table_range_at(data, base, b"loca") else {
        return false;
    };
    let Some((head_off, _)) = sfnt_table_range_at(data, base, b"head") else {
        return false;
    };
    let Some((maxp_off, _)) = sfnt_table_range_at(data, base, b"maxp") else {
        return false;
    };
    let Some(num_glyphs) = sfnt_be_u16(data, maxp_off + 4) else {
        return false;
    };
    if num_glyphs == 0 || glyph_id >= num_glyphs as u32 {
        return false;
    }
    let loc_format = sfnt_be_u16(data, head_off + 50).map(|v| v as i16);
    let glyph_range = |gid: u32| -> Option<(usize, usize)> {
        // Mirror the parser's loca table: entries must lie inside the
        // declared `loca` table and the glyph id inside `numGlyphs`.
        // Reading past either (into whatever table follows) invented
        // glyph ranges the parser never sees — charging expansion for
        // bytes that are not glyph data at all.
        if gid >= num_glyphs as u32 {
            return None;
        }
        let (a, b) = match loc_format {
            Some(0) => {
                let at0 = loca_off.checked_add(2usize.checked_mul(gid as usize)?)?;
                let at1 = at0.checked_add(2)?;
                if at1.checked_add(2)? > loca_end {
                    return None;
                }
                (
                    sfnt_be_u16(data, at0)? as usize * 2,
                    sfnt_be_u16(data, at1)? as usize * 2,
                )
            }
            Some(1) => {
                let at0 = loca_off.checked_add(4usize.checked_mul(gid as usize)?)?;
                let at1 = at0.checked_add(4)?;
                if at1.checked_add(4)? > loca_end {
                    return None;
                }
                (
                    sfnt_be_u32(data, at0)? as usize,
                    sfnt_be_u32(data, at1)? as usize,
                )
            }
            _ => return None,
        };
        let start = glyf_off.checked_add(a)?;
        let end = glyf_off.checked_add(b)?;
        if start > end || end > glyf_end {
            return None;
        }
        Some((start, end))
    };
    let mut visited = 0usize;
    // Component references *pushed* so far (root included): bounding
    // pushes, not just pops, caps the stack itself — one glyph record
    // can carry length/4 components, so counting only on pop let the
    // stack grow by that many entries per visited glyph (unbounded
    // allocation in the pre-check itself) before the pop cap fired.
    let mut pushed = 1usize;
    let mut expanded_points = 0usize;
    let mut stack = vec![glyph_id];
    while let Some(gid) = stack.pop() {
        visited += 1;
        if visited > MAX_EXPANDED_GLYPH_COMPONENTS {
            return true;
        }
        let Some((start, end)) = glyph_range(gid) else {
            continue;
        };
        if end.saturating_sub(start) < 10 {
            continue;
        }
        let contours = sfnt_be_u16(data, start).map(|v| v as i16);
        match contours {
            // Simple glyph: charge its point count (last endPt + 1) per
            // reference, so a 65535-point glyph referenced repeatedly
            // expands past the bound in the pre-check, not after parse.
            // The charge mirrors ttf-parser's `points_total = last + 1`:
            // its endpoints iterator saturates on non-monotonic endPts
            // and the point iterator stops after `points_total`
            // points, so a non-monotonic array cannot make the parser
            // emit more points than the last endpoint charges here.
            // The endpoints array must lie inside this glyph's own
            // range: the parser rejects a truncated array outright, so
            // refuse rather than charge a value read from whatever
            // glyph/table bytes follow.
            Some(c) if c > 0 => {
                let n = c as usize;
                let array_len = n
                    .checked_mul(2)
                    .and_then(|b| b.checked_add(10))
                    .unwrap_or(usize::MAX);
                if array_len > end.saturating_sub(start) {
                    return true;
                }
                if let Some(last) = sfnt_be_u16(data, start + 10 + 2 * (n - 1)) {
                    expanded_points = expanded_points.saturating_add(last as usize + 1);
                    if expanded_points > MAX_EXPANDED_GLYPH_POINTS {
                        return true;
                    }
                }
            }
            Some(c) if c < 0 => {}
            _ => continue,
        }
        // Composite glyph: walk component records (flags, glyph id, args,
        // optional scale), pushing each referenced glyph for expansion.
        // Consumption mirrors ttf-parser's composite iterator exactly
        // (the parser `ab_glyph` actually expands through), not the
        // spec text: argument bytes are read only when
        // ARGS_ARE_XY_VALUES (0x0002) is set — word args (0x0001) 4
        // bytes, byte args 2 — and point-number arguments (0x0002
        // clear) consume nothing, so the next record starts right
        // after the glyph id. Always consuming 2/4 argument bytes
        // desynced this walk from the parser on XY-clear records: the
        // parser's next component (a nested composite bomb) sat at
        // the offset this walk skipped as "arguments". Scale-flag
        // precedence likewise mirrors the iterator: two-by-two
        // (0x0080, 8 bytes) wins over x-and-y scale (0x0040, 4) over
        // uniform scale (0x0008, 2) when several bits are set. A
        // record extending past the glyph end is dropped by the
        // parser (its stream read fails and the component is never
        // yielded), so it is not pushed here either.
        if !matches!(contours, Some(c) if c < 0) {
            continue;
        }
        let mut p = start + 10;
        loop {
            let Some(record_end) = p.checked_add(4).filter(|e| *e <= end) else {
                break;
            };
            let (Some(flags), Some(comp)) = (sfnt_be_u16(data, p), sfnt_be_u16(data, p + 2)) else {
                break;
            };
            let args_len = if flags & 0x0002 == 0 {
                0
            } else if flags & 0x0001 != 0 {
                4
            } else {
                2
            };
            let scale_len = if flags & 0x0080 != 0 {
                8
            } else if flags & 0x0040 != 0 {
                4
            } else if flags & 0x0008 != 0 {
                2
            } else {
                0
            };
            let total = 4 + args_len + scale_len;
            if record_end.checked_add(total - 4).is_none_or(|e| e > end) {
                break;
            }
            pushed += 1;
            if pushed > MAX_EXPANDED_GLYPH_COMPONENTS {
                return true;
            }
            stack.push(comp as u32);
            p += total;
            if flags & 0x0020 == 0 {
                break;
            }
        }
    }
    false
}

/// One CFF INDEX: entry byte ranges (absolute in the CFF table) plus
/// the offset just past the index. Malformed shapes (non-monotonic or
/// out-of-table offsets) fail closed to `None` (callers fail open).
fn cff_index_entries(data: &[u8], start: usize) -> Option<(Vec<(usize, usize)>, usize)> {
    let count = sfnt_be_u16(data, start)? as usize;
    let offsets_start = start.checked_add(3)?;
    if count == 0 {
        return Some((Vec::new(), start.checked_add(2)?));
    }
    let off_size = *data.get(offsets_start - 1)? as usize;
    if !(1..=4).contains(&off_size) {
        return None;
    }
    let data_start = offsets_start.checked_add((count + 1).checked_mul(off_size)?)?;
    let read_off = |i: usize| -> Option<usize> {
        let at = offsets_start.checked_add(i.checked_mul(off_size)?)?;
        let mut v = 0usize;
        for k in 0..off_size {
            v = (v << 8) | *data.get(at + k)? as usize;
        }
        Some(v)
    };
    let mut entries = Vec::with_capacity(count);
    let mut prev = read_off(0)?;
    if prev == 0 {
        return None;
    }
    for i in 0..count {
        let next = read_off(i + 1)?;
        if next < prev {
            return None;
        }
        let s = data_start.checked_add(prev - 1)?;
        let e = data_start.checked_add(next - 1)?;
        if e > data.len() {
            return None;
        }
        entries.push((s, e));
        prev = next;
    }
    let end = data_start.checked_add(prev - 1)?;
    if end > data.len() {
        return None;
    }
    Some((entries, end))
}

/// One DICT/Type2 number at `*i` (both encodings share these ranges),
/// advancing `*i` past it.
fn cff_number(data: &[u8], i: &mut usize) -> Option<f64> {
    let b = *data.get(*i)?;
    match b {
        28 => {
            let bytes = data.get(*i + 1..*i + 3)?;
            let v = i16::from_be_bytes([bytes[0], bytes[1]]) as f64;
            *i += 3;
            Some(v)
        }
        32..=246 => {
            *i += 1;
            Some(b as f64 - 139.0)
        }
        247..=250 => {
            let n = *data.get(*i + 1)? as f64;
            *i += 2;
            Some((b - 247) as f64 * 256.0 + n + 108.0)
        }
        251..=254 => {
            let n = *data.get(*i + 1)? as f64;
            *i += 2;
            Some(-((b - 251) as f64 * 256.0 + n + 108.0))
        }
        255 => {
            let bytes = data.get(*i + 1..*i + 5)?;
            let v = i32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]) as f64 / 65536.0;
            *i += 5;
            Some(v)
        }
        _ => None,
    }
}

/// Top DICT scan: `(CharStrings offset, Private DICT (size, offset), is_cid)`.
fn cff_top_dict(data: &[u8]) -> Option<(Option<usize>, Option<(usize, usize)>, bool)> {
    let mut operands: Vec<f64> = Vec::new();
    let mut charstrings = None;
    let mut private = None;
    let mut cid = false;
    let mut i = 0usize;
    while i < data.len() {
        let b = data[i];
        if b == 12 {
            let op2 = *data.get(i + 1)?;
            if op2 == 30 {
                cid = true; // ROS: CID-keyed font
            }
            i += 2;
            operands.clear();
        } else if b <= 21 {
            match b {
                17 => {
                    charstrings = operands.last().filter(|v| **v >= 0.0).map(|v| *v as usize);
                }
                18 if operands.len() >= 2 => {
                    let (size, off) = (operands[0], operands[1]);
                    if size >= 0.0 && off >= 0.0 {
                        private = Some((size as usize, off as usize));
                    }
                }
                _ => {}
            }
            i += 1;
            operands.clear();
        } else {
            operands.push(cff_number(data, &mut i)?);
        }
    }
    Some((charstrings, private, cid))
}

/// Private DICT scan: the `Subrs` offset (op 19), if present.
fn cff_private_subrs(data: &[u8]) -> Option<usize> {
    let mut operands: Vec<f64> = Vec::new();
    let mut subrs = None;
    let mut i = 0usize;
    while i < data.len() {
        let b = data[i];
        if b == 12 {
            let _ = data.get(i + 1)?;
            i += 2;
            operands.clear();
        } else if b <= 21 {
            if b == 19 {
                subrs = operands.last().filter(|v| **v >= 0.0).map(|v| *v as usize);
            }
            i += 1;
            operands.clear();
        } else {
            operands.push(cff_number(data, &mut i)?);
        }
    }
    subrs
}

/// Token scan of one Type2 charstring: operator count plus subroutine
/// calls `(is_local, raw_index_operand)`. The operand stack is tracked
/// only up to call sites (the index is the stack top at the call op);
/// path operators clear it, calls leave the rest for the subr.
struct CffScan {
    ops: usize,
    calls: Vec<(bool, f64)>,
}

fn cff_scan_charstring(cs: &[u8]) -> CffScan {
    let mut scan = CffScan {
        ops: 0,
        calls: Vec::new(),
    };
    let mut stack: Vec<f64> = Vec::new();
    let mut i = 0usize;
    while i < cs.len() {
        let b = cs[i];
        if b == 28 || b >= 32 {
            match cff_number(cs, &mut i) {
                Some(v) => stack.push(v),
                None => break,
            }
            continue;
        }
        match b {
            10 | 29 => {
                scan.ops += 1;
                if let Some(v) = stack.pop() {
                    scan.calls.push((b == 10, v));
                }
                i += 1;
            }
            11 | 14 => {
                scan.ops += 1;
                break;
            }
            12 => {
                scan.ops += 1;
                i += 2;
                stack.clear();
            }
            _ => {
                scan.ops += 1;
                i += 1;
                stack.clear();
            }
        }
    }
    scan
}

fn cff_subr_bias(count: usize) -> f64 {
    // Mirrors ttf-parser `calc_subroutine_bias`.
    if count < 1240 {
        107.0
    } else if count < 33_900 {
        1131.0
    } else {
        32768.0
    }
}

/// Whether expanding `glyph_id`'s CFF charstring (with local/global
/// subroutine calls, depth-capped at ttf-parser's nesting limit of 10)
/// exceeds the expanded-ops/visits bound or carries an oversized
/// charstring — checked before `outline()` executes the charstring
/// interpreter, whose subroutine DAG expands exponentially from a
/// tiny table otherwise. CID fonts' per-FD local subroutines are not
/// resolved here (their calls count as leaf visits; the glyph
/// charstring length cap and global subroutines still bound them).
fn cff_expansion_exceeds_cap(cff: &[u8], glyph_id: u32) -> bool {
    const MAX_CFF_CHARSTRING_BYTES: usize = 64 * 1024;
    const MAX_CFF_EXPANDED_OPS: u64 = 65_536;
    const MAX_CFF_EXPANDED_VISITS: u64 = 4096;
    let Some(&hdr_size) = cff.get(2) else {
        return false;
    };
    let hdr_size = hdr_size as usize;
    if hdr_size < 4 || hdr_size > cff.len() {
        return false;
    }
    let Some((_, after_name)) = cff_index_entries(cff, hdr_size) else {
        return false;
    };
    let Some((top_dicts, after_top)) = cff_index_entries(cff, after_name) else {
        return false;
    };
    let Some((_, after_strings)) = cff_index_entries(cff, after_top) else {
        return false;
    };
    let Some((global_ranges, _)) = cff_index_entries(cff, after_strings) else {
        return false;
    };
    let Some(&(td_s, td_e)) = top_dicts.first() else {
        return false;
    };
    let Some((charstrings_off, private, cid)) = cff_top_dict(&cff[td_s..td_e]) else {
        return false;
    };
    let Some(charstrings_off) = charstrings_off else {
        return false;
    };
    let Some((charstrings, _)) = cff_index_entries(cff, charstrings_off) else {
        return false;
    };
    let Some(&(cs_s, cs_e)) = charstrings.get(glyph_id as usize) else {
        return false;
    };
    let glyph_cs = &cff[cs_s..cs_e];
    if glyph_cs.len() > MAX_CFF_CHARSTRING_BYTES {
        return true;
    }
    let glyph_scan = cff_scan_charstring(glyph_cs);
    // Local subroutines (non-CID only; see the doc comment).
    let local_ranges: Vec<(usize, usize)> = if cid {
        Vec::new()
    } else {
        match private.and_then(|(size, off)| {
            let dict = cff.get(off..off.checked_add(size)?)?;
            let sub_off = cff_private_subrs(dict)?;
            cff_index_entries(cff, off.checked_add(sub_off)?).map(|(v, _)| v)
        }) {
            Some(v) => v,
            None => Vec::new(),
        }
    };
    let local_scans: Vec<CffScan> = local_ranges
        .iter()
        .map(|&(s, e)| cff_scan_charstring(&cff[s..e]))
        .collect();
    let global_scans: Vec<CffScan> = global_ranges
        .iter()
        .map(|&(s, e)| cff_scan_charstring(&cff[s..e]))
        .collect();
    let resolve = |is_local: bool, raw: f64| -> Option<&CffScan> {
        let scans = if is_local {
            &local_scans
        } else {
            &global_scans
        };
        let biased = raw + cff_subr_bias(scans.len());
        if biased < 0.0 || biased.fract() != 0.0 {
            return None;
        }
        scans.get(biased as usize)
    };
    let mut expanded_ops: u64 = 0;
    let mut visits: u64 = 0;
    let mut stack: Vec<(&CffScan, u8)> = vec![(&glyph_scan, 0)];
    while let Some((scan, depth)) = stack.pop() {
        expanded_ops = expanded_ops.saturating_add(scan.ops as u64);
        if expanded_ops > MAX_CFF_EXPANDED_OPS {
            return true;
        }
        for &(is_local, raw) in &scan.calls {
            visits += 1;
            if visits > MAX_CFF_EXPANDED_VISITS {
                return true;
            }
            if depth >= 10 {
                continue;
            }
            if let Some(sub) = resolve(is_local, raw) {
                stack.push((sub, depth + 1));
            }
        }
    }
    false
}

/// `font.outline_glyph(glyph)` memoised per glyph+size+position within
/// one `rasterize` call: `outline_glyph` re-parses the glyph curves on
/// every call, so zero-advance repeats (combining marks stacked on one
/// spot — the pathological case the raster budget bounds) and other
/// same-position repeats paid a full parse each time even when the
/// raster itself was about to be skipped as budget-exhausted or
/// fully outside the bitmap. The cache is capped by retained curve
/// bytes; past the cap glyphs parse as before. Every cache-miss parse
/// drains `budget` by an estimate of its cost (base + curve points),
/// including attempts whose glyph `blit` then rejects (fully outside,
/// or over the remaining pixel budget) — those used to parse for free
/// on every advancing repeat. Composite-expanded outlines over
/// [`MAX_OUTLINE_CURVES`] segments are skipped outright.
fn cached_outline_glyph<F: Font>(
    font: &F,
    glyph: ab_glyph::Glyph,
    cache: &mut OutlineCache,
    budget: &mut u64,
) -> Option<Rc<CachedOutline>> {
    let key: OutlineCacheKey = (
        font as *const F as usize,
        glyph.id.0 as u32,
        glyph.scale.x.to_bits(),
        glyph.scale.y.to_bits(),
        glyph.position.x.to_bits(),
        glyph.position.y.to_bits(),
    );
    if let Some(outlined) = cache.map.get(&key) {
        return outlined.clone();
    }
    if *budget == 0 {
        return None;
    }
    // Records a rejection in the negative cache (flat entry charge),
    // once per glyph id: repeats return from the map above without
    // re-walking the expansion check or re-parsing the outline. Each
    // rejection site returns immediately after invoking this.
    macro_rules! cache_rejection {
        () => {
            if cache.map.len() < 8192 && cache.bytes.saturating_add(128) <= MAX_OUTLINE_CACHE_BYTES
            {
                cache.bytes = cache.bytes.saturating_add(128);
                cache.map.insert(key, None);
            }
        };
    }
    // Pre-outline component bound: refuse composite-expansion bombs
    // before `outline()` pays the expansion (see
    // `glyph_expansion_exceeds_cap`). The concrete fonts used here
    // (`FontVec`/`FontRef`) implement `font_data()` over the raw face.
    if glyph_expansion_exceeds_cap(font.font_data(), glyph.id.0 as u32) {
        *budget = budget.saturating_sub(OUTLINE_PARSE_BASE_COST);
        cache_rejection!();
        return None;
    }
    let Some(outline) = font.outline(glyph.id) else {
        *budget = budget.saturating_sub(OUTLINE_PARSE_BASE_COST);
        cache_rejection!();
        return None;
    };
    let curve_points: usize = outline
        .curves
        .iter()
        .map(|curve| match curve {
            OutlineCurve::Line(..) => 2usize,
            OutlineCurve::Quad(..) => 3,
            OutlineCurve::Cubic(..) => 4,
        })
        .sum();
    *budget = budget.saturating_sub(OUTLINE_PARSE_BASE_COST.saturating_add(curve_points as u64));
    let curve_count = outline.curves.len();
    if curve_count > MAX_OUTLINE_CURVES {
        cache_rejection!();
        return None;
    }
    // Capacity-based accounting: the retained allocation is the curve
    // Vec's capacity (which the outliner may have over-allocated past
    // `len`), not its length — charging `len` under-counted every
    // entry whose capacity rounded up.
    let entry_bytes = 128usize.saturating_add(
        outline
            .curves
            .capacity()
            .saturating_mul(std::mem::size_of::<OutlineCurve>()),
    );
    let scale_factor = font.as_scaled(glyph.scale).scale_factor();
    let outlined = CachedOutline {
        outlined: OutlinedGlyph::new(glyph, outline, scale_factor),
        curve_count,
    };
    let rc = Rc::new(outlined);
    if cache.map.len() < 8192 && cache.bytes.saturating_add(entry_bytes) <= MAX_OUTLINE_CACHE_BYTES
    {
        cache.bytes = cache.bytes.saturating_add(entry_bytes);
        cache.map.insert(key, Some(rc.clone()));
    }
    Some(rc)
}

/// Adds an outlined glyph's coverage into the bitmap's alpha channel.
fn blit(
    bitmap: &mut TextBitmap,
    outlined: &ab_glyph::OutlinedGlyph,
    curve_count: usize,
    budget: &mut u64,
) {
    let (width, height) = (bitmap.width, bitmap.height);
    let bounds = outlined.px_bounds();
    // Intersect the glyph bounds with the bitmap rect *before* `draw` rasterises:
    // `draw` iterates every pixel of the glyph bounds even when the glyph sits
    // fully outside (or astronomically far out via a huge pen position), and the
    // per-pixel callback skip does not bound that work. Fully-outside glyphs are
    // dropped here. A partially-outside glyph is charged its *full* bounds
    // against the total budget (below), because that is the work `draw`
    // actually performs; a glyph whose full bounds exceed the remaining
    // budget is skipped rather than rasterized unboundedly.
    {
        let (min_x, min_y) = (bounds.min.x as f64, bounds.min.y as f64);
        let (max_x, max_y) = (bounds.max.x as f64, bounds.max.y as f64);
        if !min_x.is_finite() || !min_y.is_finite() || !max_x.is_finite() || !max_y.is_finite() {
            return;
        }
        let ix0 = min_x.max(0.0);
        let iy0 = min_y.max(0.0);
        let ix1 = max_x.min(width as f64);
        let iy1 = max_y.min(height as f64);
        if ix1 <= ix0 || iy1 <= iy0 {
            return;
        }
        if *budget == 0 {
            return;
        }
        // Charge the *full* pixel bounds, not just the intersection:
        // `outlined.draw` rasterizes (and iterates) every pixel inside
        // `px_bounds` — the closure only skips out-of-bitmap writes, it
        // does not bound the rasterizer's work. Charging the intersection
        // let a glyph with astronomical bounds but a 1px visible corner
        // force unbounded draw iterations for a 1px charge. With the full
        // bounds charged (and the glyph skipped when they exceed the
        // remaining budget), total draw work per `rasterize` call is
        // bounded by the budget. Fully-outside glyphs already returned
        // above without charging or drawing.
        let full_area = (max_x - min_x).ceil() * (max_y - min_y).ceil();
        if !(full_area >= 0.0) || full_area > *budget as f64 {
            return;
        }
        // Per-draw curve-replay charge: `draw` replays every curve
        // segment through the rasterizer on every blit, cache hits
        // included (the parse charge in `cached_outline_glyph` is
        // once per miss), and scanline filling touches each segment
        // per row of the glyph bounds. Charge curves × height rows
        // (plus the pixel area): without the row factor, a repeated
        // glyph with many curves but a tiny pixel box replayed
        // unboundedly for the price of its pixels alone.
        let rows = (max_y - min_y).ceil().clamp(0.0, u64::MAX as f64) as u64;
        let charge = (full_area as u64)
            .max(1)
            .saturating_add((curve_count as u64).saturating_mul(rows));
        if charge > *budget {
            return;
        }
        *budget = budget.saturating_sub(charge);
    }
    outlined.draw(|gx, gy, coverage| {
        let px = bounds.min.x as i64 + gx as i64;
        let py = bounds.min.y as i64 + gy as i64;
        if px < 0 || py < 0 || px >= width as i64 || py >= height as i64 {
            return;
        }
        let idx = ((py as u32 * width + px as u32) * 4 + 3) as usize;
        let a = (coverage.clamp(0.0, 1.0) * 255.0).round() as u16;
        bitmap.rgba[idx] = (bitmap.rgba[idx] as u16 + a).min(255) as u8;
    });
}

/// CJK-capable system fonts tried, in order, for characters a scene's font lacks.
const CJK_FALLBACK_FONTS: &[&str] = &[
    "/System/Library/Fonts/ヒラギノ角ゴシック W3.ttc",
    "/System/Library/Fonts/Hiragino Sans GB.ttc",
    "/System/Library/Fonts/Supplemental/Arial Unicode.ttf",
    "/System/Library/Fonts/PingFang.ttc",
    // Japanese first (as Hiragino on macOS), then Chinese, then Korean: none of the
    // Chinese/Japanese fonts has Hangul, so Malgun Gothic is the only Korean source.
    r"C:\Windows\Fonts\YuGothR.ttc",
    r"C:\Windows\Fonts\msyh.ttc",
    r"C:\Windows\Fonts\malgun.ttf",
    r"C:\Windows\Fonts\msgothic.ttc",
    r"C:\Windows\Fonts\simsun.ttc",
    r"C:\Windows\Fonts\seguisym.ttf",
    "/usr/share/fonts/opentype/noto/NotoSansCJK-Regular.ttc",
    "/usr/share/fonts/truetype/noto/NotoSansCJK-Regular.ttc",
];

/// Every face of a font file (`.ttc` collections included), sharing one leaked copy of
/// the bytes. Face 0 of a collection often lacks glyphs other faces carry (e.g. Hangul
/// in a later Hiragino/PingFang face), so fallback lookup must try them all.
fn font_faces_from_bytes(bytes: Vec<u8>) -> Vec<FontRef<'static>> {
    let leaked: &'static [u8] = Box::leak(bytes.into_boxed_slice());
    let mut faces = Vec::new();
    for index in 0..64u32 {
        match FontRef::try_from_slice_and_index(leaked, index) {
            Ok(face) => faces.push(face),
            Err(_) => break,
        }
    }
    faces
}

/// All faces of the `idx`th fallback font file, read from disk on first use and shared.
fn cjk_fallback_fonts(idx: usize) -> &'static [FontRef<'static>] {
    static FONTS: [std::sync::OnceLock<Vec<FontRef<'static>>>; CJK_FALLBACK_FONTS.len()] =
        [const { std::sync::OnceLock::new() }; CJK_FALLBACK_FONTS.len()];
    match FONTS.get(idx) {
        Some(slot) => slot.get_or_init(|| {
            std::fs::read(CJK_FALLBACK_FONTS[idx])
                .map_or_else(|_| Vec::new(), font_faces_from_bytes)
        }),
        None => &[],
    }
}

/// True for characters worth a fallback lookup (not whitespace, controls or ASCII).
fn wants_fallback(c: char) -> bool {
    !c.is_ascii() && !c.is_whitespace() && !c.is_control()
}

/// A system font face that has a glyph for `c`, when `font` has none.
pub(crate) fn fallback_font_for(font: &FontVec, c: char) -> Option<&'static FontRef<'static>> {
    if !wants_fallback(c) || font.glyph_id(c).0 != 0 {
        return None;
    }
    // A glyph no fallback has would otherwise read every fallback file again on each call.
    static MISSING: std::sync::Mutex<Option<std::collections::HashSet<char>>> =
        std::sync::Mutex::new(None);
    if MISSING
        .lock()
        .is_ok_and(|m| m.as_ref().is_some_and(|set| set.contains(&c)))
    {
        return None;
    }
    // Later fonts (and later faces within a collection) are only read when the earlier
    // ones lack the glyph.
    let found = (0..CJK_FALLBACK_FONTS.len())
        .flat_map(cjk_fallback_fonts)
        .find(|f| f.glyph_id(c).0 != 0);
    if found.is_none() {
        if let Ok(mut m) = MISSING.lock() {
            m.get_or_insert_with(Default::default).insert(c);
        }
    }
    found
}

/// Inputs that determine a rasterized bitmap.
#[derive(Debug, Clone, PartialEq)]
pub struct TextKey {
    pub text: String,
    pub style: TextStyle,
    pub width: u32,
    pub height: u32,
}

/// Total retained bitmap bytes one [`TextCache`] may hold across all
/// its entries (one maximum-size bitmap: 4096x4096 RGBA). The old
/// single-entry cache retained one max-size bitmap per text layer with
/// no aggregate bound beyond the per-layer 4096^2 cap.
pub const MAX_TEXT_CACHE_BYTES: usize = 64 * 1024 * 1024;

/// Retained entries one [`TextCache`] may hold, regardless of their
/// byte size: thousands of tiny-bitmap entries (script-cycled strings)
/// otherwise grew the retained key set and the linear `ensure` scan
/// without bound while staying under the byte cap.
pub const MAX_TEXT_CACHE_ENTRIES: usize = 256;

/// Retained bytes of one cache entry: the bitmap allocation
/// (capacity-based), the key's string allocations (`text` + style
/// font name), and a flat allowance for the `TextKey`/`TextBitmap`
/// values, their `String`/`Vec` headers, and the entries-vec slot.
fn text_cache_entry_bytes(key: &TextKey, bitmap: &TextBitmap) -> usize {
    bitmap
        .rgba
        .capacity()
        .saturating_add(key.text.capacity())
        .saturating_add(key.style.font.as_ref().map_or(0, |f| f.capacity()))
        .saturating_add(256)
}

/// Remembers recent rasterizations so unchanged text is never drawn
/// twice, bounded by [`MAX_TEXT_CACHE_BYTES`] of retained bitmap bytes
/// with least-recently-used eviction.
pub struct TextCache {
    /// Retained bitmaps in LRU order (most-recently-used last).
    entries: Vec<(TextKey, TextBitmap)>,
    last_key: Option<TextKey>,
    total_bytes: usize,
    cap_bytes: usize,
    renders: u32,
}

impl Default for TextCache {
    fn default() -> Self {
        Self {
            entries: Vec::new(),
            last_key: None,
            total_bytes: 0,
            cap_bytes: MAX_TEXT_CACHE_BYTES,
            renders: 0,
        }
    }
}

impl TextCache {
    /// Runs `render` only when `key` is neither the previously ensured
    /// key nor a retained cache entry. Returns `true` when the ensured
    /// bitmap differs from the previous call's (rebuilt, or switched
    /// back to a retained entry — the caller re-uploads either way).
    pub fn ensure(&mut self, key: TextKey, render: impl FnOnce(&TextKey) -> TextBitmap) -> bool {
        if self.last_key.as_ref() == Some(&key) {
            return false;
        }
        self.last_key = Some(key.clone());
        if let Some(pos) = self.entries.iter().position(|(k, _)| k == &key) {
            let entry = self.entries.remove(pos);
            self.entries.push(entry);
            return true;
        }
        let bitmap = render(&key);
        self.renders += 1;
        let entry_bytes = text_cache_entry_bytes(&key, &bitmap);
        self.total_bytes = self.total_bytes.saturating_add(entry_bytes);
        self.entries.push((key, bitmap));
        while (self.total_bytes > self.cap_bytes || self.entries.len() > MAX_TEXT_CACHE_ENTRIES)
            && self.entries.len() > 1
        {
            let (evicted_key, evicted) = &self.entries[0];
            let evicted_bytes = text_cache_entry_bytes(evicted_key, evicted);
            let (_, evicted) = self.entries.remove(0);
            drop(evicted);
            self.total_bytes = self.total_bytes.saturating_sub(evicted_bytes);
        }
        true
    }

    pub fn bitmap(&self) -> Option<&TextBitmap> {
        self.entries.last().map(|(_, bitmap)| bitmap)
    }

    /// How many times the bitmap has been rebuilt.
    pub fn render_count(&self) -> u32 {
        self.renders
    }
}

/// System fonts tried when a scene font is missing or unreadable, most preferred first.
const SYSTEM_FONT_FALLBACKS: &[&str] = &[
    "/System/Library/Fonts/Helvetica.ttc",
    "/System/Library/Fonts/SFNS.ttf",
    "/System/Library/Fonts/Supplemental/Arial.ttf",
    "/Library/Fonts/Arial.ttf",
    r"C:\Windows\Fonts\segoeui.ttf",
    r"C:\Windows\Fonts\arial.ttf",
    "/usr/share/fonts/truetype/dejavu/DejaVuSans.ttf",
    "/usr/share/fonts/TTF/DejaVuSans.ttf",
];

/// System font file for a `systemfont_<name>` value, when one is known.
fn system_font_candidates(font: &str) -> Vec<&'static str> {
    match font
        .trim()
        .to_ascii_lowercase()
        .trim_start_matches("systemfont_")
    {
        "arial" => vec![
            "/System/Library/Fonts/Supplemental/Arial.ttf",
            "/Library/Fonts/Arial.ttf",
            r"C:\Windows\Fonts\arial.ttf",
        ],
        "segoeui" | "segoe ui" => vec![r"C:\Windows\Fonts\segoeui.ttf"],
        "times" | "timesnewroman" | "times new roman" => vec![
            "/System/Library/Fonts/Supplemental/Times New Roman.ttf",
            r"C:\Windows\Fonts\times.ttf",
        ],
        "courier" | "couriernew" | "courier new" => vec![
            "/System/Library/Fonts/Supplemental/Courier New.ttf",
            r"C:\Windows\Fonts\cour.ttf",
        ],
        _ => Vec::new(),
    }
}

fn font_from_bytes(bytes: Vec<u8>) -> Option<FontVec> {
    FontVec::try_from_vec_and_index(bytes, 0).ok()
}

/// Loads the layer's font from the wallpaper VFS when it names a font file, else the first
/// readable system font.
pub fn load_font(vfs: &WeVirtualFileSystem, font: Option<&str>) -> Result<FontVec, String> {
    if let Some(name) = font.map(str::trim).filter(|f| !f.is_empty()) {
        let lower = name.to_ascii_lowercase();
        if [".ttf", ".otf", ".ttc"].iter().any(|e| lower.ends_with(e)) {
            match vfs.read_bytes(name) {
                Ok(bytes) => match font_from_bytes(bytes) {
                    Some(f) => return Ok(f),
                    None => {
                        tracing::debug!("font {name} is not a valid font file; using a system font")
                    }
                },
                Err(e) => tracing::debug!("cannot read font {name}: {e}; using a system font"),
            }
        } else {
            for path in system_font_candidates(name) {
                if let Some(f) = std::fs::read(path).ok().and_then(font_from_bytes) {
                    return Ok(f);
                }
            }
        }
    }
    SYSTEM_FONT_FALLBACKS
        .iter()
        .find_map(|p| std::fs::read(p).ok().and_then(font_from_bytes))
        .ok_or_else(|| "no usable font found".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 10 px per glyph, ascent 8, descent -2, no gap: line height 10.
    struct Fixed;
    impl TextMetrics for Fixed {
        fn advance(&self, _: char) -> f32 {
            10.0
        }
        fn ascent(&self) -> f32 {
            8.0
        }
        fn descent(&self) -> f32 {
            -2.0
        }
        fn line_gap(&self) -> f32 {
            0.0
        }
    }

    fn style(h: HAlign, v: VAlign, padding: f32) -> TextStyle {
        TextStyle {
            halign: h,
            valign: v,
            padding,
            ..TextStyle::default()
        }
    }

    /// Regression (3122339805): script text longer than the editor box is not clipped; the box
    /// grows away from the alignment.
    #[test]
    fn long_text_grows_the_box_away_from_the_alignment() {
        let box_ = (30.0, 10.0);
        let st = |h| style(h, VAlign::Center, 0.0);
        assert_eq!(
            grow_text_box(&Fixed, "abcde", &st(HAlign::Left), box_),
            ((50.0, 10.0), (10.0, 0.0))
        );
        assert_eq!(
            grow_text_box(&Fixed, "abcde", &st(HAlign::Right), box_),
            ((50.0, 10.0), (-10.0, 0.0))
        );
        assert_eq!(
            grow_text_box(
                &Fixed,
                "ab\ncd",
                &style(HAlign::Center, VAlign::Top, 0.0),
                box_
            ),
            ((30.0, 20.0), (0.0, -5.0))
        );
        assert_eq!(
            grow_text_box(&Fixed, "ab", &st(HAlign::Left), box_),
            (box_, (0.0, 0.0))
        );
    }

    #[test]
    fn measure_includes_padding_and_longest_line() {
        assert_eq!(measure_text(&Fixed, "ab\nabcd", 5.0), (50.0, 30.0));
        assert_eq!(measure_text(&Fixed, "", 0.0), (0.0, 10.0));
    }

    #[test]
    fn padding_and_box_edges_survive_non_finite_values() {
        // Infinite/NaN/negative padding behaves as no padding, not as an infinite box.
        for pad in [f32::INFINITY, f32::NAN, -4.0] {
            assert_eq!(measure_text(&Fixed, "ab", pad), (20.0, 10.0), "pad {pad}");
            let l = layout_text(
                &Fixed,
                "abc",
                (100.0, 40.0),
                &style(HAlign::Left, VAlign::Top, pad),
            );
            assert_eq!((l[0].x, l[0].baseline), (0.0, 8.0), "pad {pad}");
        }
        // A non-finite box falls back to the measured size instead of NaN offsets.
        let ((w, h), (dx, dy)) = grow_text_box(
            &Fixed,
            "abc",
            &style(HAlign::Left, VAlign::Top, 0.0),
            (f32::INFINITY, f32::NAN),
        );
        assert_eq!(((w, h), (dx, dy)), ((30.0, 10.0), (15.0, -5.0)));
        let l = layout_text(
            &Fixed,
            "abc",
            (f32::NAN, f32::INFINITY),
            &style(HAlign::Right, VAlign::Bottom, 0.0),
        );
        assert!(l[0].x.is_finite() && l[0].baseline.is_finite());
    }

    #[test]
    fn alignment_places_lines_inside_the_box() {
        let size = (100.0, 40.0);
        let l = layout_text(&Fixed, "abc", size, &style(HAlign::Left, VAlign::Top, 0.0));
        assert_eq!((l[0].x, l[0].baseline), (0.0, 8.0));

        let l = layout_text(
            &Fixed,
            "abc",
            size,
            &style(HAlign::Center, VAlign::Center, 0.0),
        );
        assert_eq!((l[0].x, l[0].baseline), (35.0, 15.0 + 8.0));

        let l = layout_text(
            &Fixed,
            "abc",
            size,
            &style(HAlign::Right, VAlign::Bottom, 0.0),
        );
        assert_eq!((l[0].x, l[0].baseline), (70.0, 30.0 + 8.0));
    }

    /// Regression (3122339805): the default padding of 32 must not push left-aligned header
    /// text out of a one-line box saved without padding.
    #[test]
    fn padding_does_not_inset_a_box_saved_without_it() {
        let size = (100.0, 10.0);
        let l = layout_text(&Fixed, "abc", size, &style(HAlign::Left, VAlign::Top, 32.0));
        assert_eq!((l[0].x, l[0].baseline), (0.0, 8.0));
        let l = layout_text(
            &Fixed,
            "abc",
            size,
            &style(HAlign::Right, VAlign::Bottom, 32.0),
        );
        assert_eq!((l[0].x, l[0].baseline), (70.0, 8.0));
        // Text wider than the horizontal slack is not pushed out either.
        let l = layout_text(
            &Fixed,
            "abcdefghi",
            (100.0, 74.0),
            &style(HAlign::Left, VAlign::Top, 32.0),
        );
        assert_eq!(l[0].x, 5.0);
    }

    /// Regression (2134765860): a box saved as text + 2 x padding insets by the padding, so a
    /// clock (padding 82) and its shadow (padding 32) right-align to the same edge.
    #[test]
    fn padding_insets_a_box_saved_with_it() {
        let right_edge = |size: (f32, f32), pad: f32| {
            let l = layout_text(
                &Fixed,
                "12:08:40",
                size,
                &style(HAlign::Right, VAlign::Center, pad),
            );
            -size.0 / 2.0 + l[0].x + l[0].width
        };
        let clock = right_edge((80.0 + 164.0, 10.0 + 164.0), 82.0);
        let shadow = right_edge((80.0 + 64.0, 10.0 + 64.0), 32.0);
        assert_eq!(clock, shadow);
        assert_eq!(clock, 40.0);
        // A box hung from its origin by alignment keeps the text on its edge.
        let hung = TextStyle {
            inset_padding: false,
            ..style(HAlign::Right, VAlign::Bottom, 32.0)
        };
        let l = layout_text(&Fixed, "abc", (94.0, 74.0), &hung);
        assert_eq!((l[0].x, l[0].baseline), (64.0, 72.0));
    }

    #[test]
    fn padding_is_capped_by_the_box() {
        let size = (100.0, 40.0);
        let l = layout_text(&Fixed, "abc", size, &style(HAlign::Left, VAlign::Top, 32.0));
        // Only 15 units of room around one 10-unit line.
        assert_eq!((l[0].x, l[0].baseline), (15.0, 23.0));
        let l = layout_text(
            &Fixed,
            "abc",
            size,
            &style(HAlign::Right, VAlign::Bottom, 32.0),
        );
        assert_eq!((l[0].x, l[0].baseline), (55.0, 23.0));
    }

    #[test]
    fn multiple_lines_stack_and_align_independently() {
        let l = layout_text(
            &Fixed,
            "a\r\nabcd",
            (100.0, 100.0),
            &style(HAlign::Right, VAlign::Top, 0.0),
        );
        assert_eq!(l.len(), 2);
        assert_eq!((l[0].x, l[0].baseline), (90.0, 8.0));
        assert_eq!((l[1].x, l[1].baseline), (60.0, 18.0));
    }

    #[test]
    fn cache_only_renders_when_the_key_changes() {
        let mut cache = TextCache::default();
        let key = |text: &str, pointsize: f32| TextKey {
            text: text.to_string(),
            style: TextStyle {
                pointsize,
                ..TextStyle::default()
            },
            width: 4,
            height: 4,
        };
        let mut calls = 0;
        let mut draw = |k: &TextKey| {
            calls += 1;
            TextBitmap::blank(k.width, k.height)
        };
        assert!(cache.ensure(key("12:00", 20.0), &mut draw));
        assert!(!cache.ensure(key("12:00", 20.0), &mut draw));
        assert!(!cache.ensure(key("12:00", 20.0), &mut draw));
        assert!(cache.ensure(key("12:01", 20.0), &mut draw));
        assert!(cache.ensure(key("12:01", 24.0), &mut draw));
        assert!(!cache.ensure(key("12:01", 24.0), &mut draw));
        assert_eq!(cache.render_count(), 3);
        assert!(cache.bitmap().is_some());
        assert_eq!(calls, 3);
    }

    #[test]
    fn round14_text_cache_switchback_and_byte_cap_eviction() {
        let key = |text: &str, w: u32, h: u32| TextKey {
            text: text.to_string(),
            style: TextStyle::default(),
            width: w,
            height: h,
        };
        let mut cache = TextCache::default();
        assert!(cache.ensure(key("a", 4, 4), |k| TextBitmap::blank(k.width, k.height)));
        assert!(cache.ensure(key("b", 8, 8), |k| TextBitmap::blank(k.width, k.height)));
        assert_eq!(cache.render_count(), 2);
        // Switching back to a retained entry signals the switch (true)
        // without re-rendering, and bitmap() is that entry again.
        assert!(cache.ensure(key("a", 4, 4), |k| TextBitmap::blank(k.width, k.height)));
        assert_eq!(cache.render_count(), 2);
        assert_eq!(cache.bitmap().map(|b| b.width), Some(4));
        // Byte cap evicts least-recently-used entries.
        let mut small = TextCache {
            cap_bytes: 100,
            ..TextCache::default()
        };
        assert!(small.ensure(key("a", 4, 4), |k| TextBitmap::blank(k.width, k.height)));
        assert!(small.ensure(key("b", 4, 4), |k| TextBitmap::blank(k.width, k.height)));
        // 64B + 64B > 100B cap: "a" was evicted, so it re-renders.
        assert!(small.ensure(key("a", 4, 4), |k| TextBitmap::blank(k.width, k.height)));
        assert_eq!(small.render_count(), 3);
    }

    #[test]
    fn round14_outline_parse_charges_budget_once_per_miss() {
        let vfs = WeVirtualFileSystem::mount(
            std::env::temp_dir(),
            std::env::temp_dir().join("truongpaper-test-core"),
        );
        let Ok(font) = load_font(&vfs, None) else {
            return;
        };
        let scale = PxScale::from(20.0);
        let glyph = font
            .as_scaled(scale)
            .glyph_id('A')
            .with_scale_and_position(scale, point(0.0, 0.0));
        let mut cache = OutlineCache::default();
        let mut budget: u64 = 1_000_000;
        let first = cached_outline_glyph(&font, glyph.clone(), &mut cache, &mut budget);
        assert!(first.is_some());
        let after_first = budget;
        assert!(after_first < 1_000_000, "parse must drain the budget");
        // Cache hit: no further parse charge.
        let second = cached_outline_glyph(&font, glyph, &mut cache, &mut budget);
        assert!(second.is_some());
        assert_eq!(budget, after_first);
    }

    /// Minimal sfnt builder: header + records (duplicate tags allowed,
    /// in order) + concatenated table data. Returns the font bytes and
    /// each table's `(offset, end)` in record order.
    fn build_sfnt(tables: &[(&[u8; 4], Vec<u8>)]) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend(0x0001_0000u32.to_be_bytes());
        out.extend((tables.len() as u16).to_be_bytes());
        out.extend([0u8; 6]);
        let header_len = 12 + 16 * tables.len();
        let mut offset = header_len;
        let mut ranges = Vec::new();
        for (tag, data) in tables {
            out.extend(tag.iter().copied());
            out.extend(0u32.to_be_bytes());
            out.extend((offset as u32).to_be_bytes());
            out.extend((data.len() as u32).to_be_bytes());
            ranges.push((offset as u32, (offset + data.len()) as u32));
            offset += data.len();
        }
        assert_eq!(out.len(), header_len);
        for (_, data) in tables {
            out.extend(data.iter().copied());
        }
        let _ = ranges;
        out
    }

    fn simple_glyph(last_end_pt: u16) -> Vec<u8> {
        let mut g = Vec::new();
        g.extend(1i16.to_be_bytes()); // numberOfContours
        g.extend([0u8; 8]); // bbox
        g.extend(last_end_pt.to_be_bytes());
        g.extend(0u16.to_be_bytes()); // instructionLength
        g
    }

    fn sfnt_with_glyf(glyf: Vec<u8>, loca_entries: &[u16]) -> Vec<u8> {
        let mut head = vec![0u8; 54];
        head[50..52].copy_from_slice(&0i16.to_be_bytes()); // short loca
        let num_glyphs = (loca_entries.len() - 1) as u16;
        let mut maxp = vec![0u8; 6];
        maxp[4..6].copy_from_slice(&num_glyphs.to_be_bytes());
        let mut loca = Vec::new();
        for e in loca_entries {
            loca.extend(e.to_be_bytes());
        }
        build_sfnt(&[
            (b"glyf", glyf),
            (b"loca", loca),
            (b"head", head),
            (b"maxp", maxp),
        ])
    }

    #[test]
    fn round16_sfnt_last_record_wins_and_glyf_points_bound() {
        // Duplicate `glyf` records: the LAST range wins (ttf-parser
        // collect semantics), fetched here via the range helper and
        // exercised end-to-end through the expansion pre-check.
        let small = simple_glyph(0);
        let bomb = simple_glyph(20_000);
        let mut head = vec![0u8; 54];
        head[50..52].copy_from_slice(&0i16.to_be_bytes());
        let mut maxp = vec![0u8; 6];
        maxp[4..6].copy_from_slice(&1u16.to_be_bytes());
        let mut loca_v = Vec::new();
        loca_v.extend(0u16.to_be_bytes());
        loca_v.extend(((small.len() / 2) as u16).to_be_bytes());
        let font = build_sfnt(&[
            (b"glyf", small.clone()),
            (b"loca", loca_v.clone()),
            (b"head", head.clone()),
            (b"maxp", maxp.clone()),
            (b"glyf", bomb.clone()),
        ]);
        // glyf ranges: first table right after header (5 records), the
        // LAST glyf record points at the bomb table.
        let bomb_off = 12 + 16 * 5 + small.len() + loca_v.len() + head.len() + maxp.len();
        assert_eq!(
            sfnt_table_range_at(&font, 0, b"glyf"),
            Some((bomb_off, bomb_off + bomb.len()))
        );
        assert!(glyph_expansion_exceeds_cap(&font, 0));
        // Simple-glyph point counts count in the expansion bound.
        let bomb_font = sfnt_with_glyf(bomb.clone(), &[0, (bomb.len() / 2) as u16]);
        assert!(glyph_expansion_exceeds_cap(&bomb_font, 0));
        let ok_font = sfnt_with_glyf(simple_glyph(100), &[0, 6]);
        assert!(!glyph_expansion_exceeds_cap(&ok_font, 0));
    }

    #[test]
    fn round16_composite_walk_args_and_scale_precedence() {
        // Component 0: MORE|XY|WORDS|SCALE(0x08)|TWO_BY_TWO(0x80) ->
        // word args (4 bytes, only read because XY is set) + two-by-two
        // scale (8 bytes, ttf-parser precedence) land exactly on
        // component 1 (gid 2, the bomb).
        let mut glyf = Vec::new();
        glyf.extend((-1i16).to_be_bytes());
        glyf.extend([0u8; 8]);
        glyf.extend(0x00abu16.to_be_bytes()); // flags
        glyf.extend(1u16.to_be_bytes()); // gid 1 (tiny simple glyph)
        glyf.extend([0u8; 4]); // word args
        glyf.extend([0u8; 8]); // two-by-two scale
        glyf.extend(0x0000u16.to_be_bytes()); // flags: last, byte args
        glyf.extend(2u16.to_be_bytes()); // gid 2 (points bomb)
        glyf.extend([0u8; 2]); // byte args
        let g0_len = glyf.len();
        let g1 = simple_glyph(0);
        let g1_len = g1.len();
        glyf.extend(g1);
        let g2 = simple_glyph(20_000);
        let g2_len = g2.len();
        glyf.extend(g2);
        let font = sfnt_with_glyf(
            glyf,
            &[
                0,
                (g0_len / 2) as u16,
                ((g0_len + g1_len) / 2) as u16,
                ((g0_len + g1_len + g2_len) / 2) as u16,
            ],
        );
        assert!(glyph_expansion_exceeds_cap(&font, 0));
        assert!(!glyph_expansion_exceeds_cap(&font, 1));
    }

    #[test]
    fn round17_composite_walk_mirrors_parser_arg_consumption() {
        // XY-clear component 0 (MORE only): ttf-parser consumes NO
        // argument bytes, so component 1 (gid 2, the points bomb)
        // starts immediately after component 0's glyph id. The old
        // always-consume-args walk skipped 2 bytes ("byte args") into
        // component 1's header and never pushed the bomb.
        let mut glyf = Vec::new();
        glyf.extend((-1i16).to_be_bytes());
        glyf.extend([0u8; 8]);
        glyf.extend(0x0020u16.to_be_bytes()); // MORE, XY clear, no scale
        glyf.extend(1u16.to_be_bytes()); // gid 1 (tiny)
        glyf.extend(0x0000u16.to_be_bytes()); // last, XY clear
        glyf.extend(2u16.to_be_bytes()); // gid 2 (points bomb)
        let g0_len = glyf.len();
        let g1 = simple_glyph(0);
        let g1_len = g1.len();
        glyf.extend(g1);
        let g2 = simple_glyph(20_000);
        let g2_len = g2.len();
        glyf.extend(g2);
        let font = sfnt_with_glyf(
            glyf,
            &[
                0,
                (g0_len / 2) as u16,
                ((g0_len + g1_len) / 2) as u16,
                ((g0_len + g1_len + g2_len) / 2) as u16,
            ],
        );
        assert!(glyph_expansion_exceeds_cap(&font, 0));
        assert!(!glyph_expansion_exceeds_cap(&font, 1));

        // XY-set components still consume their argument bytes (word
        // args on component 0, byte args on component 1) before the
        // bomb component is reached.
        let mut glyf = Vec::new();
        glyf.extend((-1i16).to_be_bytes());
        glyf.extend([0u8; 8]);
        glyf.extend(0x0023u16.to_be_bytes()); // MORE|XY|WORDS
        glyf.extend(1u16.to_be_bytes()); // gid 1 (tiny)
        glyf.extend([0u8; 4]); // word args
        glyf.extend(0x0002u16.to_be_bytes()); // XY, last
        glyf.extend(2u16.to_be_bytes()); // gid 2 (points bomb)
        glyf.extend([0u8; 2]); // byte args
        let g0_len = glyf.len();
        let g1 = simple_glyph(0);
        let g1_len = g1.len();
        glyf.extend(g1);
        let g2 = simple_glyph(20_000);
        let g2_len = g2.len();
        glyf.extend(g2);
        let font = sfnt_with_glyf(
            glyf,
            &[
                0,
                (g0_len / 2) as u16,
                ((g0_len + g1_len) / 2) as u16,
                ((g0_len + g1_len + g2_len) / 2) as u16,
            ],
        );
        assert!(glyph_expansion_exceeds_cap(&font, 0));

        // A component id outside numGlyphs is skipped by the parser's
        // loca lookup; the pre-check must not invent a range for it by
        // reading past the loca table.
        let mut glyf = Vec::new();
        glyf.extend((-1i16).to_be_bytes());
        glyf.extend([0u8; 8]);
        glyf.extend(0x0020u16.to_be_bytes()); // MORE
        glyf.extend(99u16.to_be_bytes()); // gid 99: out of range
        glyf.extend(0x0000u16.to_be_bytes());
        glyf.extend(1u16.to_be_bytes()); // gid 1 (tiny)
        let g0_len = glyf.len();
        let g1 = simple_glyph(0);
        let g1_len = g1.len();
        glyf.extend(g1);
        let font = sfnt_with_glyf(
            glyf,
            &[0, (g0_len / 2) as u16, ((g0_len + g1_len) / 2) as u16],
        );
        assert!(!glyph_expansion_exceeds_cap(&font, 0));

        // Truncated endpoints array (2 contours declared, 1 endpoint
        // inside the glyph range): the parser rejects the glyph, and
        // the pre-check must refuse instead of charging the last
        // endpoint read from the following glyph's bytes.
        let mut g0 = Vec::new();
        g0.extend(2i16.to_be_bytes()); // numberOfContours
        g0.extend([0u8; 8]);
        g0.extend(0u16.to_be_bytes()); // only endpoint 0 fits in range
        let g0_len = g0.len();
        let g1 = simple_glyph(0);
        let g1_len = g1.len();
        let mut glyf = g0;
        glyf.extend(g1);
        let font = sfnt_with_glyf(
            glyf,
            &[0, (g0_len / 2) as u16, ((g0_len + g1_len) / 2) as u16],
        );
        assert!(glyph_expansion_exceeds_cap(&font, 0));

        // One glyph record carrying thousands of components: the
        // push-count cap refuses during the walk instead of stacking
        // every component reference first.
        let mut glyf = Vec::new();
        glyf.extend((-1i16).to_be_bytes());
        glyf.extend([0u8; 8]);
        for _ in 0..3000 {
            glyf.extend(0x0020u16.to_be_bytes());
            glyf.extend(1u16.to_be_bytes());
        }
        let g0_len = glyf.len();
        let g1 = simple_glyph(0);
        let g1_len = g1.len();
        glyf.extend(g1);
        let font = sfnt_with_glyf(
            glyf,
            &[0, (g0_len / 2) as u16, ((g0_len + g1_len) / 2) as u16],
        );
        assert!(glyph_expansion_exceeds_cap(&font, 0));
    }

    #[test]
    fn round16_rejected_outlines_are_negative_cached() {
        let vfs = WeVirtualFileSystem::mount(
            std::env::temp_dir(),
            std::env::temp_dir().join("truongpaper-test-core"),
        );
        let Ok(font) = load_font(&vfs, None) else {
            return;
        };
        let scale = PxScale::from(20.0);
        let mut glyph = font
            .as_scaled(scale)
            .glyph_id('A')
            .with_scale_and_position(scale, point(0.0, 0.0));
        glyph.id = ab_glyph::GlyphId(0xFFFF);
        let mut cache = OutlineCache::default();
        let mut budget: u64 = 1_000_000;
        let first = cached_outline_glyph(&font, glyph.clone(), &mut cache, &mut budget);
        assert!(first.is_none());
        let after_first = budget;
        assert!(after_first < 1_000_000, "rejection must drain the budget");
        // Negative-cache hit: no second parse charge.
        let second = cached_outline_glyph(&font, glyph, &mut cache, &mut budget);
        assert!(second.is_none());
        assert_eq!(budget, after_first);
    }

    #[test]
    fn blank_bitmap_is_transparent_white() {
        let b = TextBitmap::blank(2, 1);
        assert_eq!(b.rgba, vec![255, 255, 255, 0, 255, 255, 255, 0]);
    }

    #[test]
    fn alignment_strings_parse_with_center_default() {
        assert_eq!(HAlign::parse(Some("Left")), HAlign::Left);
        assert_eq!(HAlign::parse(Some("right")), HAlign::Right);
        assert_eq!(HAlign::parse(None), HAlign::Center);
        assert_eq!(VAlign::parse(Some("TOP")), VAlign::Top);
        assert_eq!(VAlign::parse(Some("bottom")), VAlign::Bottom);
        assert_eq!(VAlign::parse(Some("middle")), VAlign::Center);
    }

    #[test]
    fn rasterizes_with_a_system_font_when_available() {
        let vfs = WeVirtualFileSystem::mount(
            std::env::temp_dir().join("truongpaper-text-none"),
            std::env::temp_dir().join("truongpaper-text-none-core"),
        );
        let Ok(font) = load_font(&vfs, None) else {
            return; // no system font on this machine
        };
        let style = TextStyle {
            pointsize: 24.0,
            ..TextStyle::default()
        };
        let (w, h) = bitmap_size(&font, "Hi", &style, (0.0, 0.0));
        assert!(w > 1 && h > 1);
        let bmp = rasterize(&font, "Hi", w, h, &style);
        assert!(bmp.rgba.chunks_exact(4).any(|p| p[3] > 128));
    }

    #[test]
    fn text_bitmap_uses_the_layer_box_not_the_pointsize() {
        // A text layer's texture is its scene-unit size; `pointsize` only scales the glyphs in it.
        let vfs = WeVirtualFileSystem::mount(
            std::env::temp_dir().join("tp-no-wallpaper"),
            std::env::temp_dir().join("tp-no-wallpaper-core"),
        );
        let Ok(font) = load_font(&vfs, None) else {
            return; // no system font on this machine
        };
        let small = TextStyle {
            pointsize: 10.0,
            ..TextStyle::default()
        };
        let large = TextStyle {
            pointsize: 45.0,
            ..TextStyle::default()
        };
        assert_eq!(
            bitmap_size(&font, "12:34", &small, (626.0, 366.0)),
            (626, 366)
        );
        assert_eq!(
            bitmap_size(&font, "12:34", &large, (626.0, 366.0)),
            (626, 366)
        );
        let ink = |style: &TextStyle| {
            rasterize(&font, "12:34", 626, 366, style)
                .rgba
                .chunks_exact(4)
                .map(|p| p[3] as u64)
                .sum::<u64>()
        };
        assert!(ink(&large) > ink(&small) * 4);
    }

    /// Regression (3122339805): `pointsize` is in points at 300 DPI, so one line of 9 pt text
    /// fills a ~23-unit header box (em ~37 units).
    #[test]
    fn pointsize_maps_to_300_dpi_em() {
        let vfs = WeVirtualFileSystem::mount(
            std::env::temp_dir().join("tp-no-wallpaper"),
            std::env::temp_dir().join("tp-no-wallpaper-core"),
        );
        let Ok(font) = load_font(&vfs, None) else {
            return;
        };
        let m = FontMetrics::new(&font, 9.0);
        let em = 9.0 * TEXT_UNITS_PER_POINT;
        let h = m.ascent() - m.descent();
        let ratio = font.height_unscaled() / font.units_per_em().unwrap();
        assert!((h - em * ratio).abs() < 0.5, "{h} vs {}", em * ratio);
        assert!((37.0..38.0).contains(&em));
    }

    #[test]
    fn fallback_fonts_are_lazy_and_shared() {
        assert!(cjk_fallback_fonts(CJK_FALLBACK_FONTS.len()).is_empty());
        for i in 0..CJK_FALLBACK_FONTS.len() {
            let a = cjk_fallback_fonts(i);
            let b = cjk_fallback_fonts(i);
            assert!(
                std::ptr::eq(a, b),
                "faces of fallback {i} must be shared, not re-read"
            );
        }
        // ASCII never triggers a fallback lookup.
        assert!(!wants_fallback('a'));
    }

    #[test]
    fn cjk_text_falls_back_to_a_system_font() {
        assert!(!wants_fallback('a') && !wants_fallback(' ') && wants_fallback('\u{3042}'));
        let Some(cjk) = (0..CJK_FALLBACK_FONTS.len())
            .flat_map(cjk_fallback_fonts)
            .next()
        else {
            return; // no CJK system font on this machine
        };
        if cjk.glyph_id('\u{3042}').0 == 0 {
            return;
        }
        let vfs = WeVirtualFileSystem::mount(
            std::env::temp_dir().join("truongpaper-text-none"),
            std::env::temp_dir().join("truongpaper-text-none-core"),
        );
        let Ok(font) = load_font(&vfs, None) else {
            return;
        };
        let style = TextStyle {
            pointsize: 24.0,
            ..TextStyle::default()
        };
        let (w, h) = bitmap_size(&font, "\u{3042}\u{3044}", &style, (0.0, 0.0));
        let bmp = rasterize(&font, "\u{3042}\u{3044}", w, h, &style);
        assert!(bmp.rgba.chunks_exact(4).any(|p| p[3] > 128));
    }

    #[test]
    fn bitmap_dims_respect_the_aggregate_area_cap() {
        assert_eq!(cap_bitmap_dims(8192, 8192), (4096, 4096));
        // The per-side cap applies proportionally even when the area fits.
        let (w, h) = cap_bitmap_dims(100_000, 10);
        assert!(w <= 4096 && h >= 1, "{w}x{h}");
        let (w, h) = cap_bitmap_dims(8192, 1024);
        assert!(u64::from(w) * u64::from(h) <= MAX_TEXT_BITMAP_PIXELS);
        let bmp = TextBitmap::blank(16384, 16384);
        assert!(u64::from(bmp.width) * u64::from(bmp.height) <= MAX_TEXT_BITMAP_PIXELS);
        assert_eq!(bmp.rgba.len(), bmp.width as usize * bmp.height as usize * 4);
    }
}
