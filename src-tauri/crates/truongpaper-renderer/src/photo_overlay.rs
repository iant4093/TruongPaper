//! Caption drawn over Photos API wallpapers: the time and date in the bottom-left corner, the
//! album name and the camera settings (EXIF) in the bottom-right corner.
//!
//! The text is rasterized on the CPU into a strip as wide as the display and drawn over the
//! bottom of the photo with alpha blending. It is only rebuilt when the text or the display size
//! changes (once a minute while the clock is shown).

use ab_glyph::{point, Font, FontVec, PxScale, ScaleFont};
use std::sync::OnceLock;

/// What the caption shows. Empty fields are left out.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct OverlayText {
    /// Large clock, e.g. `1:07 PM`.
    pub time: Option<String>,
    /// Small line under the clock, e.g. `Monday, November 16`.
    pub date: Option<String>,
    /// Album name in the bottom-right corner.
    pub album: Option<String>,
    /// Camera settings under the album name.
    pub exif: Option<String>,
}

impl OverlayText {
    pub fn is_empty(&self) -> bool {
        // Whitespace-only (and empty-string) fields draw nothing, so they
        // count as empty exactly like absent (`None`) fields.
        let blank = |field: &Option<String>| field.as_deref().is_none_or(|s| s.trim().is_empty());
        blank(&self.time) && blank(&self.date) && blank(&self.album) && blank(&self.exif)
    }
}

struct OverlayFonts {
    serif: FontVec,
    sans: FontVec,
}

const SERIF_FONTS: &[&str] = &[
    r"C:\Windows\Fonts\georgia.ttf",
    "/System/Library/Fonts/Supplemental/Georgia.ttf",
    "/Library/Fonts/Georgia.ttf",
    "/System/Library/Fonts/NewYork.ttf",
    r"C:\Windows\Fonts\times.ttf",
    "/System/Library/Fonts/Supplemental/Times New Roman.ttf",
];

const SANS_FONTS: &[&str] = &[
    r"C:\Windows\Fonts\segoeui.ttf",
    "/System/Library/Fonts/SFNS.ttf",
    "/System/Library/Fonts/Helvetica.ttc",
    r"C:\Windows\Fonts\arial.ttf",
    "/System/Library/Fonts/Supplemental/Arial.ttf",
    "/usr/share/fonts/truetype/dejavu/DejaVuSans.ttf",
];

fn first_font(paths: &[&str]) -> Option<FontVec> {
    paths.iter().find_map(|p| {
        std::fs::read(p)
            .ok()
            .and_then(|bytes| FontVec::try_from_vec_and_index(bytes, 0).ok())
    })
}

fn fonts() -> Option<&'static OverlayFonts> {
    static FONTS: OnceLock<Option<OverlayFonts>> = OnceLock::new();
    FONTS
        .get_or_init(|| {
            let sans = first_font(SANS_FONTS)?;
            let serif = first_font(SERIF_FONTS).or_else(|| first_font(SANS_FONTS))?;
            Some(OverlayFonts { serif, sans })
        })
        .as_ref()
}

/// Pixel layout of the caption for a `width` x `height` display.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct OverlayLayout {
    /// Height of the strip at the bottom of the display.
    pub band_height: u32,
    pub margin: f32,
    pub time_px: f32,
    pub date_px: f32,
    pub album_px: f32,
    pub exif_px: f32,
}

impl OverlayLayout {
    pub fn for_display(width: u32, height: u32) -> Self {
        let short = width.min(height).max(1) as f32;
        let time_px = short * 0.075;
        let date_px = short * 0.022;
        Self {
            band_height: ((short * 0.24).round() as u32).clamp(1, height.max(1)),
            margin: short * 0.034,
            time_px,
            date_px,
            album_px: short * 0.037,
            exif_px: short * 0.02,
        }
    }
}

/// Text color (warm white) and the shadow that keeps it readable on bright photos.
const TEXT_RGB: [f32; 3] = [0.95, 0.93, 0.89];
const SHADOW_ALPHA: f32 = 0.55;
/// Darkening at the very bottom of the strip.
const GRADIENT_ALPHA: f32 = 0.42;

/// Straight-alpha RGBA strip of `width` x `layout.band_height` pixels, or `None` when no font
/// is available or there is nothing to draw.
pub fn rasterize_overlay(
    text: &OverlayText,
    width: u32,
    height: u32,
) -> Option<(u32, u32, Vec<u8>)> {
    if text.is_empty() || width == 0 || height == 0 {
        return None;
    }
    // Whitespace-only fields are absent fields: they draw nothing,
    // but as raw `Some` values they still consumed their line slot
    // (shifting the clock up / the album down a line) and inflated
    // the left-column width (shrinking the room beside the clock).
    fn present<'a>(field: &'a Option<String>) -> Option<&'a str> {
        field.as_deref().filter(|s| !s.trim().is_empty())
    }
    let time = present(&text.time);
    let date = present(&text.date);
    let exif = present(&text.exif);
    let album = present(&text.album);
    let fonts = fonts()?;
    let layout = OverlayLayout::for_display(width, height);
    // The strip is several full-width float/byte buffers; refuse absurd sizes instead
    // of attempting a multi-gigabyte allocation (displays are far below this).
    // Width is capped separately from area: a 100000x10 strip fits the
    // area bound but still allocates full-width rows and lays out at a
    // pointsize derived from the absurd width.
    if width > MAX_OVERLAY_WIDTH
        || u64::from(width) * u64::from(layout.band_height) > MAX_OVERLAY_PIXELS
    {
        return None;
    }
    let (w, h) = (width as usize, layout.band_height as usize);
    let mut cover = vec![0f32; w * h];

    let bottom = h as f32 - layout.margin;
    let left = layout.margin;
    let right = width as f32 - layout.margin;

    // Left: clock above the date.
    let left_column = time
        .map_or(0.0, |t| line_width(&fonts.serif, layout.time_px, t))
        .max(date.map_or(0.0, |d| line_width(&fonts.sans, layout.date_px, d)));
    // Shared raster budget across every line of the strip (see `draw_line`).
    let mut draw_budget: u64 = crate::text::MAX_TOTAL_RASTER_PIXELS;
    let mut y = bottom;
    if let Some(date) = date {
        draw_line(
            &mut cover,
            w,
            h,
            &fonts.sans,
            layout.date_px,
            date,
            left,
            y,
            false,
            &mut draw_budget,
        );
        y -= layout.date_px * 1.7;
    }
    if let Some(time) = time {
        draw_line(
            &mut cover,
            w,
            h,
            &fonts.serif,
            layout.time_px,
            time,
            left,
            y,
            false,
            &mut draw_budget,
        );
    }
    // Right: album name above the camera settings.
    // Room beside the clock column, shared by the exif line and the album
    // block: neither may run into the clock.
    let room = if left_column > 0.0 {
        right - (left + left_column + layout.margin * 1.5)
    } else {
        right - left
    };
    let mut y = bottom;
    if let Some(exif) = exif {
        // The camera-settings line is clamped to the room with an ellipsis
        // (one line via `wrap_words`, like the album text below) instead of
        // running unwrapped over the clock column. With no room beside the
        // clock the line is skipped entirely: substituting a fraction of
        // the display width drew it straight over the clock column.
        let max_width = if room.is_finite() { room.max(0.0) } else { 0.0 };
        if max_width > 0.0 {
            let lines = wrap_words(exif, max_width, 1, |s| {
                line_width_capped(&fonts.sans, layout.exif_px, s, max_width)
            });
            if let Some(line) = lines.first() {
                draw_line(
                    &mut cover,
                    w,
                    h,
                    &fonts.sans,
                    layout.exif_px,
                    line,
                    right,
                    y,
                    true,
                    &mut draw_budget,
                );
            }
        }
        y -= layout.exif_px * 1.9;
    }
    if let Some(album) = album {
        // Long album names wrap onto lines stacked upwards, so they never run into the clock.
        let exif_width = exif.map_or(0.0, |e| line_width(&fonts.sans, layout.exif_px, e));
        let max_width = album_wrap_width(width as f32, exif_width, room);
        let lines = if max_width > 0.0 {
            wrap_words(album, max_width, ALBUM_MAX_LINES, |s| {
                line_width_capped(&fonts.serif, layout.album_px, s, max_width)
            })
        } else {
            Vec::new()
        };
        for line in lines.iter().rev() {
            draw_line(
                &mut cover,
                w,
                h,
                &fonts.serif,
                layout.album_px,
                line,
                right,
                y,
                true,
                &mut draw_budget,
            );
            y -= layout.album_px * 1.2;
        }
    }

    let radius = ((layout.date_px * 0.35).round() as usize).max(2);
    let shadow = box_blur(&box_blur(&cover, w, h, radius), w, h, radius);

    let mut rgba = vec![0u8; w * h * 4];
    for row in 0..h {
        let t = row as f32 / (h.max(2) - 1) as f32;
        let gradient = GRADIENT_ALPHA * t * t;
        for col in 0..w {
            let i = row * w + col;
            let text_a = cover[i].min(1.0);
            let shadow_a = (shadow[i] * 1.6).min(1.0) * SHADOW_ALPHA;
            // Black gradient, then black shadow, then text, composited front to back.
            let under = shadow_a + gradient * (1.0 - shadow_a);
            let alpha = text_a + under * (1.0 - text_a);
            let px = &mut rgba[i * 4..i * 4 + 4];
            if alpha > 0.0 {
                // Straight color: only the text contributes light.
                let k = text_a / alpha;
                for c in 0..3 {
                    px[c] = (TEXT_RGB[c] * k * 255.0).round() as u8;
                }
            }
            px[3] = (alpha * 255.0).round() as u8;
        }
    }
    Some((width, layout.band_height, rgba))
}

/// Most lines an album name may take; longer names end with an ellipsis.
const ALBUM_MAX_LINES: usize = 3;
/// Most pixels in the caption strip (an 8K display strip is about 8M).
const MAX_OVERLAY_PIXELS: u64 = 32_000_000;
/// Widest strip rasterized: displays are far below this; the cap is
/// separate from the area bound so a very wide/thin strip is refused
/// instead of laying out at an absurd width.
const MAX_OVERLAY_WIDTH: u32 = 8192;

/// How wide an album line may be: about 40% of the display (at least as wide as the camera
/// settings line under it), never wider than the `room` beside the clock.
fn album_wrap_width(display_width: f32, exif_width: f32, room: f32) -> f32 {
    let sane = |v: f32| if v.is_finite() && v > 0.0 { v } else { 0.0 };
    let (display_width, exif_width) = (sane(display_width), sane(exif_width));
    let explicit_room = (room.is_finite() && room > 0.0).then_some(room);
    // No room beside the clock (room <= 0 / non-finite): suppress the album
    // block entirely (width 0, guarded at the call site like the exif line)
    // instead of falling back to a fraction of the display width that runs
    // straight over the clock column.
    if explicit_room.is_none() {
        return 0.0;
    }
    let room = explicit_room.unwrap_or(display_width);
    let preferred = (display_width * 0.4).max(exif_width);
    // The 25% floor keeps a readable width, but never past an explicit `room`: applying
    // it after the `min(room)` let album lines run straight over the clock column.
    let floor = (display_width * 0.25).min(room);
    preferred.min(room).max(floor).min(room)
}

/// Splits one over-wide word into chunks that each fit `max_width` (by `measure`),
/// breaking at char boundaries. A single char wider than the limit stays its own chunk.
/// The break point is binary-searched (measure is monotone in prefix length for
/// glyph advances) rather than grown char by char re-measuring the whole
/// candidate each time, which was O(n²) in the word length.
fn hard_break_word(word: &str, max_width: f32, measure: &impl Fn(&str) -> f32) -> Vec<String> {
    // Char-boundary byte offsets of `word` (plus its end).
    let mut bounds: Vec<usize> = word.char_indices().map(|(i, _)| i).collect();
    bounds.push(word.len());
    let char_count = bounds.len() - 1;
    let mut chunks = Vec::new();
    let mut start = 0usize; // char index into `bounds`
    let mut ellipsis_width: Option<f32> = None;
    while start < char_count {
        let remaining = char_count - start;
        // Fast path: the whole remainder fits (one capped measure instead
        // of a binary search over ever-longer prefixes).
        let rest = &word[bounds[start]..];
        if measure(rest) <= max_width {
            chunks.push(rest.to_string());
            break;
        }
        // Widest fitting prefix in (1..=remaining], binary search over char counts.
        // `lo` is a known-fitting count (0 = empty), `hi` an exclusive bound.
        let mut lo = 0usize;
        let mut hi = remaining + 1;
        while lo + 1 < hi {
            let mid = lo + (hi - lo) / 2;
            let prefix = &word[bounds[start]..bounds[start + mid]];
            if measure(prefix) <= max_width {
                lo = mid;
            } else {
                hi = mid;
            }
        }
        // Nothing fit (even one char is over-wide): the single char is its
        // own chunk — unless the room cannot even fit an ellipsis, in
        // which case emitting an over-wide chunk only overruns the column
        // and the char is skipped instead.
        if lo == 0 {
            let ew = *ellipsis_width.get_or_insert_with(|| measure("…"));
            if max_width < ew {
                start += 1;
                continue;
            }
        }
        let take = lo.max(1);
        chunks.push(word[bounds[start]..bounds[start + take]].to_string());
        start += take;
    }
    chunks
}

/// Splits `text` at spaces into lines no wider than `max_width` (by `measure`). A single
/// word wider than that is hard-broken at the measure boundary instead of keeping a line
/// of its own that overruns the column. Past `max_lines`, the last line ends with `…`.
/// Most input bytes [`wrap_words`] scans: album/exif strings come from file
/// metadata and a pathological megabyte string would otherwise be measured
/// word by word long after the output lines have been truncated away.
const MAX_WRAP_SCAN_BYTES: usize = 8192;

fn wrap_words(
    text: &str,
    max_width: f32,
    max_lines: usize,
    measure: impl Fn(&str) -> f32,
) -> Vec<String> {
    // Bound the scan (at a char boundary): past the cap the text is treated
    // as truncated, which the ellipsis pass below marks.
    let mut scan_len = text.len().min(MAX_WRAP_SCAN_BYTES);
    while scan_len > 0 && !text.is_char_boundary(scan_len) {
        scan_len -= 1;
    }
    let scan_truncated = scan_len < text.len();
    let text = &text[..scan_len];
    let mut lines: Vec<String> = Vec::new();
    let mut current = String::new();
    for word in text.split_whitespace() {
        // Split an over-wide word up front; full chunks become lines, the tail chunk
        // becomes the open line further words may still join.
        let chunks = if measure(word) > max_width {
            hard_break_word(word, max_width, &measure)
        } else {
            vec![word.to_string()]
        };
        for chunk in chunks {
            if current.is_empty() {
                current = chunk;
                continue;
            }
            let candidate = format!("{current} {chunk}");
            if measure(&candidate) <= max_width {
                current = candidate;
            } else {
                lines.push(std::mem::replace(&mut current, chunk));
            }
        }
    }
    if !current.is_empty() {
        lines.push(current);
    }
    let max_lines = max_lines.max(1);
    if lines.len() > max_lines || (scan_truncated && !lines.is_empty()) {
        lines.truncate(max_lines);
        let Some(last) = lines.last_mut() else {
            return lines;
        };
        let mut skip_last = false;
        loop {
            let with_ellipsis = format!("{}…", last.trim_end_matches([' ', ',', '-', '&']));
            if measure(&with_ellipsis) <= max_width {
                *last = with_ellipsis;
                break;
            }
            if let Some(cut) = last.rfind(' ') {
                // Drop the last word until the ellipsis fits.
                last.truncate(cut);
            } else if last.chars().count() > 1 {
                // Single hard-broken chunk: drop chars until the ellipsis fits.
                last.pop();
            } else if measure("…") <= max_width {
                *last = "…".to_string();
                break;
            } else {
                // Even a lone ellipsis overruns the column: skip the line
                // entirely instead of emitting an over-wide ellipsis.
                skip_last = true;
                break;
            }
        }
        if skip_last {
            lines.pop();
        }
    }
    lines
}

/// Width in pixels of `text` at `px`. Glyphs the primary font lacks (CJK in a serif/
/// sans caption font) are measured from the same system fallback `draw_line` uses.
fn line_width(font: &FontVec, px: f32, text: &str) -> f32 {
    let scaled = font.as_scaled(PxScale::from(px));
    let mut x = 0.0;
    let mut prev = None;
    for c in text.chars() {
        if let Some(fb) = crate::text::fallback_font_for(font, c) {
            let fs = fb.as_scaled(PxScale::from(px));
            x += fs.h_advance(fs.glyph_id(c));
            prev = None;
            continue;
        }
        let id = scaled.glyph_id(c);
        if let Some(p) = prev {
            x += scaled.kern(p, id);
        }
        x += scaled.h_advance(id);
        prev = Some(id);
    }
    x
}

/// `line_width` measured over the *whole* string, with a character budget
/// as the only bound: there is no cap-based early exit, because an
/// intermediate overflow does not decide the total — later negative
/// kerning can bring the width back under any cap (a prefix over the line
/// width was wrongly reported as over-wide). Past
/// [`MAX_MEASURE_CHARS`] characters the walk stops regardless of the
/// accumulation (the returned width is then the measured prefix, a lower
/// bound the wrap comparisons treat conservatively); `wrap_words` already
/// truncates its scan to 8192 bytes, so this only bounds pathological
/// direct inputs. The budget keeps megabyte strings bounded.
const MAX_MEASURE_CHARS: usize = 8192;

fn line_width_capped(font: &FontVec, px: f32, text: &str, _cap: f32) -> f32 {
    let scaled = font.as_scaled(PxScale::from(px));
    let mut x = 0.0;
    let mut prev = None;
    for (n, c) in text.chars().enumerate() {
        if n >= MAX_MEASURE_CHARS {
            break;
        }
        if let Some(fb) = crate::text::fallback_font_for(font, c) {
            let fs = fb.as_scaled(PxScale::from(px));
            x += fs.h_advance(fs.glyph_id(c));
            prev = None;
            continue;
        }
        let id = scaled.glyph_id(c);
        if let Some(p) = prev {
            x += scaled.kern(p, id);
        }
        x += scaled.h_advance(id);
        prev = Some(id);
    }
    x
}

/// Adds the coverage of one line of text. `x` is the left edge, or the right edge when
/// `align_right`; `baseline` is the text baseline.
#[allow(clippy::too_many_arguments)]
fn draw_line(
    cover: &mut [f32],
    w: usize,
    h: usize,
    font: &FontVec,
    px: f32,
    text: &str,
    x: f32,
    baseline: f32,
    align_right: bool,
    budget: &mut u64,
) {
    let scale = PxScale::from(px);
    let scaled = font.as_scaled(scale);
    // Whole-line vertical outside skip BEFORE any outline parse: glyph ink
    // spans roughly [baseline - ascent, baseline + |descent|]; with a
    // generous slack (2x the font extents plus 2px) a line entirely
    // outside the strip vertically parses nothing. (Previously only the
    // horizontal outside check existed, and only after the parse, so a
    // line far above/below the strip paid a parse + full-bounds raster
    // iteration per glyph.)
    {
        let above = scaled.ascent().abs() * 2.0 + px * 2.0;
        let below = scaled.descent().abs() * 2.0 + px * 2.0;
        if baseline - above > h as f32 || baseline + below < 0.0 {
            return;
        }
    }
    // Charge each glyph's full pixel bounds against the shared strip
    // budget before rasterising (as `text::blit` does): `outlined.draw`
    // iterates every pixel in the bounds, so an unbounded caption string
    // of huge glyphs paid that work per glyph with no bound at all.
    let charge_bounds = |bounds: &ab_glyph::Rect, budget: &mut u64| -> bool {
        let bw = (bounds.max.x as f64 - bounds.min.x as f64).ceil();
        let bh = (bounds.max.y as f64 - bounds.min.y as f64).ceil();
        let area = bw * bh;
        if !area.is_finite() || area < 0.0 || area > *budget as f64 {
            // Drain on reject: the attempted charge is spent either
            // way, so remaining glyphs hit the loop's budget-exhausted
            // early-out instead of each paying an outline parse only
            // to be rejected again against the same small remainder.
            *budget = 0;
            return false;
        }
        *budget = budget.saturating_sub((area as u64).max(1));
        true
    };
    let mut pen = if align_right {
        x - line_width(font, px, text)
    } else {
        x
    };
    let mut prev = None;
    for c in text.chars() {
        // Budget exhausted: stop before any further fallback lookup or
        // outline parse for this line (remaining glyphs would be
        // rejected by `charge_bounds` after paying the parse).
        if *budget == 0 {
            return;
        }
        // Per-glyph CJK fallback: the serif/sans caption fonts have no CJK faces, so
        // draw those glyphs from a system font that does (as `text::rasterize` does).
        if let Some(fb) = crate::text::fallback_font_for(font, c) {
            let fs = fb.as_scaled(scale);
            let id = fs.glyph_id(c);
            prev = None;
            let glyph = id.with_scale_and_position(scale, point(pen, baseline));
            pen += fs.h_advance(id);
            if let Some(outlined) = fb.outline_glyph(glyph) {
                let bounds = outlined.px_bounds();
                // Fully outside the strip (either axis): skip the
                // rasterisation (the pen already advanced above, so
                // following glyphs keep their places).
                if bounds.max.x <= 0.0
                    || bounds.min.x >= w as f32
                    || bounds.max.y <= 0.0
                    || bounds.min.y >= h as f32
                    || !charge_bounds(&bounds, budget)
                {
                    continue;
                }
                outlined.draw(|gx, gy, cov| {
                    let px = bounds.min.x as i64 + gx as i64;
                    let py = bounds.min.y as i64 + gy as i64;
                    if px >= 0 && py >= 0 && (px as usize) < w && (py as usize) < h {
                        let i = py as usize * w + px as usize;
                        cover[i] = (cover[i] + cov).min(1.0);
                    }
                });
            }
            continue;
        }
        let id = scaled.glyph_id(c);
        if let Some(p) = prev {
            pen += scaled.kern(p, id);
        }
        prev = Some(id);
        let glyph = id.with_scale_and_position(scale, point(pen, baseline));
        pen += scaled.h_advance(id);
        let Some(outlined) = font.outline_glyph(glyph) else {
            continue;
        };
        let bounds = outlined.px_bounds();
        if bounds.max.x <= 0.0
            || bounds.min.x >= w as f32
            || bounds.max.y <= 0.0
            || bounds.min.y >= h as f32
            || !charge_bounds(&bounds, budget)
        {
            continue;
        }
        outlined.draw(|gx, gy, c| {
            let px = bounds.min.x as i64 + gx as i64;
            let py = bounds.min.y as i64 + gy as i64;
            if px >= 0 && py >= 0 && (px as usize) < w && (py as usize) < h {
                let i = py as usize * w + px as usize;
                cover[i] = (cover[i] + c).min(1.0);
            }
        });
    }
}

/// Separable box blur with the given radius.
fn box_blur(src: &[f32], w: usize, h: usize, r: usize) -> Vec<f32> {
    if w == 0 || h == 0 || src.len() < w.saturating_mul(h) {
        return vec![0f32; w.saturating_mul(h)];
    }
    let norm = 1.0 / (2 * r + 1) as f32;
    let mut tmp = vec![0f32; w * h];
    for y in 0..h {
        let row = &src[y * w..(y + 1) * w];
        let mut sum: f32 = (0..=r.min(w - 1)).map(|i| row[i]).sum();
        for x in 0..w {
            tmp[y * w + x] = sum * norm;
            if x + r + 1 < w {
                sum += row[x + r + 1];
            }
            if x >= r {
                sum -= row[x - r];
            }
        }
    }
    let mut out = vec![0f32; w * h];
    for x in 0..w {
        let mut sum: f32 = (0..=r.min(h - 1)).map(|i| tmp[i * w + x]).sum();
        for y in 0..h {
            out[y * w + x] = sum * norm;
            if y + r + 1 < h {
                sum += tmp[(y + r + 1) * w + x];
            }
            if y >= r {
                sum -= tmp[(y - r) * w + x];
            }
        }
    }
    out
}

pub const OVERLAY_WGSL: &str = r#"
@group(0) @binding(0) var tex: texture_2d<f32>;
@group(0) @binding(1) var samp: sampler;

struct VsOut {
    @builtin(position) pos: vec4<f32>,
    @location(0) uv: vec2<f32>,
};

@vertex
fn vs_main(@builtin(vertex_index) i: u32) -> VsOut {
    // Full-viewport triangle; the viewport is the caption strip.
    let x = f32((i << 1u) & 2u);
    let y = f32(i & 2u);
    var out: VsOut;
    out.pos = vec4<f32>(x * 2.0 - 1.0, 1.0 - y * 2.0, 0.0, 1.0);
    out.uv = vec2<f32>(x, y);
    return out;
}

@fragment
fn fs_main(in: VsOut) -> @location(0) vec4<f32> {
    return textureSample(tex, samp, in.uv);
}
"#;

/// GPU side of the caption for one display surface.
pub struct PhotoOverlay {
    pipeline: wgpu::RenderPipeline,
    layout: wgpu::BindGroupLayout,
    sampler: wgpu::Sampler,
    /// Bind group and strip height for the current text, `None` when nothing is drawn.
    strip: Option<(wgpu::BindGroup, u32)>,
    key: Option<(OverlayText, u32, u32)>,
}

impl PhotoOverlay {
    pub fn new(device: &wgpu::Device, format: wgpu::TextureFormat) -> Self {
        let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("photo_overlay"),
            source: wgpu::ShaderSource::Wgsl(OVERLAY_WGSL.into()),
        });
        let layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("photo_overlay"),
            entries: &[
                wgpu::BindGroupLayoutEntry {
                    binding: 0,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Texture {
                        sample_type: wgpu::TextureSampleType::Float { filterable: true },
                        view_dimension: wgpu::TextureViewDimension::D2,
                        multisampled: false,
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 1,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
                    count: None,
                },
            ],
        });
        let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("photo_overlay"),
            bind_group_layouts: &[&layout],
            push_constant_ranges: &[],
        });
        let pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("photo_overlay"),
            layout: Some(&pipeline_layout),
            vertex: wgpu::VertexState {
                module: &shader,
                entry_point: Some("vs_main"),
                buffers: &[],
                compilation_options: Default::default(),
            },
            fragment: Some(wgpu::FragmentState {
                module: &shader,
                entry_point: Some("fs_main"),
                targets: &[Some(wgpu::ColorTargetState {
                    format,
                    blend: Some(wgpu::BlendState::ALPHA_BLENDING),
                    write_mask: wgpu::ColorWrites::ALL,
                })],
                compilation_options: Default::default(),
            }),
            primitive: wgpu::PrimitiveState::default(),
            depth_stencil: None,
            multisample: wgpu::MultisampleState::default(),
            multiview: None,
            cache: None,
        });
        let sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            label: Some("photo_overlay"),
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            ..Default::default()
        });
        Self {
            pipeline,
            layout,
            sampler,
            strip: None,
            key: None,
        }
    }

    /// Rebuilds the strip when the text or the display size changed. Returns `true` when the
    /// picture changed (the caller must redraw).
    pub fn update(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        text: Option<&OverlayText>,
        width: u32,
        height: u32,
    ) -> bool {
        let key = text
            .filter(|t| !t.is_empty())
            .map(|t| (t.clone(), width, height));
        if key == self.key {
            return false;
        }
        self.key = key;
        self.strip = self.key.as_ref().and_then(|(text, w, h)| {
            let (sw, sh, pixels) = rasterize_overlay(text, *w, *h)?;
            let texture = crate::upload_rgba_texture(
                device,
                queue,
                &crate::RgbaImageData {
                    width: sw,
                    height: sh,
                    pixels,
                },
                "photo_overlay",
            )?;
            let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
            let bind_group = device.create_bind_group(&wgpu::BindGroupDescriptor {
                label: Some("photo_overlay"),
                layout: &self.layout,
                entries: &[
                    wgpu::BindGroupEntry {
                        binding: 0,
                        resource: wgpu::BindingResource::TextureView(&view),
                    },
                    wgpu::BindGroupEntry {
                        binding: 1,
                        resource: wgpu::BindingResource::Sampler(&self.sampler),
                    },
                ],
            });
            Some((bind_group, sh))
        });
        true
    }

    /// Draws the strip over the bottom of `target` (a `width` x `height` surface).
    pub fn draw(
        &self,
        encoder: &mut wgpu::CommandEncoder,
        target: &wgpu::TextureView,
        width: u32,
        height: u32,
    ) {
        let Some((bind_group, strip_height)) = &self.strip else {
            return;
        };
        let strip_height = (*strip_height).min(height);
        let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
            label: Some("photo_overlay"),
            color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                view: target,
                resolve_target: None,
                ops: wgpu::Operations {
                    load: wgpu::LoadOp::Load,
                    store: wgpu::StoreOp::Store,
                },
            })],
            depth_stencil_attachment: None,
            timestamp_writes: None,
            occlusion_query_set: None,
        });
        pass.set_viewport(
            0.0,
            (height - strip_height) as f32,
            width as f32,
            strip_height as f32,
            0.0,
            1.0,
        );
        pass.set_pipeline(&self.pipeline);
        pass.set_bind_group(0, bind_group, &[]);
        pass.draw(0..3, 0..1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn layout_scales_with_the_short_side() {
        let landscape = OverlayLayout::for_display(2560, 1440);
        let portrait = OverlayLayout::for_display(1440, 2560);
        assert_eq!(landscape.time_px, portrait.time_px);
        assert!(landscape.band_height < 1440);
        assert!(landscape.time_px > landscape.album_px && landscape.album_px > landscape.exif_px);
    }

    #[test]
    fn empty_text_draws_nothing() {
        assert!(OverlayText::default().is_empty());
        assert!(rasterize_overlay(&OverlayText::default(), 1920, 1080).is_none());
    }

    #[test]
    fn blur_keeps_total_coverage_away_from_edges() {
        let (w, h) = (21, 21);
        let mut src = vec![0f32; w * h];
        src[10 * w + 10] = 1.0;
        let out = box_blur(&src, w, h, 2);
        let total: f32 = out.iter().sum();
        assert!((total - 1.0).abs() < 1e-4, "{total}");
    }

    /// One unit per character.
    fn chars(s: &str) -> f32 {
        s.chars().count() as f32
    }

    #[test]
    fn short_album_names_stay_on_one_line() {
        assert_eq!(
            wrap_words("Day 6 - Dresden", 40.0, 3, chars),
            vec!["Day 6 - Dresden"]
        );
    }

    #[test]
    fn long_album_names_wrap_at_spaces() {
        let lines = wrap_words(
            "Day 2 - Prague Castle, Walkaround, & Sunset",
            24.0,
            3,
            chars,
        );
        assert_eq!(
            lines,
            vec!["Day 2 - Prague Castle,", "Walkaround, & Sunset"]
        );
        assert!(lines.iter().all(|l| chars(l) <= 24.0));
    }

    #[test]
    fn too_many_lines_end_with_an_ellipsis() {
        let lines = wrap_words("one two three four five six seven", 9.0, 2, chars);
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[0], "one two");
        assert!(
            lines[1].ends_with('…') && chars(&lines[1]) <= 9.0,
            "{lines:?}"
        );
    }

    #[test]
    fn ellipsis_is_emitted_only_when_it_fits() {
        // Room narrower than the ellipsis itself: no over-wide `…` line.
        let lines = wrap_words("one two three four", 0.5, 1, chars);
        assert!(
            lines.iter().all(|l| chars(l) <= 0.5),
            "over-wide line emitted: {lines:?}"
        );
        // Room for exactly the ellipsis: the truncated line is just `…`.
        let lines = wrap_words("one two three four five", 1.0, 1, chars);
        assert!(lines.iter().all(|l| chars(l) <= 1.0), "{lines:?}");
        assert!(
            lines.iter().any(|l| l.ends_with('…')),
            "expected an ellipsis line that fits: {lines:?}"
        );
    }

    #[test]
    fn a_word_wider_than_the_line_is_hard_broken() {
        assert_eq!(
            wrap_words("a verylongword b", 5.0, 10, chars),
            vec!["a", "veryl", "ongwo", "rd b"]
        );
    }

    #[test]
    fn album_width_survives_non_finite_inputs() {
        for args in [
            (f32::NAN, 300.0, 1500.0),
            (2000.0, f32::INFINITY, 1500.0),
            (2000.0, 300.0, f32::NAN),
            (2000.0, 300.0, -10.0),
        ] {
            let w = album_wrap_width(args.0, args.1, args.2);
            assert!(w.is_finite() && w >= 0.0, "{args:?} -> {w}");
        }
        assert!(box_blur(&[], 0, 5, 2).is_empty());
        assert!(box_blur(&[1.0], 0, 0, 2).is_empty());
    }

    #[test]
    fn album_width_leaves_room_for_the_clock() {
        // Plenty of room: about 40% of the display.
        assert_eq!(album_wrap_width(2000.0, 300.0, 1500.0), 800.0);
        // A wide camera line widens the album column.
        assert_eq!(album_wrap_width(2000.0, 900.0, 1500.0), 900.0);
        // Little room beside the clock: the room always wins (the 25% floor is
        // itself clamped to the room, so lines cannot run over the clock column).
        assert_eq!(album_wrap_width(2000.0, 300.0, 600.0), 600.0);
        assert_eq!(album_wrap_width(2000.0, 300.0, 100.0), 100.0);
        // No room beside the clock suppresses the album block (width 0).
        assert_eq!(album_wrap_width(2000.0, 300.0, 0.0), 0.0);
        assert_eq!(album_wrap_width(2000.0, 300.0, -10.0), 0.0);
        assert_eq!(album_wrap_width(2000.0, 300.0, f32::NAN), 0.0);
    }

    #[test]
    fn long_album_names_do_not_reach_the_clock() {
        if fonts().is_none() {
            return; // CI images without fonts.
        }
        let text = OverlayText {
            time: Some("11:34 PM".into()),
            date: Some("Sunday, November 22".into()),
            album: Some("Day 2 - Prague Castle, Walkaround, & Sunset, and a Very Long Evening Walk Along the River".into()),
            exif: Some("Canon EOS R7 · 12mm · f/8 · 1/500s · ISO 100".into()),
        };
        let (width, height) = (1600u32, 900u32);
        let fonts = fonts().unwrap();
        let layout = OverlayLayout::for_display(width, height);
        let clock_right = layout.margin + line_width(&fonts.serif, layout.time_px, "11:34 PM");
        let (w, h, px) = rasterize_overlay(&text, width, height).unwrap();
        // No lit text pixels just to the right of the clock.
        let gap_start = clock_right.ceil() as usize + 4;
        let gap_end = gap_start + (layout.margin as usize);
        let lit = (0..h as usize).any(|y| {
            (gap_start..gap_end).any(|x| {
                let i = (y * w as usize + x) * 4;
                px[i] > 200 && px[i + 3] > 200
            })
        });
        assert!(!lit, "album text runs into the clock");
    }

    #[test]
    fn text_is_drawn_when_a_system_font_exists() {
        if fonts().is_none() {
            return; // CI images without fonts.
        }
        let text = OverlayText {
            time: Some("1:07 PM".into()),
            date: Some("Monday, November 16".into()),
            album: Some("Day 6 - Dresden".into()),
            exif: Some("Canon EOS R7 · 12mm · f/6.3 · 1/125s · ISO 100".into()),
        };
        let (w, h, px) = rasterize_overlay(&text, 1920, 1080).unwrap();
        assert_eq!((w as usize) * (h as usize) * 4, px.len());
        // Some fully lit text pixels on both sides.
        let lit = |x0: usize, x1: usize| {
            (0..h as usize).any(|y| (x0..x1).any(|x| px[(y * w as usize + x) * 4] > 200))
        };
        assert!(lit(0, 400));
        assert!(lit(1500, 1920));
    }

    #[test]
    fn blank_whitespace_fields_match_absent_fields() {
        if fonts().is_none() {
            return; // CI images without fonts.
        }
        // Whitespace-only date/exif occupy no line slot and no
        // left-column width: the strip is byte-identical to the
        // fields being absent.
        let blanked = OverlayText {
            time: Some("1:07 PM".into()),
            date: Some("   ".into()),
            album: Some("Day 6 - Dresden".into()),
            exif: Some(" \t ".into()),
        };
        let absent = OverlayText {
            time: Some("1:07 PM".into()),
            date: None,
            album: Some("Day 6 - Dresden".into()),
            exif: None,
        };
        assert_eq!(
            rasterize_overlay(&blanked, 1920, 1080),
            rasterize_overlay(&absent, 1920, 1080)
        );
    }
}
