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

/// Layout budgets: at most this many chars (bytes at a char boundary)
/// and lines of input are materialised by `measure_text`/`layout_text`.
/// A hostile layer text (hundreds of MiB of newlines) previously built
/// an unbounded `Vec` of line slices (and then one owned `String` per
/// laid-out line) before any budget applied — fail-soft truncation at
/// the cap keeps the first lines, which are all a layer box can show.
const MAX_LAYOUT_CHARS: usize = 1_000_000;
const MAX_LAYOUT_LINES: usize = 100_000;

fn lines_of(text: &str) -> Vec<&str> {
    // Truncate the input BEFORE materialising any line vec: byte-cap at
    // a char boundary, then take at most `MAX_LAYOUT_LINES` lines (the
    // split iterator is lazy, so the cap stops the walk too).
    let text = if text.len() > MAX_LAYOUT_CHARS {
        let mut end = MAX_LAYOUT_CHARS;
        while !text.is_char_boundary(end) {
            end -= 1;
        }
        &text[..end]
    } else {
        text
    };
    // Count newlines first (no Vec materialised yet) and bound the
    // collection by that count as well as the line cap.
    let take_lines = text
        .bytes()
        .filter(|b| *b == b'\n')
        .count()
        .saturating_add(1)
        .min(MAX_LAYOUT_LINES);
    text.split('\n')
        .take(take_lines)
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
    // Freeze the ascent once per layout: `FontMetrics::ascent` re-derives
    // the scaled face (mvar deltas on variable fonts) on every call, so
    // per-line calls paid that per line of text.
    let ascent = finite_or(metrics.ascent(), 0.0);
    let block_h = lines.len() as f32 * line_h;
    let max_pad = if style.inset_padding {
        sane_padding(style.padding)
    } else {
        0.0
    };
    let pad = ((size.1 - block_h) / 2.0).clamp(0.0, max_pad);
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
                // Center uses the same horizontal-slack clamp as Left/Right:
                // the vertical-derived `pad` can exceed half the box width
                // (a narrow, tall box), which made `avail_w` 0 and placed
                // centred text at `pad - width / 2`, far outside the box.
                // Recompute the available width from the clamped pad so
                // centring is `(size.0 - width) / 2` whenever it fits.
                HAlign::Center => pad_x + ((size.0 - 2.0 * pad_x).max(0.0) - width) / 2.0,
                HAlign::Right => size.0 - pad_x - width,
            };
            LaidOutLine {
                text: (*line).to_string(),
                x,
                baseline: top + i as f32 * line_h + ascent,
                width,
            }
        })
        .collect()
}

/// Scene units per em for one text `pointsize` point. Wallpaper Engine rasterizes text at
/// 300 DPI (`300 / 72` units per point): across the sampled Workshop scenes a one-line text
/// box is ~4.2 x pointsize x the font's line-height ratio.
pub const TEXT_UNITS_PER_POINT: f32 = 300.0 / 72.0;

/// Per-`FontMetrics` caches of `glyph_id`-derived measurements: a
/// `glyph_id` lookup walks the face's cmap subtables linearly, so a
/// crafted face with tens of thousands of duplicate unicode subtables
/// made every repeated character (no-hit or hit) pay the full scan in
/// `advance`/`kern`/`line_width` *before* any raster budget existed.
/// Caching the derived advance/kern per char/pair bounds each distinct
/// char to one cmap scan per metrics instance (the rasterize loop has
/// its own `(font, char)` cache).
const MAX_METRICS_GLYPH_CACHE: usize = 8192;

/// Bounded cache insertion: past the cap, evict a bulk (half) of the
/// entries instead of stopping inserting altogether — a saturated
/// cache used to re-walk the cmap for every repeated character past
/// the cap (a many-subtable face froze there before any raster
/// budget). Bulk eviction is the cheap LRU approximation available
/// on a plain `HashMap` (lookups do not touch recency): one arbitrary
/// victim per insert could evict a hot entry on almost every insert
/// past the cap (thrash under a stream of distinct keys), while a
/// half-cache purge only runs once per ~cap/2 inserts and lets the
/// surviving half (hot entries included) ride out several epochs.
fn cache_insert_bounded<K, V>(cache: &mut HashMap<K, V>, key: K, value: V)
where
    K: Eq + std::hash::Hash + Clone,
{
    if !cache.contains_key(&key) && cache.len() >= MAX_METRICS_GLYPH_CACHE {
        let evict = (MAX_METRICS_GLYPH_CACHE / 2).max(1);
        let victims: Vec<K> = cache.keys().take(evict).cloned().collect();
        for old in victims {
            cache.remove(&old);
        }
    }
    cache.insert(key, value);
}

/// Weighted scan work one [`FontMetrics`] instance may perform
/// (cmap glyph lookups, fallback-font scans, GPOS kern lookups,
/// `h_advance` executions) before measurements fail soft to nominal
/// values. Aligned with the raster pixel budget: `measure_text` /
/// `bitmap_size` have no raster budget of their own, so this
/// per-instance cap is what bounds their cmap/GPOS work (a crafted
/// many-subtable face otherwise re-walks every subtable per cache
/// miss, past the cap-thrashing caches, with nothing charged).
const MAX_METRICS_SCAN_WORK: u64 = 64_000_000;

/// Most `mvar` delta-evaluation work (regions × axes over the metric
/// records) one height/metric path may pay before falling back to
/// the raw `hhea` metrics (mirrors `MAX_GVAR_WORK`).
const MAX_MVAR_WORK: u64 = 4_194_304;

/// Weighted cost of one cmap scan of `data`: a flat base plus a
/// per-subtable term from the cmap header's subtable count (the
/// linear walk `glyph_id` pays, worst case on a miss).
fn cmap_scan_cost(data: &[u8]) -> u64 {
    cmap_scan_cost_at(data, 0)
}

/// [`cmap_scan_cost`] for the face at `face_index` in `data`'s face
/// bases (a `.ttc`'s later face priced by ITS cmap, not the first
/// face's — the first-face read undercharged a heavy later face and
/// overcharged a light one).
fn cmap_scan_cost_at(data: &[u8], face_index: usize) -> u64 {
    let mut subtables: u64 = 1;
    if let Some(base) = font_face_bases(data).into_iter().nth(face_index) {
        if let Some(num_tables) = sfnt_be_u16(data, base + 4) {
            for rec in 0..num_tables as usize {
                let at = base + 12 + rec * 16;
                if data.get(at..at + 4) == Some(b"cmap".as_slice()) {
                    // No break: ttf-parser's table lookup resolves a
                    // duplicated `cmap` record to the *last* record, so the
                    // cost tracks that subtable count, not the first.
                    if let Some(off) = sfnt_be_u32(data, at + 8).map(|o| o as usize) {
                        subtables = u64::from(sfnt_be_u16(data, off + 2).unwrap_or(1)).max(1);
                    }
                }
            }
        }
    }
    64 + subtables.saturating_mul(16)
}

/// Delta-set evaluation work for `glyph_id`'s advance on a variable
/// font: regions × axes (one tuple-variation region per glyph tuple,
/// each evaluated over every axis), plus the delta-set identity
/// `(gvar table offset, glyph-variation range start)` glyphs sharing
/// an evaluated set charge against. `(0, None, ranges)` for static
/// faces / tuple-free glyphs (the flat charge applies then).
///
/// Duplicate `gvar` directory records resolve LAST-wins, mirroring
/// ttf-parser's table selection (the last record per tag is the one
/// `h_advance` reads): the scan therefore walks EVERY range and
/// keeps the last qualifying one, instead of returning the first —
/// and reports the ranges scanned so the caller can charge the
/// directory/range walk itself per glyph (previously uncharged:
/// a crafted face with tens of thousands of `gvar` records paid the
/// full walk per glyph against a flat charge).
/// `gvar` ranges of ONE face (by index into [`font_face_bases`]):
/// duplicate records kept in directory order (the caller keeps the
/// last qualifying range, mirroring ttf-parser's last-record-wins).
fn gvar_ranges_for_face_at(data: &[u8], face_index: usize) -> Vec<(usize, usize)> {
    let mut ranges = Vec::new();
    let Some(base) = font_face_bases(data).into_iter().nth(face_index) else {
        return ranges;
    };
    let Some(num_tables) = sfnt_be_u16(data, base + 4) else {
        return ranges;
    };
    for rec in 0..num_tables as usize {
        let at = base + 12 + rec * 16;
        if data.get(at..at + 4) == Some(b"gvar".as_slice()) {
            if let (Some(off), Some(len)) = (sfnt_be_u32(data, at + 8), sfnt_be_u32(data, at + 12))
            {
                let (off, len) = (off as usize, len as usize);
                if off.checked_add(len).is_some_and(|e| e <= data.len()) {
                    ranges.push((off, len));
                }
            }
        }
    }
    ranges
}

fn glyph_delta_set_work(data: &[u8], glyph_id: u32) -> (u64, Option<(usize, usize)>, u64) {
    glyph_delta_set_work_at(data, 0, glyph_id)
}

/// [`glyph_delta_set_work`] scoped to one face's `gvar` ranges: a
/// `.ttc`'s later face must not charge (or be charged for) another
/// face's delta sets — the whole-collection scan kept the LAST
/// qualifying range across every face, so a tuple-free loaded face
/// inherited a sibling face's regions×axes work for the same glyph.
fn glyph_delta_set_work_at(
    data: &[u8],
    face_index: usize,
    glyph_id: u32,
) -> (u64, Option<(usize, usize)>, u64) {
    let (_, dir_work) = gvar_table_ranges_with_work(data);
    let ranges = gvar_ranges_for_face_at(data, face_index);
    glyph_delta_set_work_ranges(data, &ranges, dir_work, glyph_id)
}

/// [`glyph_delta_set_work_at`] over precomputed per-face `gvar` ranges
/// and their directory-walk charge: the per-instance caller memoizes
/// the ranges (and the walk) per face instead of re-walking the face
/// directory (`font_face_bases` + every table record) for every glyph.
fn glyph_delta_set_work_ranges(
    data: &[u8],
    ranges: &[(usize, usize)],
    dir_work: u64,
    glyph_id: u32,
) -> (u64, Option<(usize, usize)>, u64) {
    let mut result: (u64, Option<(usize, usize)>) = (0, None);
    for &(off, len) in ranges.iter() {
        let Some(gvar) = data.get(off..off + len) else {
            continue;
        };
        let Some(info) = gvar_parse(gvar) else {
            continue;
        };
        let Some((ds, de)) = gvar_glyph_range(gvar, &info, glyph_id) else {
            continue;
        };
        if ds >= de {
            continue;
        }
        let Some(raw) = sfnt_be_u16(gvar, ds) else {
            continue;
        };
        let tuples = (raw & 0x0fff) as u64;
        if tuples == 0 {
            continue;
        }
        // Axes are capped at the crate's variation-coord cap (64):
        // a crafted gvar header claiming more axes than the parsed
        // fvar coordinate count can never drive that many evaluations.
        let axes = (info.axis_count.min(64)).max(1) as u64;
        result = (tuples.saturating_mul(axes), Some((off, ds)));
    }
    // Directory-hash bytes hashed to key the ranges lookup are charged
    // with the delta-set work on every recompute.
    (
        result.0.saturating_add(dir_work),
        result.1,
        ranges.len() as u64,
    )
}

/// Raw `hhea` metric (ascender/descender/line-gap by `kind` 0/1/2) as
/// an unscaled f32, WITHOUT any `mvar` variation delta: the fail-soft
/// value when the mvar delta evaluation is gated over budget. `None`
/// when the table is absent/malformed.
fn raw_hhea_metric(data: &[u8], kind: usize) -> Option<f32> {
    raw_hhea_metric_at(data, 0, kind)
}

/// [`raw_hhea_metric`] for the face at `face_index`: a fallback face
/// of a `.ttc` fails soft to ITS hhea, not the collection's first.
fn raw_hhea_metric_at(data: &[u8], face_index: usize, kind: usize) -> Option<f32> {
    let base = font_face_bases(data).into_iter().nth(face_index)?;
    let num_tables = sfnt_be_u16(data, base + 4)? as usize;
    let mut hhea_off = None;
    for rec in 0..num_tables {
        let at = base + 12 + rec * 16;
        if data.get(at..at + 4) == Some(b"hhea".as_slice()) {
            hhea_off = sfnt_be_u32(data, at + 8).map(|o| o as usize);
        }
    }
    let off = hhea_off?;
    let raw = sfnt_be_u16(data, off + 4 + kind * 2)?;
    Some(raw as i16 as f32)
}

/// Unscaled height (`ascender - descender`) from the raw `hhea`
/// table, no `mvar` delta (see [`raw_hhea_metric`]).
fn raw_hhea_height(data: &[u8]) -> Option<f32> {
    raw_hhea_height_at(data, 0)
}

fn raw_hhea_height_at(data: &[u8], face_index: usize) -> Option<f32> {
    Some(raw_hhea_metric_at(data, face_index, 0)? - raw_hhea_metric_at(data, face_index, 1)?)
}

/// Estimated `mvar` delta-evaluation work for the `[hasc, hdsc, hlgp]`
/// metric records of the primary face, from the raw tables alone
/// (mirroring ttf-parser's `mvar` + item-variation-store parse):
/// the records binary search plus, per record, the delta-set header
/// and region-index walk priced at regions × axes (axes capped at
/// the crate's 64-coordinate cap, like `glyph_delta_set_work`) plus
/// a per-region delta read. A face with no (parseable) `mvar` table
/// charges only the flat search cost — `as_scaled` metrics then pay
/// no delta evaluation. All offsets are bounds-checked through
/// `sfnt_be_u16/u32`.
fn mvar_tag_works(data: &[u8]) -> [u64; 3] {
    mvar_tag_works_at(data, 0)
}

/// [`mvar_tag_works`] for the face at `face_index` (its own `MVAR`/
/// `fvar` records, not the collection's first face).
fn mvar_tag_works_at(data: &[u8], face_index: usize) -> [u64; 3] {
    const FLAT: u64 = 64;
    let Some(base) = font_face_bases(data).into_iter().nth(face_index) else {
        return [FLAT; 3];
    };
    let Some(num_tables) = sfnt_be_u16(data, base + 4).map(|v| v as usize) else {
        return [FLAT; 3];
    };
    // Last `MVAR` record wins (ttf-parser table lookup), validated.
    // The `fvar` record likewise (for the coordinate-count pricing
    // below).
    let validated_range = |at: usize| match (sfnt_be_u32(data, at + 8), sfnt_be_u32(data, at + 12))
    {
        (Some(off), Some(len)) => {
            let (off, len) = (off as usize, len as usize);
            off.checked_add(len)
                .is_some_and(|e| e <= data.len())
                .then_some((off, len))
        }
        _ => None,
    };
    let mut mvar_range: Option<(usize, usize)> = None;
    let mut fvar_range: Option<(usize, usize)> = None;
    for rec in 0..num_tables {
        let at = base + 12 + rec * 16;
        if data.get(at..at + 4) == Some(b"MVAR".as_slice()) {
            mvar_range = validated_range(at);
        } else if data.get(at..at + 4) == Some(b"fvar".as_slice()) {
            fvar_range = validated_range(at);
        }
    }
    let Some((off, len)) = mvar_range else {
        return [FLAT; 3];
    };
    let end = off + len;
    if sfnt_be_u32(data, off) != Some(0x0001_0000)
        || sfnt_be_u16(data, off + 6).is_none_or(|v| v != 8)
    {
        return [FLAT; 3];
    }
    let Some(count) = sfnt_be_u16(data, off + 8).map(|v| v as usize) else {
        return [FLAT; 3];
    };
    if count == 0 {
        return [FLAT; 3];
    }
    let records_start = off + 12;
    if records_start
        .checked_add(count.saturating_mul(8))
        .is_none_or(|e| e > end)
    {
        return [FLAT; 3];
    }
    // Binary-search charge: ~log2(count) record reads at the
    // kern-subtable unit (16) over a flat base.
    let mut search_steps: u64 = 0;
    let mut c = count as u64;
    while c > 1 {
        search_steps += 1;
        c >>= 1;
    }
    let search = FLAT.saturating_add(search_steps.saturating_mul(16));
    let Some(var_store_rel) = sfnt_be_u16(data, off + 10).map(|v| v as usize) else {
        return [search; 3];
    };
    if var_store_rel == 0 {
        return [search; 3];
    }
    let Some(store) = off.checked_add(var_store_rel).filter(|s| *s + 8 <= end) else {
        return [search; 3];
    };
    if sfnt_be_u16(data, store) != Some(1) {
        return [search; 3];
    }
    let Some(region_list_rel) = sfnt_be_u32(data, store + 2).map(|v| v as usize) else {
        return [search; 3];
    };
    let Some(subtable_count) = sfnt_be_u16(data, store + 6).map(|v| v as usize) else {
        return [search; 3];
    };
    let offsets_start = store + 8;
    if offsets_start
        .checked_add(subtable_count.saturating_mul(4))
        .is_none_or(|e| e > end)
    {
        return [search; 3];
    }
    // Price regions by the fvar COORDINATE count (capped at 64 by
    // `fvar_coords_len`), not the region list's axis count: the
    // evaluation loop iterates the font's variation coordinates
    // (one per fvar axis), so a crafted region-list axis count of 0
    // underpriced the walk and one of 64 overpriced a 1-axis face.
    // No parseable fvar means no coordinates — no per-axis work.
    let _ = region_list_rel;
    let axes = fvar_range
        .map(|(off, len)| fvar_coords_len(data.get(off..off + len)))
        .unwrap_or(0) as u64;
    let mut works = [search; 3];
    for (idx, tag) in [b"hasc".as_slice(), b"hdsc".as_slice(), b"hlgp".as_slice()]
        .into_iter()
        .enumerate()
    {
        // Binary search the records by value tag (records are sorted
        // by tag in a valid table; ttf-parser binary-searches too),
        // keeping the LAST duplicate: a crafted table repeating a
        // tag priced the first hit the search happened to land on,
        // while the effective record (last-wins, like every other
        // table/record lookup here) is the final duplicate.
        let (mut lo, mut hi) = (0usize, count);
        let mut found = None;
        while lo < hi {
            let mid = lo + (hi - lo) / 2;
            let at = records_start + mid * 8;
            match data.get(at..at + 4) {
                Some(rec_tag) if rec_tag == tag => {
                    found = Some(mid);
                    lo = mid + 1;
                }
                Some(rec_tag) if rec_tag < tag => lo = mid + 1,
                Some(_) => hi = mid,
                None => break,
            }
        }
        let Some(rec_idx) = found else {
            continue;
        };
        let rec_at = records_start + rec_idx * 8;
        let Some(outer) = sfnt_be_u16(data, rec_at + 4).map(|v| v as usize) else {
            continue;
        };
        if outer >= subtable_count {
            continue;
        }
        let Some(sub_rel) = sfnt_be_u32(data, offsets_start + outer * 4).map(|v| v as usize) else {
            continue;
        };
        let Some(sub) = store.checked_add(sub_rel).filter(|s| *s + 6 <= end) else {
            continue;
        };
        let Some(region_index_count) = sfnt_be_u16(data, sub + 4).map(|v| v as u64) else {
            continue;
        };
        // The delta-set walk reads the region-index array and then
        // evaluates every region-indexed delta (regions × axes).
        if (sub + 6)
            .checked_add((region_index_count as usize).saturating_mul(2))
            .is_none_or(|e| e > end)
        {
            works[idx] = search.saturating_add(FLAT);
            continue;
        }
        works[idx] = search
            .saturating_add(FLAT)
            .saturating_add(region_index_count.saturating_mul(16u64.saturating_add(axes)));
    }
    works
}

/// Number of legacy `kern` subtables in the primary face: the
/// per-pair `kern` scan work scales with the subtable count actually
/// walked, not a flat charge. GPOS pair-adjustment lookups are NOT
/// counted: `ab_glyph`'s `kern` scans only the legacy `kern` table,
/// and a crafted GPOS lookup list (65535 lookups × 65535 subtables)
/// charged ~6.9e10 of phantom work, saturating the scan budget on the
/// first pair. All offsets are bounds-checked through
/// `sfnt_be_u16/u32` (`None` breaks the walk), so a crafted directory
/// cannot inflate the count past what the buffer can describe.
fn kern_subtable_count(data: &[u8]) -> u64 {
    kern_subtable_count_at(data, 0)
}

/// [`kern_subtable_count`] for the face at `face_index`.
fn kern_subtable_count_at(data: &[u8], face_index: usize) -> u64 {
    let mut total: u64 = 0;
    if let Some(base) = font_face_bases(data).into_iter().nth(face_index) {
        if let Some(num_tables) = sfnt_be_u16(data, base + 4) {
            // Last record wins per tag, mirroring ttf-parser's table lookup.
            let mut kern_off = None;
            for rec in 0..num_tables as usize {
                let at = base + 12 + rec * 16;
                if data.get(at..at + 4) == Some(b"kern") {
                    kern_off = sfnt_be_u32(data, at + 8).map(|o| o as usize);
                }
            }
            if let Some(off) = kern_off {
                // kern header: version u16, nTables u16.
                total = total.saturating_add(u64::from(sfnt_be_u16(data, off + 2).unwrap_or(0)));
            }
        }
    }
    total
}

/// [`TextMetrics`] for an `ab_glyph` font at a Wallpaper Engine `pointsize`.
pub struct FontMetrics<'a> {
    font: &'a FontVec,
    scale: PxScale,
    /// Pointsize before any cap scaling (the value `text_px_scale` clamped).
    base_pointsize: f32,
    /// Cap shrink applied *outside* the [`text_px_scale`] clamp (1.0 normally).
    scale_factor: f32,
    /// Memoised `advance` results by char (covers the fallback-font
    /// branch too, whose per-char lookup re-walks every fallback face).
    advance_cache: std::cell::RefCell<HashMap<char, f32>>,
    /// Memoised `kern` results by char pair.
    kern_cache: std::cell::RefCell<HashMap<(char, char), f32>>,
    /// Per-char primary glyph id + fallback resolution, shared by the
    /// `advance` and `kern` paths: `kern` alone re-ran
    /// `fallback_font_for`/`glyph_id` (linear cmap walks) on every pair
    /// cache miss, so pair-diverse text over a cmap-heavy face paid a
    /// full walk per distinct pair instead of per distinct char.
    glyph_cache: std::cell::RefCell<
        HashMap<
            char,
            (
                ab_glyph::GlyphId,
                Option<(&'static FontRef<'static>, ab_glyph::GlyphId)>,
            ),
        >,
    >,
    /// Frozen vertical metrics: `as_scaled` re-parses variation deltas
    /// (mvar/gvar phantoms on variable fonts) per call, and layout asked
    /// per line — freeze each once per instance instead.
    ascent_cache: std::cell::Cell<Option<f32>>,
    descent_cache: std::cell::Cell<Option<f32>>,
    line_gap_cache: std::cell::Cell<Option<f32>>,
    /// Per-instance `mvar` delta-work estimates `[hasc, hdsc, hlgp]`,
    /// computed once from the raw table (see `mvar_tag_works`) and
    /// charged once per tag (`mvar_charged_mask`):
    /// `as_scaled().ascent()` etc. otherwise re-evaluate the
    /// variation-store delta sets uncharged on every fresh instance.
    mvar_work_cache: std::cell::Cell<Option<[u64; 3]>>,
    mvar_charged_mask: std::cell::Cell<u8>,
    /// Weighted scan work performed by this instance (see
    /// [`MAX_METRICS_SCAN_WORK`]): charged on every cache-miss cmap /
    /// fallback / kern / advance scan, drained into the raster budget
    /// by `rasterize` via `take_scan_work`.
    scan_work: std::cell::Cell<u64>,
    /// Weighted cost of one cmap scan of this face (`cmap_scan_cost`).
    scan_cost: u64,
    /// Per-face contents hashes computed by this instance (keyed by
    /// buffer pointer + length, with the bounded directory sample the
    /// hash was computed under, valid while the borrowed fonts live):
    /// the `gvar` precheck's contents hashing runs once per font
    /// identity instead of per glyph, and that one-time cost is
    /// charged to this instance's `scan_work` rather than going
    /// uncounted. A hit is trusted only after the ≤4 KiB strided
    /// directory sample verifies equal (O(1) sample-hash compare);
    /// a changed sample recomputes the full hash on that miss only.
    gvar_contents_hashes: std::cell::RefCell<HashMap<(usize, usize), (u64, u64)>>,
    /// Delta-set identities whose regions×axes evaluation work this
    /// instance has already charged (keyed by buffer pointer + length +
    /// gvar table offset + glyph-variation range start): `h_advance`
    /// on a variable font re-evaluates the glyph's delta set, and
    /// glyphs sharing a delta set are charged once per instance.
    delta_set_charged: std::cell::RefCell<std::collections::HashSet<(usize, usize, usize, usize)>>,
    /// Per-face `gvar` ranges memoised per instance (keyed by buffer
    /// pointer + length + face index, with the directory-walk charge
    /// the ranges cost to find): `glyph_delta_set_work_at` otherwise
    /// re-walked `font_face_bases` and the whole face directory for
    /// every glyph's delta-set charge.
    gvar_face_ranges_cache:
        std::cell::RefCell<HashMap<(usize, usize, usize), (Vec<(usize, usize)>, u64)>>,
    /// Shared CFF INDEX memo across this instance's gvar-gate verdicts:
    /// a fresh memo per glyph re-parsed the CharStrings directory for
    /// every miss; the shared memo parses it once per instance and its
    /// directory-parse work is charged to `scan_work`.
    cff_memo: std::cell::RefCell<CffIndexMemo>,
    /// GPOS/kern subtable count for this face, parsed once per instance
    /// (`None` until the first kern lookup): the per-pair kern charge
    /// scales with the subtable count actually scanned.
    kern_subtable_cache: std::cell::Cell<Option<u64>>,
    /// Horizontal scale factor (`scale.x / height_unscaled`) computed
    /// ONCE per instance from the unscaled glyph metrics: calling
    /// `as_scaled` per advance/kern miss re-evaluated the height
    /// (mvar deltas on variable fonts) on every miss. Charged through
    /// the existing mvar machinery (`charge_mvar_tag`) on first use.
    h_scale_factor_cache: std::cell::Cell<Option<f32>>,
    /// Per-fallback-face horizontal scale factors, same computation
    /// keyed by (buffer pointer, length, face identity) — faces of one
    /// `.ttc` collection share the buffer identity, so the face index
    /// (identity of the `FontRef` in its static faces slice) must be
    /// part of the key or every face of a collection read the first
    /// face's factor. Charged once per face on first use.
    fallback_h_scale_cache: std::cell::RefCell<HashMap<(usize, usize, usize), f32>>,
    /// Per-fallback-face `text_px_scale` at this instance's base
    /// pointsize, keyed by (buffer pointer, length, face identity,
    /// pointsize bits): the mvar-height evaluation inside
    /// `text_px_scale` re-ran for every fallback glyph otherwise.
    fallback_px_scale_cache: std::cell::RefCell<HashMap<(usize, usize, usize, u32), f32>>,
}

impl<'a> FontMetrics<'a> {
    pub fn new(font: &'a FontVec, pointsize: f32) -> Self {
        let metrics = Self {
            font,
            scale: PxScale::from(text_px_scale(font, pointsize)),
            base_pointsize: pointsize,
            scale_factor: 1.0,
            advance_cache: std::cell::RefCell::new(HashMap::new()),
            kern_cache: std::cell::RefCell::new(HashMap::new()),
            glyph_cache: std::cell::RefCell::new(HashMap::new()),
            ascent_cache: std::cell::Cell::new(None),
            descent_cache: std::cell::Cell::new(None),
            line_gap_cache: std::cell::Cell::new(None),
            mvar_work_cache: std::cell::Cell::new(None),
            mvar_charged_mask: std::cell::Cell::new(0),
            scan_work: std::cell::Cell::new(0),
            scan_cost: cmap_scan_cost(font.font_data()),
            gvar_contents_hashes: std::cell::RefCell::new(HashMap::new()),
            delta_set_charged: std::cell::RefCell::new(std::collections::HashSet::new()),
            gvar_face_ranges_cache: std::cell::RefCell::new(HashMap::new()),
            cff_memo: std::cell::RefCell::new(CffIndexMemo::default()),
            kern_subtable_cache: std::cell::Cell::new(None),
            h_scale_factor_cache: std::cell::Cell::new(None),
            fallback_h_scale_cache: std::cell::RefCell::new(HashMap::new()),
            fallback_px_scale_cache: std::cell::RefCell::new(HashMap::new()),
        };
        metrics.charge_height_mvar();
        metrics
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
        let metrics = Self {
            font,
            scale: PxScale::from(text_px_scale(font, pointsize) * factor),
            base_pointsize: pointsize,
            scale_factor: factor,
            advance_cache: std::cell::RefCell::new(HashMap::new()),
            kern_cache: std::cell::RefCell::new(HashMap::new()),
            glyph_cache: std::cell::RefCell::new(HashMap::new()),
            ascent_cache: std::cell::Cell::new(None),
            descent_cache: std::cell::Cell::new(None),
            line_gap_cache: std::cell::Cell::new(None),
            mvar_work_cache: std::cell::Cell::new(None),
            mvar_charged_mask: std::cell::Cell::new(0),
            scan_work: std::cell::Cell::new(0),
            scan_cost: cmap_scan_cost(font.font_data()),
            gvar_contents_hashes: std::cell::RefCell::new(HashMap::new()),
            delta_set_charged: std::cell::RefCell::new(std::collections::HashSet::new()),
            gvar_face_ranges_cache: std::cell::RefCell::new(HashMap::new()),
            cff_memo: std::cell::RefCell::new(CffIndexMemo::default()),
            kern_subtable_cache: std::cell::Cell::new(None),
            h_scale_factor_cache: std::cell::Cell::new(None),
            fallback_h_scale_cache: std::cell::RefCell::new(HashMap::new()),
            fallback_px_scale_cache: std::cell::RefCell::new(HashMap::new()),
        };
        metrics.charge_height_mvar();
        metrics
    }

    fn scan_exhausted(&self) -> bool {
        self.scan_work.get() >= MAX_METRICS_SCAN_WORK
    }

    fn charge_scan(&self, cost: u64) {
        self.scan_work
            .set(self.scan_work.get().saturating_add(cost));
    }

    /// Drains the weighted scan work accrued since the last drain
    /// (the rasterize path charges it against its pixel budget).
    fn take_scan_work(&self) -> u64 {
        self.scan_work.take()
    }

    /// Cached per-instance `mvar` work estimate for tag `idx`
    /// (0=hasc, 1=hdsc, 2=hlgp): computed once from the raw table,
    /// reused by every vertical-metric path of this instance.
    fn mvar_work(&self, idx: usize) -> u64 {
        if let Some(works) = self.mvar_work_cache.get() {
            return works[idx];
        }
        let works = mvar_tag_works(self.font.font_data());
        self.mvar_work_cache.set(Some(works));
        works[idx]
    }

    /// Charges tag `idx`'s mvar work to `scan_work` ONCE per instance
    /// (later tags/height calls reuse the cached estimate and the
    /// charged-once mask) and returns the estimate.
    fn charge_mvar_tag(&self, idx: usize) -> u64 {
        let work = self.mvar_work(idx);
        let bit = 1u8 << idx;
        if self.mvar_charged_mask.get() & bit == 0 {
            self.mvar_charged_mask
                .set(self.mvar_charged_mask.get() | bit);
            self.charge_scan(work);
        }
        work
    }

    /// Charges the height-path (`hasc`+`hdsc`) mvar evaluations the
    /// constructor's `text_px_scale` call already paid via
    /// `height_unscaled` — only when that call actually ran them
    /// (in-budget: the gate in `text_px_scale` used the raw `hhea`
    /// height instead, so nothing was evaluated to charge).
    fn charge_height_mvar(&self) {
        let height_work = self.mvar_work(0).saturating_add(self.mvar_work(1));
        if height_work <= MAX_MVAR_WORK {
            self.charge_mvar_tag(0);
            self.charge_mvar_tag(1);
        }
    }

    /// Horizontal scale factor for this instance's primary face
    /// (`scale.x / height_unscaled`), computed once and cached:
    /// `ScaledFont::h_advance`/`kern` are then
    /// `factor * font.h_advance_unscaled(gid)` /
    /// `factor * font.kern_unscaled(a, b)` with no per-miss
    /// `as_scaled` (which re-evaluated the mvar height deltas every
    /// call). The height evaluation is gated and charged through the
    /// mvar machinery exactly like `ascent` (raw `hhea` height when
    /// over the mvar budget or past the scan-work cap).
    fn h_scale_factor(&self) -> f32 {
        if let Some(f) = self.h_scale_factor_cache.get() {
            return f;
        }
        let work = self
            .charge_mvar_tag(0)
            .saturating_add(self.charge_mvar_tag(1));
        let height = if work > MAX_MVAR_WORK || self.scan_exhausted() {
            raw_hhea_height(self.font.font_data()).unwrap_or(0.0)
        } else {
            self.font.height_unscaled()
        };
        let factor = if height.is_finite() && height > 0.0 {
            self.scale.x / height
        } else {
            0.0
        };
        self.h_scale_factor_cache.set(Some(factor));
        factor
    }

    /// `h_scale_factor`-equivalent for a fallback face at pixel
    /// scale `scale_x`, cached per face identity and charged once
    /// per face (its own hasc+hdsc mvar work) on first use.
    fn fallback_h_scale_factor(&self, fb: &FontRef<'static>, scale_x: f32) -> f32 {
        let data = fb.font_data();
        // Face identity in the key: faces of one `.ttc` share
        // (ptr, len) over the whole collection buffer but carry
        // different heights — the static `FontRef`'s own address is
        // its face index surrogate (ab_glyph exposes no index).
        let key = (
            data.as_ptr() as usize,
            data.len(),
            fb as *const FontRef<'static> as usize,
        );
        if let Some(&f) = self.fallback_h_scale_cache.borrow().get(&key) {
            return f;
        }
        let face_index = fallback_face_index(fb);
        let works = mvar_tag_works_at(data, face_index);
        let work = works[0].saturating_add(works[1]);
        self.charge_scan(work);
        let height = if work > MAX_MVAR_WORK || self.scan_exhausted() {
            raw_hhea_height_at(data, face_index).unwrap_or(0.0)
        } else {
            fb.height_unscaled()
        };
        let factor = if height.is_finite() && height > 0.0 {
            scale_x / height
        } else {
            0.0
        };
        cache_insert_bounded(&mut self.fallback_h_scale_cache.borrow_mut(), key, factor);
        factor
    }

    /// `text_px_scale` for a fallback face at `pointsize`, cached per
    /// face (keyed exactly like `fallback_h_scale_factor` plus the
    /// pointsize): the mvar height evaluation inside `text_px_scale`
    /// otherwise re-ran for every fallback glyph in both the advance
    /// and rasterize paths.
    fn fallback_px_scale(&self, fb: &FontRef<'static>, pointsize: f32) -> f32 {
        let data = fb.font_data();
        let key = (
            data.as_ptr() as usize,
            data.len(),
            fb as *const FontRef<'static> as usize,
            pointsize.to_bits(),
        );
        if let Some(&s) = self.fallback_px_scale_cache.borrow().get(&key) {
            return s;
        }
        let s = text_px_scale_at(fb, pointsize, fallback_face_index(fb));
        cache_insert_bounded(&mut self.fallback_px_scale_cache.borrow_mut(), key, s);
        s
    }

    /// Scaled raw-`hhea` metric (no mvar delta) for `kind`
    /// (0=ascender, 1=descender, 2=line-gap): the fail-soft value
    /// when the mvar evaluation is gated over budget.
    ///
    /// The divisor is the raw height (ascender − descender), NOT
    /// units-per-em: `ab_glyph`'s scaled metrics divide by
    /// `height_unscaled` (`v_scale_factor = scale.y /
    /// height_unscaled`, and `PxScale.y` IS the scaled height), so
    /// dividing by upem here scaled the fail-soft ascent/descent by
    /// height/upem relative to the in-budget path.
    fn raw_hhea_scaled(&self, kind: usize) -> f32 {
        let height = raw_hhea_height(self.font.font_data()).filter(|h| h.is_finite() && *h > 0.0);
        match (raw_hhea_metric(self.font.font_data(), kind), height) {
            (Some(v), Some(h)) => v * self.scale.y / h,
            _ => 0.0,
        }
    }

    /// [`glyph_gvar_work_over_budget`] with the face's one-time
    /// contents hashing charged to this instance's `scan_work` on
    /// first sight of the face: verdicts are memoised per font
    /// identity, so per-glyph lookups after the first pay only the
    /// memoised verdict, never another whole-face hash.
    fn gvar_over_budget_charged<F: Font>(&self, font: &F, glyph_id: u32) -> bool {
        let data = font.font_data();
        if data.is_empty() {
            return glyph_gvar_work_over_budget(font, glyph_id);
        }
        let id = (data.as_ptr() as usize, data.len());
        // Bounded sample first: the per-instance entry is trusted only
        // while its ≤4 KiB strided directory sample still verifies
        // equal (sample-hash compare is O(1)); a miss — first sight of
        // this identity, or a changed directory at a reused address —
        // pays the full contents hash once and is charged for it.
        let (sample, sample_work) = font_dir_sample_hash_with_work(data);
        // The verification sample is recomputed on every call (hit or
        // miss): charge the bytes hashed for it every time instead of
        // only charging the miss path below — a hit previously
        // verified this face's identity for free per glyph.
        self.charge_scan(sample_work);
        let contents_hash = {
            let seen = self.gvar_contents_hashes.borrow();
            seen.get(&id)
                .and_then(|(s, h)| (*s == sample).then_some(*h))
        };
        let contents_hash = match contents_hash {
            Some(h) => h,
            None => {
                let (h, fingerprint_bytes, computed, key_work) =
                    font_contents_hash_memoized_with_work(data);
                // The one-time hashing for this face identity, charged
                // to this instance's scan-work budget: on a global memo
                // hit the directory/contents hash was NOT computed this
                // call, so only the bounded fingerprint bytes + the
                // actual key-tables hash bytes the key computation read
                // are charged; the whole-buffer charge (data.len()
                // plus the directory-record scan) applies only when the
                // directory was actually computed this call.
                let charge = if computed {
                    (data.len() as u64)
                        .saturating_add(font_dir_records_bytes(data))
                        .saturating_add(fingerprint_bytes)
                        .saturating_add(key_work)
                } else {
                    fingerprint_bytes.saturating_add(key_work)
                };
                self.charge_scan(charge);
                self.gvar_contents_hashes
                    .borrow_mut()
                    .insert(id, (sample, h));
                h
            }
        };
        // Shared per-instance CFF memo (directory parses shared across
        // verdicts, not re-parsed per glyph); the expansion/directory
        // work estimate is charged to this instance's scan budget.
        let (verdict, work) = {
            let mut memo = self.cff_memo.borrow_mut();
            glyph_gvar_work_estimate_with_hash_memo(font, glyph_id, contents_hash, &mut memo)
        };
        if work > 0 {
            self.charge_scan(work);
        }
        verdict
    }

    /// Per-face `gvar` ranges (+ directory-walk charge) memoised on
    /// this instance: the face directory walk runs once per face per
    /// instance instead of per glyph. Keyed by buffer pointer +
    /// length + face index like the other per-face caches (faces of
    /// one `.ttc` share the buffer identity, so the face index must
    /// be part of the key).
    fn gvar_face_ranges(&self, data: &[u8], face_index: usize) -> (Vec<(usize, usize)>, u64) {
        let key = (data.as_ptr() as usize, data.len(), face_index);
        if let Some(hit) = self.gvar_face_ranges_cache.borrow().get(&key) {
            return hit.clone();
        }
        let (_, dir_work) = gvar_table_ranges_with_work(data);
        let ranges = gvar_ranges_for_face_at(data, face_index);
        let value = (ranges, dir_work);
        cache_insert_bounded(
            &mut self.gvar_face_ranges_cache.borrow_mut(),
            key,
            value.clone(),
        );
        value
    }

    /// Charges the delta-set evaluation work `h_advance` is about to
    /// pay for `glyph_id` (regions × axes: the tuple parse is cached
    /// per delta-set id, but the phantom-point evaluation itself runs
    /// per glyph on every `h_advance`, so the work is charged per
    /// glyph evaluation — glyphs sharing a set do not share the
    /// charge; static faces charge the flat advance cost). Returns
    /// nothing: the caller re-checks `scan_exhausted` and fails soft
    /// to the nominal advance instead of paying the evaluation past
    /// the cap.
    fn charge_delta_set_work<F: Font>(&self, font: &F, glyph_id: u32, face_index: usize) {
        let data = font.font_data();
        if data.is_empty() {
            self.charge_scan(64);
            return;
        }
        let (ranges, dir_work) = self.gvar_face_ranges(data, face_index);
        let (work, set_id, ranges_scanned) =
            glyph_delta_set_work_ranges(data, &ranges, dir_work, glyph_id);
        // The range walk itself (one directory record + header parse
        // per `gvar` range) is charged per glyph at 16/record (the
        // `kern` subtable unit) on top of the evaluated work — a
        // crafted multi-record directory previously walked it free.
        let scan_cost = ranges_scanned.saturating_mul(16);
        let Some((table_off, range_start)) = set_id.filter(|_| work > 0) else {
            // Flat charge: the directory walk that produced no delta
            // set (`dir_work` is already inside `work` on the evaluated
            // path below, but the flat branch discarded it and walked
            // the directory free).
            self.charge_scan(64u64.saturating_add(scan_cost).saturating_add(dir_work));
            return;
        };
        let key = (data.as_ptr() as usize, data.len(), table_off, range_start);
        {
            // Remember the set was parsed (bounded), but do NOT skip
            // the charge on later glyphs: each `h_advance` re-evaluates
            // the set's phantom points for its own glyph.
            let mut charged = self.delta_set_charged.borrow_mut();
            if charged.len() >= MAX_METRICS_GLYPH_CACHE {
                charged.clear();
            }
            charged.insert(key);
        }
        self.charge_scan(work.max(64).saturating_add(scan_cost));
    }

    /// Per-pair scan charge for `kern`: a flat base plus a per-subtable
    /// term from this face's legacy `kern` subtable count (parsed once
    /// per instance), instead of a flat charge regardless of subtables.
    fn kern_scan_charge(&self) -> u64 {
        if let Some(subs) = self.kern_subtable_cache.get() {
            return 64 + subs.saturating_mul(16);
        }
        let subs = kern_subtable_count(self.font.font_data());
        self.kern_subtable_cache.set(Some(subs));
        64 + subs.saturating_mul(16)
    }

    /// Cached `(primary glyph id, fallback face + its glyph id)` for `c`:
    /// one cmap resolution per distinct char per instance, shared by the
    /// `advance` and `kern` paths (the rasterize loop has its own cache).
    /// Cache misses charge their cmap/fallback scan work (weighted by
    /// the face's cmap subtable count); past the per-instance work cap
    /// the resolution fails soft to the `.notdef` id with no fallback
    /// instead of paying another walk.
    fn cached_glyph(
        &self,
        c: char,
    ) -> (
        ab_glyph::GlyphId,
        Option<(&'static FontRef<'static>, ab_glyph::GlyphId)>,
    ) {
        if let Some(&v) = self.glyph_cache.borrow().get(&c) {
            return v;
        }
        if self.scan_exhausted() {
            return (ab_glyph::GlyphId(0), None);
        }
        self.charge_scan(self.scan_cost);
        let primary = self.font.glyph_id(c);
        let fallback = if primary.0 == 0 {
            // `fallback_font_for` re-walks the primary cmap and then
            // every fallback face's cmap for this char.
            self.charge_scan(512 + self.scan_cost);
            fallback_font_for(self.font, c).map(|fb| (fb, fb.glyph_id(c)))
        } else {
            None
        };
        let v = (primary, fallback);
        cache_insert_bounded(&mut self.glyph_cache.borrow_mut(), c, v);
        v
    }
}

/// `ab_glyph` scale (ascent-to-descent height in units) for `pointsize`.
pub fn text_px_scale<F: Font>(font: &F, pointsize: f32) -> f32 {
    text_px_scale_at(font, pointsize, 0)
}

/// [`text_px_scale`] for the face at `face_index` in the font's
/// collection (fallback faces of a `.ttc` gate on THEIR mvar/hhea).
pub fn text_px_scale_at<F: Font>(font: &F, pointsize: f32, face_index: usize) -> f32 {
    let pointsize = if pointsize.is_finite() && pointsize > 0.0 {
        pointsize
    } else {
        DEFAULT_POINT_SIZE
    };
    let em = pointsize * TEXT_UNITS_PER_POINT;
    // `height_unscaled` evaluates the hasc+hdsc mvar delta sets; over
    // the mvar work cap, fail soft to the raw `hhea` height (no delta)
    // instead of paying an unbounded regions×axes walk per call.
    // `FontMetrics` charges the in-budget evaluation once per
    // instance (see `charge_height_mvar`).
    let height_work = {
        let works = mvar_tag_works_at(font.font_data(), face_index);
        works[0].saturating_add(works[1])
    };
    let ratio = font
        .units_per_em()
        .filter(|u| *u > 0.0)
        .map(|u| {
            let height = if height_work > MAX_MVAR_WORK {
                raw_hhea_height_at(font.font_data(), face_index).unwrap_or(0.0)
            } else {
                font.height_unscaled()
            };
            height / u
        })
        .filter(|r| r.is_finite() && *r > 0.0)
        .unwrap_or(1.0);
    (em * ratio).clamp(1.0, 4096.0)
}

// Whether outlining this glyph would pay more than
// `MAX_GVAR_WORK` of `gvar` tuple×point work, by the same
// raw-table precheck `cached_outline_glyph` runs before `outline()`
// — but *before* `ScaledFont::h_advance`, which on a variable font
// without `hvar` recomputes the glyph's phantom points (the same
// tuple×point work) with no budget gate at all. A crafted face
// could freeze every fresh `FontMetrics` for ~1e8 steps per char
// there, long before any raster budget existed; the precheck walks
// only headers and charges the estimate without executing it.
// Shared per-face precheck verdicts, keyed by (face buffer pointer,
// buffer length, contents hash, glyph id): persisted in thread-local
// storage across `FontMetrics` instances so a fresh instance per text
// layer (or per frame) does not re-materialize the CFF1 CharStrings
// INDEX and 64K charset map — and re-simulate the expansion — for every
// distinct character. Pointer+length alone was NOT an allocation-valid
// identity: a freed font's address reused by a different same-length
// font inherited the stale verdicts. The contents hash (and the
// directory hash for the ranges cache) bounds retention by the existing
// bounded-cache eviction past `MAX_METRICS_GLYPH_CACHE` entries.
thread_local! {
    /// Keyed by (buffer pointer, buffer length, contents hash, glyph
    /// id): pointer+length alone outlived the allocation — a
    // different same-length font allocated at a reused address
    // inherited the previous font's verdicts. The contents hash makes
    // the key an allocation-valid identity (same bytes ⇒ same verdict;
    // different bytes at a reused address miss and recompute).
    static FACE_GVAR_PRECHECK_CACHE: std::cell::RefCell<HashMap<(usize, usize, u64, u32), bool>> =
        std::cell::RefCell::new(HashMap::new());
    /// Per-face `gvar` table ranges (one directory scan per face
    /// identity), so the cheap tuple gate below stays cheap per glyph.
    /// Keyed by (pointer, length, directory hash): the ranges are a
    /// pure function of the sfnt directory bytes, so a reused address
    /// with a different directory misses instead of serving the old
    /// font's ranges, while an identical directory (same ranges)
    /// legitimately hits.
    static FACE_GVAR_TABLES_CACHE: std::cell::RefCell<
        HashMap<(usize, usize, u64), Rc<Vec<(usize, usize)>>>,
    > = std::cell::RefCell::new(HashMap::new());
    /// Pool for `gvar` ranges entries too large for the aggregate
    /// range-cache budget (a crafted multi-face directory makes one
    /// ranges vec tens of MiB): keyed by the same
    /// (pointer, length, directory hash), so a large entry is retained
    /// and reused per glyph instead of rescanning the whole directory
    /// on every glyph's tuple gate.
    static FACE_GVAR_LARGE_TABLES_CACHE: std::cell::RefCell<
        HashMap<(usize, usize, u64), Rc<Vec<(usize, usize)>>>,
    > = std::cell::RefCell::new(HashMap::new());
    /// Whole-font contents hash memoised per buffer identity
    /// (pointer + length + directory hash + `gvar` table-bytes hash):
    /// the hash itself is computed ONCE per face buffer instead of
    /// re-reading the whole font on every advance miss (per distinct
    /// glyph). The directory hash alone was NOT a strong identity —
    /// two different fonts at a reused address with the same-length
    /// buffer and identical directory records (same table offsets/
    /// lengths, different contents) collided — so the key also hashes
    /// the `gvar` table bytes (the bounded region directory ranges
    /// delimit), recomputed per call.
    static FACE_CONTENTS_HASH_CACHE: std::cell::RefCell<HashMap<(usize, usize, u64, u64, u64), u64>> =
        std::cell::RefCell::new(HashMap::new());
    /// Directory hash memoised once per buffer identity (pointer +
    /// length + full-directory fingerprint): `font_dir_hash` rescans
    /// every directory record (up to 65535 tables on a crafted face)
    /// on every contents/tables cache miss; the memoised form pays
    /// that scan once per face buffer.
    static FACE_DIR_HASH_CACHE: std::cell::RefCell<HashMap<(usize, usize, u64), (u64, u64)>> =
        std::cell::RefCell::new(HashMap::new());
    /// Directory ranges of the tables the contents-hash memo key
    /// samples (`fvar`/`glyf`/`loca`/`head`/`maxp`, plus `gvar`):
    /// keyed by (pointer, length, directory hash) like the gvar
    /// ranges cache, so the directory scan runs once per face buffer.
    static FACE_KEY_TABLES_CACHE: std::cell::RefCell<
        HashMap<(usize, usize, u64), Rc<Vec<([u8; 4], usize, usize)>>>,
    > = std::cell::RefCell::new(HashMap::new());
    /// Aggregate retained bytes across the two Rc range caches above
    /// (their per-cache entry cap bounds counts, not the size of each
    /// ranges vec — a crafted 65535-record directory makes one entry
    /// ~1 MiB): inserts past the aggregate budget clear both caches.
    static RANGE_CACHE_AGGREGATE_BYTES: std::cell::Cell<usize> = std::cell::Cell::new(0);
}

/// Aggregate byte budget for the thread-local range caches.
const MAX_RANGE_CACHE_AGGREGATE_BYTES: usize = 16 << 20;

/// Byte budget for the large-`gvar`-ranges pool: entries past the
/// aggregate range budget pool here instead of dropping, sized to
/// retain a crafted maximum directory's ranges (64 faces × 65535
/// records × 16 bytes ≈ 64 MiB) with headroom for a second entry.
const MAX_LARGE_GVAR_RANGES_BYTES: usize = 128 << 20;

/// Inserts a ranges vec into a thread-local range cache under the
/// aggregate byte budget: when the estimated retained bytes would
/// exceed the budget, both range caches are cleared first (fail-soft:
/// the next lookup simply recomputes its ranges).
fn insert_range_cache<K, T>(
    cache: &'static std::thread::LocalKey<std::cell::RefCell<HashMap<K, Rc<Vec<T>>>>>,
    key: K,
    value: Rc<Vec<T>>,
) where
    K: Eq + std::hash::Hash + Clone,
{
    let bytes = std::mem::size_of_val(value.as_slice()).saturating_add(128);
    // A single entry larger than the whole aggregate budget is never
    // retained (checking only the projected total cleared the caches
    // and then retained the oversized entry anyway, thrashing both).
    if bytes > MAX_RANGE_CACHE_AGGREGATE_BYTES {
        return;
    }
    let over = RANGE_CACHE_AGGREGATE_BYTES
        .with(|c| c.get().saturating_add(bytes) > MAX_RANGE_CACHE_AGGREGATE_BYTES);
    if over {
        FACE_GVAR_TABLES_CACHE.with(|c| c.borrow_mut().clear());
        FACE_KEY_TABLES_CACHE.with(|c| c.borrow_mut().clear());
        RANGE_CACHE_AGGREGATE_BYTES.with(|c| c.set(0));
    }
    cache.with(|c| {
        cache_insert_bounded(&mut c.borrow_mut(), key, value);
    });
    // Aggregate accounting from the caches' actual contents after the
    // insert: a bounded-cache eviction (or a same-key replacement)
    // during insert must not leave phantom bytes in the total.
    let total = FACE_GVAR_TABLES_CACHE
        .with(|c| {
            c.borrow()
                .values()
                .map(|v| std::mem::size_of_val(v.as_slice()).saturating_add(128))
                .fold(0usize, usize::saturating_add)
        })
        .saturating_add(FACE_KEY_TABLES_CACHE.with(|c| {
            c.borrow()
                .values()
                .map(|v| std::mem::size_of_val(v.as_slice()).saturating_add(128))
                .fold(0usize, usize::saturating_add)
        }));
    RANGE_CACHE_AGGREGATE_BYTES.with(|c| c.set(total));
}

/// Retains a large `gvar` ranges entry in the pool cache (see
/// `FACE_GVAR_LARGE_TABLES_CACHE`): past the pool budget the pool is
/// cleared first (fail-soft, mirroring the aggregate range caches);
/// a single entry larger than the whole pool budget is dropped.
fn insert_large_gvar_ranges(key: (usize, usize, u64), value: Rc<Vec<(usize, usize)>>) {
    let bytes = std::mem::size_of_val(value.as_slice()).saturating_add(128);
    if bytes > MAX_LARGE_GVAR_RANGES_BYTES {
        return;
    }
    FACE_GVAR_LARGE_TABLES_CACHE.with(|c| {
        let mut map = c.borrow_mut();
        map.remove(&key);
        let total: usize = map
            .values()
            .map(|v| std::mem::size_of_val(v.as_slice()).saturating_add(128))
            .fold(0usize, usize::saturating_add);
        if total.saturating_add(bytes) > MAX_LARGE_GVAR_RANGES_BYTES {
            map.clear();
        }
        map.insert(key, value);
    });
}

fn large_gvar_ranges(key: &(usize, usize, u64)) -> Option<Rc<Vec<(usize, usize)>>> {
    FACE_GVAR_LARGE_TABLES_CACHE.with(|c| c.borrow().get(key).cloned())
}

/// FNV-1a update over 8-byte chunks (the whole-face contents hash is
/// memoised once per buffer identity — see
/// [`font_contents_hash_memoized`] — so this runs once per face, not
/// per distinct glyph).
fn fnv1a_update(h: &mut u64, bytes: &[u8]) {
    const PRIME: u64 = 0x0000_0100_0000_01b3;
    let mut chunks = bytes.chunks_exact(8);
    for c in &mut chunks {
        *h ^= u64::from_le_bytes(c.try_into().unwrap_or([0; 8]));
        *h = h.wrapping_mul(PRIME);
    }
    for &b in chunks.remainder() {
        *h ^= u64::from(b);
        *h = h.wrapping_mul(PRIME);
    }
}

/// Whole-buffer contents hash: the identity component that keeps a
/// thread-local cache key valid after the buffer at a reused address
/// has been freed and a different same-length font allocated there.
fn font_contents_hash(data: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    fnv1a_update(&mut h, &(data.len() as u64).to_le_bytes());
    fnv1a_update(&mut h, data);
    h
}

/// [`font_contents_hash`] memoised once per buffer identity
/// (pointer + length + [`font_dir_hash_memoized`] + `gvar` bytes
/// hash + key-tables bytes hash): per-call cost after the first miss
/// is the memoised directory hash, the bounded `gvar`-region hash,
/// the bounded key-tables sample hash, and a map lookup, never
/// another whole-font read. A different font at a reused address
/// misses whenever its directory bytes OR its `gvar`/`fvar`/`glyf`/
/// `loca`/`head`/`maxp` table contents differ (the directory records
/// alone only pin tags/offsets/lengths — same-length fonts with
/// identical records but different glyph/header contents collided
/// on dir+gvar hashes alone); the memo is bounded like the other
/// per-face caches.
fn font_contents_hash_memoized(data: &[u8]) -> u64 {
    font_contents_hash_memoized_with_work(data).0
}

/// [`font_contents_hash_memoized`] plus the fingerprint bytes the
/// key computation read this call (the bounded `gvar` fingerprint —
/// on a global memo hit those bytes are still read to form the key),
/// for the per-instance `scan_work` charge. The fourth element is the
/// actual key-tables hash work (bytes read by
/// [`font_key_tables_hash_with_work`]) — also read on every key
/// computation, memo hit or miss, so it is charged on hits too instead
/// of passing free.
fn font_contents_hash_memoized_with_work(data: &[u8]) -> (u64, u64, bool, u64) {
    let (gvar_hash, fingerprint_bytes, gvar_dir_work) = font_gvar_bytes_hash(data);
    let (key_tables_hash, key_work) = font_key_tables_hash_with_work(data);
    // Directory-hash work for THIS key computation (sample recomputed
    // every call, full directory on a memo miss) plus the gvar-hash
    // key computation's own directory work: folded into the returned
    // key work so the caller charges it on hits too.
    let (dir_hash, dir_work) = font_dir_hash_memoized_with_work(data);
    let key_work = key_work
        .saturating_add(dir_work)
        .saturating_add(gvar_dir_work);
    let key = (
        data.as_ptr() as usize,
        data.len(),
        dir_hash,
        gvar_hash,
        key_tables_hash,
    );
    if let Some(h) = FACE_CONTENTS_HASH_CACHE.with(|c| c.borrow().get(&key).copied()) {
        return (h, fingerprint_bytes, false, key_work);
    }
    let h = font_contents_hash(data);
    FACE_CONTENTS_HASH_CACHE.with(|c| {
        cache_insert_bounded(&mut c.borrow_mut(), key, h);
    });
    (h, fingerprint_bytes, true, key_work)
}

// Memoised `gvar` bytes hash per face identity (pointer + length +
// directory hash): the hash participates in every contents-hash memo
// key computation, so without this memo a key computation re-read
// the whole `gvar` region on every call even though the ranges and
// directory were already memoised.
thread_local! {
    static FACE_GVAR_BYTES_HASH_CACHE: std::cell::RefCell<HashMap<(usize, usize, u64, u64), u64>> =
        std::cell::RefCell::new(HashMap::new());
}

/// Hash of exactly the `gvar` table bytes the precheck walks (each
/// directory-declared range, validated inside `data` by
/// [`gvar_table_ranges`]): the strong identity component for the
/// contents-hash memo — same directory records with different `gvar`
/// contents must not collide. Identical ranges (collections sharing
/// one `gvar`, repeated directory records) are hashed once, total
/// hashed bytes are capped (beyond the cap a head/strided/tail
/// sample covers each range, like [`font_key_tables_hash`]), and the
/// result is memoised per directory hash.
/// Returns the hash plus the fingerprint bytes read to key it
/// (charged once per instance by the caller) plus the directory-hash
/// bytes the ranges/key lookups hashed this call (kept separate so
/// the fingerprint total stays within its 1 MiB budget).
fn font_gvar_bytes_hash(data: &[u8]) -> (u64, u64, u64) {
    const MAX_GVAR_HASH_BYTES: usize = 8 << 20;
    const FULL_HASH_RANGE_BYTES: usize = 1 << 18;
    const HEAD_SAMPLE_BYTES: usize = 4096;
    const BLOCK_SAMPLE_BYTES: usize = 1024;
    const STRIDE_BLOCKS: usize = 64;
    // Total fingerprint byte budget across ALL ranges: the per-range
    // head+tail sample alone was uncapped (8 KiB × ranges — a crafted
    // directory with ~64k distinct `gvar` records read ~0.5 GiB per
    // key computation). Each range's share is `budget / ranges`
    // (head/tail split proportionally), so every range keeps some
    // sampled coverage instead of the budget dying on early ranges.
    const FINGERPRINT_BUDGET_BYTES: usize = 1 << 20;
    // Dedup identical ranges before hashing (sort + dedup keeps the
    // result order-stable regardless of directory record order).
    let (gvar_ranges, ranges_dir_work) = gvar_table_ranges_with_work(data);
    let mut ranges: Vec<(usize, usize)> = gvar_ranges.iter().copied().collect();
    ranges.sort_unstable();
    ranges.dedup();
    // The memo key must incorporate the gvar CONTENTS, not just the
    // directory hash: a different font at a reused address with the
    // same directory records (same ranges) but different gvar bytes
    // otherwise hit this memo and inherited the stale hash. The cheap
    // fingerprint (first 4 KiB + tail of each range, bounded) is
    // recomputed per call; the full capped hash below runs only on a
    // fingerprint miss.
    let mut fingerprint: u64 = 0xcbf2_9ce4_8422_2325;
    fnv1a_update(&mut fingerprint, &(ranges.len() as u64).to_le_bytes());
    let per_range = (FINGERPRINT_BUDGET_BYTES / ranges.len().max(1)).max(1);
    let mut fingerprint_budget = FINGERPRINT_BUDGET_BYTES;
    let mut fingerprint_bytes: u64 = 0;
    // Directory-hash bytes hashed by this call's ranges + key lookups,
    // returned separately for the caller's scan-work charge.
    let mut dir_work_total: u64 = ranges_dir_work;
    for &(off, len) in &ranges {
        fnv1a_update(&mut fingerprint, &(off as u64).to_le_bytes());
        fnv1a_update(&mut fingerprint, &(len as u64).to_le_bytes());
        let table = &data[off..off + len];
        // Head/tail takes within this range's share and the shared
        // remaining budget (rounding backstop: total reads never pass
        // the budget even when shares round up).
        let head = HEAD_SAMPLE_BYTES
            .min(len)
            .min(per_range.div_ceil(2))
            .min(fingerprint_budget);
        fnv1a_update(&mut fingerprint, &table[..head]);
        fingerprint_budget -= head;
        fingerprint_bytes += head as u64;
        if len > head {
            let tail_take = HEAD_SAMPLE_BYTES
                .min(len)
                .min(per_range.saturating_sub(head.min(per_range)))
                .min(fingerprint_budget);
            if tail_take > 0 {
                let tail_at = len - tail_take;
                fnv1a_update(&mut fingerprint, &(tail_at as u64).to_le_bytes());
                fnv1a_update(&mut fingerprint, &table[tail_at..]);
                fingerprint_budget -= tail_take;
                fingerprint_bytes += tail_take as u64;
            }
        }
    }
    let (dir_hash, dir_work) = font_dir_hash_memoized_with_work(data);
    dir_work_total = dir_work_total.saturating_add(dir_work);
    let key = (data.as_ptr() as usize, data.len(), dir_hash, fingerprint);
    if let Some(hit) = FACE_GVAR_BYTES_HASH_CACHE.with(|c| c.borrow().get(&key).copied()) {
        return (hit, fingerprint_bytes, dir_work_total);
    }
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    let mut budget = MAX_GVAR_HASH_BYTES;
    for &(off, len) in &ranges {
        fnv1a_update(&mut h, &(off as u64).to_le_bytes());
        fnv1a_update(&mut h, &(len as u64).to_le_bytes());
        if budget == 0 {
            continue;
        }
        let table = &data[off..off + len];
        if len <= FULL_HASH_RANGE_BYTES {
            let take = len.min(budget);
            fnv1a_update(&mut h, &table[..take]);
            budget -= take;
            continue;
        }
        // Sampled coverage beyond the full-hash cap: head, evenly
        // strided middle blocks (offsets hashed), then the tail.
        let head_len = HEAD_SAMPLE_BYTES.min(budget).min(len);
        fnv1a_update(&mut h, &table[..head_len]);
        budget -= head_len;
        let tail_len = HEAD_SAMPLE_BYTES.min(len - head_len);
        let middle_end = len - tail_len;
        if middle_end > head_len && budget > 0 {
            let stride = ((middle_end - head_len) / STRIDE_BLOCKS).max(BLOCK_SAMPLE_BYTES);
            let mut at = head_len;
            while at < middle_end && budget >= 1 {
                let take = BLOCK_SAMPLE_BYTES.min(middle_end - at).min(budget);
                fnv1a_update(&mut h, &(at as u64).to_le_bytes());
                fnv1a_update(&mut h, &table[at..at + take]);
                budget -= take;
                at += stride;
            }
        }
        if budget > 0 && tail_len > 0 {
            let take = tail_len.min(budget);
            let start = len - tail_len;
            fnv1a_update(&mut h, &(start as u64).to_le_bytes());
            fnv1a_update(&mut h, &table[start..start + take]);
            budget -= take;
        }
    }
    FACE_GVAR_BYTES_HASH_CACHE.with(|c| {
        cache_insert_bounded(&mut c.borrow_mut(), key, h);
    });
    (h, fingerprint_bytes, dir_work_total)
}

/// Table tags whose contents participate in the contents-hash memo
/// key: the variation/glyph-location tables the expansion precheck
/// and advance paths actually read (`gvar` is hashed in full by
/// [`font_gvar_bytes_hash`]; the rest are sampled bounded below).
const FONT_KEY_TABLE_TAGS: [[u8; 4]; 8] = [
    *b"fvar", *b"gvar", *b"glyf", *b"loca", *b"head", *b"maxp", *b"CFF ", *b"CFF2",
];

/// `(tag, offset, len)` ranges of the key tables in `data`
/// (directory-declared, validated inside `data`), memoised per face
/// buffer identity like [`gvar_table_ranges`].
#[allow(dead_code)] // wrapper for tests / uncharged callers
fn font_key_table_ranges(data: &[u8]) -> Rc<Vec<([u8; 4], usize, usize)>> {
    let (dir_hash, _) = font_dir_hash_memoized_with_work(data);
    font_key_table_ranges_with_dir_hash(data, dir_hash)
}

fn font_key_table_ranges_with_dir_hash(
    data: &[u8],
    dir_hash: u64,
) -> Rc<Vec<([u8; 4], usize, usize)>> {
    let key = (data.as_ptr() as usize, data.len(), dir_hash);
    if let Some(hit) = FACE_KEY_TABLES_CACHE.with(|c| c.borrow().get(&key).cloned()) {
        return hit;
    }
    let mut ranges = Vec::new();
    for base in font_face_bases(data) {
        let Some(num_tables) = sfnt_be_u16(data, base + 4) else {
            continue;
        };
        for rec in 0..num_tables as usize {
            let at = base + 12 + rec * 16;
            let Some(tag_bytes) = data.get(at..at + 4) else {
                continue;
            };
            let tag: [u8; 4] = tag_bytes.try_into().unwrap_or([0; 4]);
            if !FONT_KEY_TABLE_TAGS.contains(&tag) {
                continue;
            }
            if let (Some(off), Some(len)) = (sfnt_be_u32(data, at + 8), sfnt_be_u32(data, at + 12))
            {
                let (off, len) = (off as usize, len as usize);
                if off.checked_add(len).is_some_and(|e| e <= data.len()) {
                    ranges.push((tag, off, len));
                }
            }
        }
    }
    let ranges = Rc::new(ranges);
    insert_range_cache(&FACE_KEY_TABLES_CACHE, key, ranges.clone());
    ranges
}

// Memoised key-tables hash per face identity (pointer + length +
// directory hash + bounded table-bytes fingerprint): the hash
// participates in every contents-hash memo key computation, so
// without this memo a key computation re-read up to the 8 MiB
// key-table budget on every call even though the ranges and
// directory were already memoised (mirrors the gvar bytes-hash memo
// above). The cheap fingerprint (range records plus head/tail/
// strided samples per table, bounded total) is recomputed per call;
// the full capped hash runs only on a fingerprint miss.
thread_local! {
    static FACE_KEY_TABLES_HASH_CACHE: std::cell::RefCell<HashMap<(usize, usize, u64, u64), u64>> =
        std::cell::RefCell::new(HashMap::new());
}

/// Bounded hash of the key tables' bytes: each range's tag/offset/
/// length always, plus its contents — in full up to a larger per-table
/// cap, beyond that a head + evenly-strided middle blocks + tail
/// sample covering the whole table — under a total hashed-bytes cap
/// so a huge `glyf`/`CFF` cannot make every memo-key computation read
/// the whole font. The precheck-relevant fields (glyph contours in
/// `glyf`, loca offsets, `head` index format, `maxp` glyph count,
/// `fvar` axes, CFF/CFF2 charstrings) live throughout these tables,
/// not only in a 4096-byte head.
fn font_key_tables_hash(data: &[u8]) -> u64 {
    font_key_tables_hash_with_work(data).0
}

/// [`font_key_tables_hash`] plus the table bytes actually read while
/// hashing (the work a memo-key computation pays on every call, hit or
/// miss — charged to the caller's scan-work budget by
/// [`font_contents_hash_memoized_with_work`]). Identical ranges are
/// deduped before hashing (sort + dedup, mirroring
/// [`font_gvar_bytes_hash`]): collections sharing one table, or a
/// repeated directory record, otherwise re-read the same bytes and
/// starved the total budget from later distinct tables.
fn font_key_tables_hash_with_work(data: &[u8]) -> (u64, u64) {
    const MAX_KEY_TABLE_HASH_BYTES: usize = 8 << 20;
    const FULL_HASH_TABLE_BYTES: usize = 1 << 18;
    const HEAD_SAMPLE_BYTES: usize = 4096;
    const BLOCK_SAMPLE_BYTES: usize = 1024;
    const STRIDE_BLOCKS: usize = 256;
    // Directory-hash work for the ranges lookup (sample recomputed
    // every call) is part of the bytes this key computation read.
    let (dir_hash, dir_work) = font_dir_hash_memoized_with_work(data);
    let mut ranges: Vec<([u8; 4], usize, usize)> =
        font_key_table_ranges_with_dir_hash(data, dir_hash)
            .iter()
            .copied()
            .collect();
    ranges.sort_unstable();
    ranges.dedup();
    // Bounded per-font fingerprint of the key-table bytes (range
    // records + head/tail/strided samples, total budget shared
    // across ranges) keying the memo below: a different font at a
    // reused address with the same directory records but different
    // table contents misses here whenever its sampled bytes differ.
    let (memo_key, fingerprint_bytes) = {
        const FINGERPRINT_BUDGET_BYTES: usize = 1 << 20;
        let mut fp: u64 = 0xcbf2_9ce4_8422_2325;
        fnv1a_update(&mut fp, &(ranges.len() as u64).to_le_bytes());
        // Per-range shares of the shared budget (mirroring the gvar
        // fingerprint above): the sequential shared budget starved
        // every range after the first ~40 tables to tag/offset/len
        // only, so fonts differing only in a late table collided on
        // the memo key. Each range samples within its share, with
        // the shared remainder as the rounding backstop.
        let per_range = (FINGERPRINT_BUDGET_BYTES / ranges.len().max(1)).max(1);
        let mut budget = FINGERPRINT_BUDGET_BYTES;
        let mut read: u64 = 0;
        for (tag, off, len) in ranges.iter() {
            fnv1a_update(&mut fp, tag);
            fnv1a_update(&mut fp, &(*off as u64).to_le_bytes());
            fnv1a_update(&mut fp, &(*len as u64).to_le_bytes());
            if budget == 0 {
                continue;
            }
            let mut range_budget = per_range;
            let table = &data[*off..*off + *len];
            // Reserve head/middle/tail shares up front: the old
            // sequential head-then-middle spend let a small per-range
            // share (or the middle blocks) consume everything, so the
            // tail was sampled only when the share happened to exceed
            // the head+middle spend — fonts differing only in a tail
            // then collided on the memo key. Each end reserves a
            // third of the share (capped at the head/tail sample
            // size); the middle spends only what the ends leave.
            if *len <= range_budget && *len <= budget {
                fnv1a_update(&mut fp, table);
                budget -= *len;
                read += *len as u64;
                continue;
            }
            let end_reserve = (range_budget / 3).max(1).min(HEAD_SAMPLE_BYTES);
            let head = HEAD_SAMPLE_BYTES
                .min(*len)
                .min(end_reserve)
                .min(range_budget)
                .min(budget);
            fnv1a_update(&mut fp, &table[..head]);
            budget -= head;
            range_budget -= head;
            read += head as u64;
            let tail_len = HEAD_SAMPLE_BYTES
                .min(len.saturating_sub(head))
                .min(end_reserve)
                .min(range_budget);
            let mut middle_budget = range_budget.saturating_sub(tail_len);
            // Strided middle blocks between head and tail, spending
            // only the reserved middle share (global-budget takes are
            // additionally capped so the tail reserve survives in the
            // shared budget too).
            let middle_end = len.saturating_sub(tail_len);
            if middle_end > head && middle_budget > 0 && budget > 0 {
                let blocks = 16usize;
                let stride = (((middle_end - head) / blocks).max(1)).max(BLOCK_SAMPLE_BYTES);
                let mut at = head;
                for _ in 0..blocks {
                    if at >= middle_end || middle_budget == 0 || budget == 0 {
                        break;
                    }
                    let take = BLOCK_SAMPLE_BYTES
                        .min(middle_end - at)
                        .min(middle_budget)
                        .min(budget.saturating_sub(tail_len.min(budget)));
                    if take == 0 {
                        break;
                    }
                    fnv1a_update(&mut fp, &(at as u64).to_le_bytes());
                    fnv1a_update(&mut fp, &table[at..at + take]);
                    budget -= take;
                    middle_budget -= take;
                    read += take as u64;
                    at += stride;
                }
            }
            if tail_len > 0 && budget > 0 {
                let take = tail_len.min(budget);
                let start = len - tail_len;
                fnv1a_update(&mut fp, &(start as u64).to_le_bytes());
                fnv1a_update(&mut fp, &table[start..start + take]);
                budget -= take;
                read += take as u64;
            }
        }
        ((data.as_ptr() as usize, data.len(), dir_hash, fp), read)
    };
    if let Some(hit) = FACE_KEY_TABLES_HASH_CACHE.with(|c| c.borrow().get(&memo_key).copied()) {
        return (hit, dir_work.saturating_add(fingerprint_bytes));
    }
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    let mut budget = MAX_KEY_TABLE_HASH_BYTES;
    let mut bytes_read: u64 = dir_work.saturating_add(fingerprint_bytes);
    for (tag, off, len) in ranges.iter() {
        fnv1a_update(&mut h, tag);
        fnv1a_update(&mut h, &(*off as u64).to_le_bytes());
        fnv1a_update(&mut h, &(*len as u64).to_le_bytes());
        if budget == 0 {
            continue;
        }
        let table = &data[*off..*off + *len];
        if *len <= FULL_HASH_TABLE_BYTES {
            let take = (*len).min(budget);
            fnv1a_update(&mut h, &table[..take]);
            budget -= take;
            bytes_read += take as u64;
            continue;
        }
        // Stride-sampled coverage of the middle: head, evenly spaced
        // blocks across the remainder (each block's offset hashed so a
        // moved block cannot alias), then the tail.
        let head_len = HEAD_SAMPLE_BYTES.min(budget);
        fnv1a_update(&mut h, &table[..head_len]);
        budget -= head_len;
        bytes_read += head_len as u64;
        let middle_end = (*len).saturating_sub(4096).max(head_len);
        if middle_end > head_len && budget > 0 {
            let span = middle_end - head_len;
            let stride = (span / STRIDE_BLOCKS).max(1);
            let mut at = head_len;
            while at < middle_end && budget > 0 {
                let take = BLOCK_SAMPLE_BYTES.min(budget).min(middle_end - at);
                fnv1a_update(&mut h, &(at as u64).to_le_bytes());
                fnv1a_update(&mut h, &table[at..at + take]);
                budget -= take;
                bytes_read += take as u64;
                at += stride.max(take);
            }
        }
        if budget > 0 && *len > head_len {
            let tail_len = 4096usize.min(budget).min(*len - head_len);
            fnv1a_update(&mut h, &((*len - tail_len) as u64).to_le_bytes());
            fnv1a_update(&mut h, &table[*len - tail_len..]);
            budget -= tail_len;
            bytes_read += tail_len as u64;
        }
    }
    FACE_KEY_TABLES_HASH_CACHE.with(|c| {
        cache_insert_bounded(&mut c.borrow_mut(), memo_key, h);
    });
    (h, bytes_read)
}

/// [`font_dir_hash`] memoised once per buffer identity (pointer +
/// length + full-directory fingerprint): the directory rescan runs
/// once per face buffer instead of on every contents/tables cache
/// miss. The fingerprint covers every face's directory records
/// (`base + 12 .. base + 12 + numTables*16`, bounded by the buffer
/// length) plus each face's base offset and table count — a
/// first-2048-bytes fingerprint missed records past 2048 bytes (more
/// than ~127 tables), so a different same-length font at a reused
/// address with a longer directory inherited the stale memo.
/// Bounded directory sample for the dir-hash memo key: buffer length,
/// each face's base + table count + total directory length, and a
/// strided sample of the directory-record bytes — head block, tail
/// block, the exact middle record, and evenly strided 16-byte records
/// across the middle — with the total sampled record bytes capped at
/// 4 KiB across all faces. Verifying this sample never rehashes every
/// record (the previous sample hashed EVERY record on every call —
/// up to ~1 MiB ×4 calls per contents-hash key computation, uncharged —
/// defeating the memo it keyed). A stored entry is trusted only while
/// its sample is unchanged; the full fingerprint + dir hash computed
/// on a miss are stored under the sample key.
#[allow(dead_code)] // wrapper for tests / uncharged callers
fn font_dir_sample_hash(data: &[u8]) -> u64 {
    font_dir_sample_hash_with_work(data).0
}

/// [`font_dir_sample_hash`] plus the directory bytes actually hashed
/// (the per-face sampled spans): the sample is recomputed on EVERY
/// memo verification (hit or miss), so its read cost must be charged
/// to the caller's scan-work budget on hits too — previously only the
/// miss path charged anything and hits verified free.
fn font_dir_sample_hash_with_work(data: &[u8]) -> (u64, u64) {
    const SAMPLE_BUDGET: usize = 4096;
    const HEAD_SAMPLE_BYTES: usize = 1024;
    const TAIL_SAMPLE_BYTES: usize = 1024;
    // Minimum sampled bytes guaranteed to every face: with a single
    // shared sequential budget, early TTC faces exhausted the 4 KiB
    // and later faces sampled nothing (two TTCs differing only in a
    // later face's records collided on the memo key).
    const MIN_PER_FACE_BYTES: usize = 256;
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    fnv1a_update(&mut h, &(data.len() as u64).to_le_bytes());
    let bases = font_face_bases(data);
    // Per-face allocation: the shared budget divided by face count,
    // floored at the per-face minimum (face count is capped at 64
    // for TTCs, so the total sampled stays ≤ ~16 KiB worst case).
    let per_face_budget = (SAMPLE_BUDGET / bases.len().max(1)).max(MIN_PER_FACE_BYTES);
    let mut sampled_work: u64 = 0;
    for &base in &bases {
        let mut budget = per_face_budget;
        fnv1a_update(&mut h, &(base as u64).to_le_bytes());
        match sfnt_be_u16(data, base + 4) {
            Some(num_tables) => {
                fnv1a_update(&mut h, &u64::from(num_tables).to_le_bytes());
                // Total directory length (records × 16), hashed
                // unclamped so a length change at a reused address
                // misses even when the sampled windows coincide.
                let total_dir_len = num_tables as usize * 16;
                fnv1a_update(&mut h, &(total_dir_len as u64).to_le_bytes());
                let first = base + 12;
                let dir_len = total_dir_len.min(data.len().saturating_sub(first));
                // Full-record count/lengths in the sample key for EVERY
                // face (not only budget-starved ones): record count and
                // the in-buffer record bytes hashed unconditionally, so
                // a later face's directory shape always distinguishes.
                fnv1a_update(&mut h, &(dir_len as u64).to_le_bytes());
                if dir_len == 0 || budget == 0 {
                    if total_dir_len > 0 && dir_len < total_dir_len {
                        fnv1a_update(&mut h, &[0xff]);
                        fnv1a_update(&mut h, &(dir_len as u64).to_le_bytes());
                    }
                    continue;
                }
                let hash_span = |h: &mut u64, at: usize, len: usize, budget: &mut usize| {
                    let take = len.min(*budget);
                    if take == 0 {
                        return;
                    }
                    fnv1a_update(h, &(at as u64).to_le_bytes());
                    fnv1a_update(h, &data[at..at + take]);
                    *budget -= take;
                };
                // Head block.
                let head_len = HEAD_SAMPLE_BYTES.min(budget).min(dir_len);
                hash_span(&mut h, first, head_len, &mut budget);
                // Tail block (disjoint from the head when possible).
                let tail_len = TAIL_SAMPLE_BYTES
                    .min(budget)
                    .min(dir_len.saturating_sub(head_len));
                if tail_len > 0 {
                    hash_span(&mut h, first + dir_len - tail_len, tail_len, &mut budget);
                }
                // Middle: the exact middle record plus strided records
                // between the head and tail blocks. Record indices are
                // bounded by the in-buffer directory (`dir_len / 16`).
                let head_records = head_len / 16;
                let tail_start_record = (dir_len - tail_len) / 16;
                if tail_start_record > head_records && budget >= 16 {
                    let middle = head_records + (tail_start_record - head_records) / 2;
                    hash_span(&mut h, first + middle * 16, 16, &mut budget);
                    let max_blocks = budget / 16;
                    if max_blocks > 0 {
                        let span = tail_start_record - head_records;
                        let step = (span / max_blocks).max(1);
                        let mut rec = head_records;
                        while rec < tail_start_record && budget >= 16 {
                            hash_span(&mut h, first + rec * 16, 16, &mut budget);
                            rec += step;
                        }
                    }
                }
                sampled_work = sampled_work
                    .saturating_add((per_face_budget - budget.min(per_face_budget)) as u64);
            }
            None => fnv1a_update(&mut h, &[0xfe]),
        }
    }
    (h, sampled_work)
}

/// Total directory-record bytes across faces (the work the full
/// fingerprint/dir-hash scans read), for scan-work charging when the
/// memoised hash is actually computed.
fn font_dir_records_bytes(data: &[u8]) -> u64 {
    let mut total = 0u64;
    for &base in &font_face_bases(data) {
        if let Some(num_tables) = sfnt_be_u16(data, base + 4) {
            total = total.saturating_add(num_tables as u64 * 16);
        }
    }
    total
}

#[allow(dead_code)] // wrapper for tests / uncharged callers
fn font_dir_hash_memoized(data: &[u8]) -> u64 {
    font_dir_hash_memoized_with_work(data).0
}

/// [`font_dir_hash_memoized`] plus the directory bytes hashed this
/// call: the bounded sample is recomputed on every call (hit or
/// miss), and a miss additionally reads the full directory twice
/// (fingerprint + dir hash). Charged contexts add this to their
/// scan-work budget on EVERY recompute instead of only on misses.
fn font_dir_hash_memoized_with_work(data: &[u8]) -> (u64, u64) {
    // Cheap sample first: a hit verified by the bounded sample never
    // rehashes all directory records.
    let (sample, mut work) = font_dir_sample_hash_with_work(data);
    let key = (data.as_ptr() as usize, data.len(), sample);
    if let Some((_, h)) = FACE_DIR_HASH_CACHE.with(|c| c.borrow().get(&key).copied()) {
        return (h, work);
    }
    // Miss: compute the full fingerprint + dir hash once and store
    // them under the sample key.
    let mut fp: u64 = 0xcbf2_9ce4_8422_2325;
    fnv1a_update(&mut fp, &(data.len() as u64).to_le_bytes());
    for &base in &font_face_bases(data) {
        fnv1a_update(&mut fp, &(base as u64).to_le_bytes());
        match sfnt_be_u16(data, base + 4) {
            Some(num_tables) => {
                fnv1a_update(&mut fp, &u64::from(num_tables).to_le_bytes());
                let start = base + 12;
                let end = start
                    .saturating_add(num_tables as usize * 16)
                    .min(data.len());
                if start < end {
                    fnv1a_update(&mut fp, &data[start..end]);
                    work = work.saturating_add((end - start) as u64);
                }
            }
            None => fnv1a_update(&mut fp, &[0xfe]),
        }
    }
    let h = font_dir_hash(data);
    work = work.saturating_add(font_dir_records_bytes(data));
    FACE_DIR_HASH_CACHE.with(|c| {
        cache_insert_bounded(&mut c.borrow_mut(), key, (fp, h));
    });
    (h, work)
}

/// Face base offsets in `data` (TTC containers contribute each face).
fn font_face_bases(data: &[u8]) -> Vec<usize> {
    let mut bases: Vec<usize> = Vec::new();
    if data.get(..4) == Some(b"ttcf".as_slice()) {
        let num_faces = sfnt_be_u32(data, 8).unwrap_or(0).min(64) as usize;
        for i in 0..num_faces {
            if let Some(off) = sfnt_be_u32(data, 12 + 4 * i) {
                let off = off as usize;
                if !bases.contains(&off) {
                    bases.push(off);
                }
            }
        }
        if bases.is_empty() {
            bases.push(0);
        }
    } else {
        bases.push(0);
    }
    bases
}

/// Hash of exactly the bytes the `gvar` range scan reads: each face's
/// base offset and its table-directory records (tag/offset/length).
fn font_dir_hash(data: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    fnv1a_update(&mut h, &(data.len() as u64).to_le_bytes());
    let bases = font_face_bases(data);
    fnv1a_update(&mut h, &(bases.len() as u64).to_le_bytes());
    for &base in &bases {
        fnv1a_update(&mut h, &(base as u64).to_le_bytes());
        match sfnt_be_u16(data, base + 4) {
            Some(num_tables) => {
                fnv1a_update(&mut h, &u64::from(num_tables).to_le_bytes());
                for rec in 0..num_tables as usize {
                    let at = base + 12 + rec * 16;
                    match data.get(at..at + 16) {
                        Some(record) => fnv1a_update(&mut h, record),
                        None => {
                            fnv1a_update(&mut h, &[0xff]);
                            fnv1a_update(&mut h, &(at as u64).to_le_bytes());
                        }
                    }
                }
            }
            None => fnv1a_update(&mut h, &[0xfe]),
        }
    }
    h
}

/// `gvar` table ranges `(offset, len)` of every face in `data`
/// (TTC containers contribute each face), directory-scan memoised
/// per face-buffer identity.
#[allow(dead_code)] // wrapper for tests / uncharged callers
fn gvar_table_ranges(data: &[u8]) -> Rc<Vec<(usize, usize)>> {
    gvar_table_ranges_with_work(data).0
}

/// [`gvar_table_ranges`] plus the directory-hash bytes hashed to key
/// the lookup this call (sample recomputed every call, full directory
/// on a memo miss), for scan-work charging.
fn gvar_table_ranges_with_work(data: &[u8]) -> (Rc<Vec<(usize, usize)>>, u64) {
    let (dir_hash, work) = font_dir_hash_memoized_with_work(data);
    (gvar_table_ranges_with_dir_hash(data, dir_hash), work)
}

fn gvar_table_ranges_with_dir_hash(data: &[u8], dir_hash: u64) -> Rc<Vec<(usize, usize)>> {
    let key = (data.as_ptr() as usize, data.len(), dir_hash);
    if let Some(hit) = FACE_GVAR_TABLES_CACHE.with(|c| c.borrow().get(&key).cloned()) {
        return hit;
    }
    if let Some(hit) = large_gvar_ranges(&key) {
        return hit;
    }
    let bases = font_face_bases(data);
    let mut ranges = Vec::new();
    for base in bases {
        let Some(num_tables) = sfnt_be_u16(data, base + 4) else {
            continue;
        };
        for rec in 0..num_tables as usize {
            let at = base + 12 + rec * 16;
            if data.get(at..at + 4) == Some(b"gvar".as_slice()) {
                if let (Some(off), Some(len)) =
                    (sfnt_be_u32(data, at + 8), sfnt_be_u32(data, at + 12))
                {
                    let (off, len) = (off as usize, len as usize);
                    if off.checked_add(len).is_some_and(|e| e <= data.len()) {
                        ranges.push((off, len));
                    }
                }
            }
        }
    }
    let ranges = Rc::new(ranges);
    // Oversized entries pool separately instead of dropping (the
    // aggregate-budget insert would refuse them forever, rescanning
    // the directory on every glyph).
    let bytes = std::mem::size_of_val(ranges.as_slice()).saturating_add(128);
    if bytes > MAX_RANGE_CACHE_AGGREGATE_BYTES {
        insert_large_gvar_ranges(key, ranges.clone());
    } else {
        insert_range_cache(&FACE_GVAR_TABLES_CACHE, key, ranges.clone());
    }
    ranges
}

/// Cheap relevance gate for the charged expansion precheck: only a
/// face with a `gvar` table carrying tuples FOR THIS GLYPH can make
/// `h_advance` pay phantom-point work (a CFF1/static face without
/// `gvar` reads advances straight from `hmtx`). Header-only: parse
/// the `gvar` header, read the glyph's variation-data range and its
/// tuple count — no INDEX/charset materialisation, no simulation.
fn data_has_gvar_tuples_for_glyph(data: &[u8], glyph_id: u32) -> (bool, u64) {
    // Second element is chargeable work (ranges walked ×16 plus the
    // directory-hash bytes hashed to key the ranges lookup this call),
    // charged by the estimate caller on every recompute.
    let (ranges, dir_work) = gvar_table_ranges_with_work(data);
    for (idx, &(off, len)) in ranges.iter().enumerate() {
        let gvar = &data[off..off + len];
        let Some(info) = gvar_parse(gvar) else {
            continue;
        };
        let Some((ds, de)) = gvar_glyph_range(gvar, &info, glyph_id) else {
            continue;
        };
        if ds < de && sfnt_be_u16(gvar, ds).is_some_and(|raw| raw & 0x0fff > 0) {
            return (
                true,
                dir_work.saturating_add((idx as u64 + 1).saturating_mul(16)),
            );
        }
    }
    (
        false,
        dir_work.saturating_add((ranges.len() as u64).saturating_mul(16)),
    )
}

/// Memoised, gate-first form of the `gvar` work precheck described
/// above the caches: verdicts persist per face across instances.
fn glyph_gvar_work_over_budget<F: Font>(font: &F, glyph_id: u32) -> bool {
    let data = font.font_data();
    if data.is_empty() {
        return false;
    }
    glyph_gvar_work_over_budget_with_hash(font, glyph_id, font_contents_hash_memoized(data))
}

/// [`glyph_gvar_work_over_budget`] with the face's contents hash
/// supplied by the caller: `FontMetrics` computes that hash once per
/// font identity (charging the one-time hashing to its `scan_work`)
/// and reuses it for every glyph, instead of recomputing the
/// contents-hash memo key per glyph. The borrowed font cannot change
/// or be freed while the caller holds it, so the per-instance
/// (pointer + length) identity is sound where a global one is not.
fn glyph_gvar_work_over_budget_with_hash<F: Font>(
    font: &F,
    glyph_id: u32,
    contents_hash: u64,
) -> bool {
    glyph_gvar_work_estimate_with_hash_memo(
        font,
        glyph_id,
        contents_hash,
        &mut CffIndexMemo::default(),
    )
    .0
}

/// [`glyph_gvar_work_over_budget_with_hash`] returning the expansion
/// work estimate alongside the verdict, with the CFF INDEX memo shared
/// by the caller: a fresh memo per glyph re-parsed the CharStrings
/// directory on every miss (uncharged); sharing it per `FontMetrics`
/// instance parses once, and the returned work (directory parse on a
/// memo miss, simulation estimate) is charged to that instance's
/// `scan_work`. Work is `0` on a memoised-verdict hit (already charged
/// by whichever instance computed it); a gate decline charges the
/// ranges it scanned (16 per record).
fn glyph_gvar_work_estimate_with_hash_memo<F: Font>(
    font: &F,
    glyph_id: u32,
    contents_hash: u64,
    memo: &mut CffIndexMemo,
) -> (bool, u64) {
    let data = font.font_data();
    if data.is_empty() {
        return (false, 0);
    }
    let key = (data.as_ptr() as usize, data.len(), contents_hash, glyph_id);
    if let Some(verdict) = FACE_GVAR_PRECHECK_CACHE.with(|c| c.borrow().get(&key).copied()) {
        return (verdict, 0);
    }
    // Gate first: no `gvar` tuples for this glyph means `h_advance`
    // cannot pay the phantom work, so the charged expansion (CFF
    // INDEX parse, charset map, charstring simulation) never runs.
    let (has_tuples, gate_work) = data_has_gvar_tuples_for_glyph(data, glyph_id);
    let (verdict, work) = if !has_tuples {
        // Gate decline still walked every `gvar` range (header parse
        // per record) and hashed the directory sample to key the
        // ranges lookup: charge both (16/record, the kern-subtable
        // unit, plus the hashed bytes) instead of returning free — a
        // many-record crafted face otherwise declined per glyph at
        // zero charge and never exhausted the scan budget.
        (false, gate_work)
    } else {
        let (exceeds, work) = glyph_expansion_exceeds_cap_charged_memo(data, glyph_id, memo);
        let work = work.saturating_add(gate_work);
        (exceeds && work > MAX_GVAR_WORK, work)
    };
    FACE_GVAR_PRECHECK_CACHE.with(|c| {
        cache_insert_bounded(&mut c.borrow_mut(), key, verdict);
    });
    (verdict, work)
}

impl TextMetrics for FontMetrics<'_> {
    fn advance(&self, c: char) -> f32 {
        if let Some(&adv) = self.advance_cache.borrow().get(&c) {
            return adv;
        }
        if self.scan_exhausted() {
            // Per-instance scan-work cap (see `MAX_METRICS_SCAN_WORK`):
            // fail soft to the nominal one-em advance instead of
            // paying another cmap/`h_advance` scan.
            let adv = self.scale.x;
            cache_insert_bounded(&mut self.advance_cache.borrow_mut(), c, adv);
            return adv;
        }
        let (gid, fallback) = self.cached_glyph(c);
        let adv = if let Some((fb, fb_id)) = fallback {
            let fscale =
                PxScale::from(self.fallback_px_scale(fb, self.base_pointsize) * self.scale_factor);
            if self.gvar_over_budget_charged(fb, u32::from(fb_id.0)) {
                // Fail-soft nominal one-em advance (one `units_per_em`
                // of advance at this scale is exactly `scale.x` px):
                // the glyph's own outline is refused by the same
                // budget in the raster path, so layout keeps a sane
                // placeholder width instead of paying the phantom work.
                fscale.x
            } else {
                // Charge the delta-set evaluation `h_advance` pays on
                // a variable font (regions × axes, cached per delta
                // set) instead of a flat 64; past the cap, fail soft
                // to the nominal advance rather than evaluating it.
                self.charge_delta_set_work(fb, u32::from(fb_id.0), fallback_face_index(fb));
                if self.scan_exhausted() {
                    fscale.x
                } else {
                    // Unscaled metric × the face's cached factor (no
                    // per-miss `as_scaled` on the fallback face).
                    self.fallback_h_scale_factor(fb, fscale.x) * fb.h_advance_unscaled(fb_id)
                }
            }
        } else if self.gvar_over_budget_charged(self.font, u32::from(gid.0)) {
            self.scale.x
        } else {
            self.charge_delta_set_work(self.font, u32::from(gid.0), 0);
            if self.scan_exhausted() {
                self.scale.x
            } else {
                // Unscaled metric × this instance's cached factor.
                self.h_scale_factor() * self.font.h_advance_unscaled(gid)
            }
        };
        let mut cache = self.advance_cache.borrow_mut();
        cache_insert_bounded(&mut cache, c, adv);
        adv
    }
    fn ascent(&self) -> f32 {
        if let Some(v) = self.ascent_cache.get() {
            return v;
        }
        // Gate + charge the mvar delta evaluation `as_scaled` is
        // about to pay for hasc (once per instance; see
        // `charge_mvar_tag`): over the mvar cap or past the scan-work
        // cap, fail soft to the raw `hhea` ascender (no delta) rather
        // than paying an unbounded regions×axes walk.
        let work = self.charge_mvar_tag(0);
        let v = if work > MAX_MVAR_WORK || self.scan_exhausted() {
            self.raw_hhea_scaled(0)
        } else {
            self.font.as_scaled(self.scale).ascent()
        };
        self.ascent_cache.set(Some(v));
        v
    }
    fn descent(&self) -> f32 {
        if let Some(v) = self.descent_cache.get() {
            return v;
        }
        let work = self.charge_mvar_tag(1);
        let v = if work > MAX_MVAR_WORK || self.scan_exhausted() {
            self.raw_hhea_scaled(1)
        } else {
            self.font.as_scaled(self.scale).descent()
        };
        self.descent_cache.set(Some(v));
        v
    }
    fn line_gap(&self) -> f32 {
        if let Some(v) = self.line_gap_cache.get() {
            return v;
        }
        let work = self.charge_mvar_tag(2);
        let v = if work > MAX_MVAR_WORK || self.scan_exhausted() {
            self.raw_hhea_scaled(2)
        } else {
            self.font.as_scaled(self.scale).line_gap()
        };
        self.line_gap_cache.set(Some(v));
        v
    }
    fn kern(&self, left: char, right: char) -> f32 {
        if let Some(&k) = self.kern_cache.borrow().get(&(left, right)) {
            return k;
        }
        if self.scan_exhausted() {
            cache_insert_bounded(&mut self.kern_cache.borrow_mut(), (left, right), 0.0);
            return 0.0;
        }
        // Through the shared per-char glyph cache (not a bare
        // `fallback_font_for`/`glyph_id` per pair): pair-diverse text
        // re-walked the cmap for both chars on every kern-cache miss.
        let (left_id, left_fb) = self.cached_glyph(left);
        let (right_id, right_fb) = self.cached_glyph(right);
        let k = if left_fb.is_some() || right_fb.is_some() {
            0.0
        } else {
            // The GPOS kern lookup itself is scan work, charged per
            // subtable scanned (the cmap walks above are charged per
            // glyph resolution).
            self.charge_scan(self.kern_scan_charge());
            self.h_scale_factor() * self.font.kern_unscaled(left_id, right_id)
        };
        let mut cache = self.kern_cache.borrow_mut();
        cache_insert_bounded(&mut cache, (left, right), k);
        k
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
    // Either dim invalid: fall back to the grown/measured box for BOTH
    // dims — the valid dim grows from the measured text instead of
    // keeping a stale layer size the (longer) text overflows.
    w = if valid(w) { w.max(mw) } else { mw };
    h = if valid(h) { h.max(mh) } else { mh };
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
    // Per-`rasterize` `(font, char) -> glyph_id` cache (and the fallback
    // decision per char): `glyph_id` walks the face's cmap subtables
    // linearly, so a crafted face with tens of thousands of duplicate
    // unicode subtables froze repeated no-hit/hit chars here before the
    // raster budget ever applied. Bounded by entry count; the fonts
    // outlive the call, so pointer keys cannot alias within it.
    let mut glyph_id_cache: HashMap<(usize, char), ab_glyph::GlyphId> = HashMap::new();
    let mut fallback_cache: HashMap<char, Option<&'static FontRef<'static>>> = HashMap::new();
    // Per-`rasterize` fallback face-index memo (font pointer -> deduped
    // face index): `fallback_face_index` rescans every system fallback
    // face (pointer compares plus the TTC offset table) per fallback
    // glyph occurrence, so a CJK-heavy string paid it per character.
    let mut fallback_face_cache: HashMap<usize, usize> = HashMap::new();
    // Charge the layout pre-pass's advance/kern scan work against the
    // same budget (it runs through `FontMetrics` before the loop
    // below; uncharged, a many-subtable face paid those cmap walks
    // here and again in the loop with the budget never draining).
    let laid_out = layout_text(&metrics, text, (width as f32, height as f32), style);
    raster_budget = raster_budget.saturating_sub(metrics.take_scan_work());
    for line in laid_out {
        let mut x = line.x;
        let mut prev: Option<char> = None;
        for c in line.text.chars() {
            // Budget exhausted: no later glyph can rasterize either,
            // so skip every remaining scan (fallback resolution,
            // glyph-id walks, advance/kern) instead of paying them
            // per character with the pen merely advancing.
            if raster_budget == 0 {
                continue;
            }
            let fb_cached = match fallback_cache.get(&c) {
                Some(v) => *v,
                None => {
                    raster_budget = raster_budget.saturating_sub(512);
                    let v = fallback_font_for(font, c);
                    cache_insert_bounded(&mut fallback_cache, c, v);
                    v
                }
            };
            if let Some(fb) = fb_cached {
                // The scene's font lacks this glyph (CJK): draw it from a system font.
                let fscale =
                    PxScale::from(metrics.fallback_px_scale(fb, base_pointsize) * cap_factor);
                let fs = fb.as_scaled(fscale);
                let fb_key = (fb as *const FontRef<'static> as usize, c);
                let id = match glyph_id_cache.get(&fb_key) {
                    Some(&id) => id,
                    None => {
                        raster_budget = raster_budget.saturating_sub(64);
                        let id = fs.glyph_id(c);
                        cache_insert_bounded(&mut glyph_id_cache, fb_key, id);
                        id
                    }
                };
                prev = None;
                let glyph = id.with_scale_and_position(fscale, point(x, line.baseline));
                // Through the `FontMetrics` cache, not a bare
                // `fs.h_advance` per occurrence: on a variable font
                // without `hvar` each raw call recomputes gvar phantoms,
                // and this runs before the raster-budget gate below.
                let adv = metrics.advance(c);
                x += adv;
                raster_budget = raster_budget.saturating_sub(metrics.take_scan_work());
                // Budget exhausted: skip the outline parse/raster entirely
                // (for zero-advance repeats and for advancing glyphs alike):
                // `outline_glyph` itself parses the outline curves, so
                // checking only in `blit` still paid that per glyph.
                if raster_budget == 0 {
                    continue;
                }
                let fb_face_key = fb as *const FontRef<'static> as usize;
                let fb_face_index = match fallback_face_cache.get(&fb_face_key) {
                    Some(&idx) => idx,
                    None => {
                        let idx = fallback_face_index(fb);
                        cache_insert_bounded(&mut fallback_face_cache, fb_face_key, idx);
                        idx
                    }
                };
                if let Some(outlined) = cached_outline_glyph(
                    fb,
                    glyph,
                    &mut outline_cache,
                    &mut raster_budget,
                    fb_face_index,
                ) {
                    blit(
                        &mut bitmap,
                        &outlined.outlined,
                        outlined.curve_count,
                        &mut raster_budget,
                    );
                }
                continue;
            }
            let primary_key = (font as *const FontVec as usize, c);
            let id = match glyph_id_cache.get(&primary_key) {
                Some(&id) => id,
                None => {
                    raster_budget = raster_budget.saturating_sub(metrics.scan_cost);
                    let id = scaled.glyph_id(c);
                    cache_insert_bounded(&mut glyph_id_cache, primary_key, id);
                    id
                }
            };
            if let Some(p) = prev {
                // Cached per char pair in `FontMetrics` (see the fallback
                // branch): a bare `scaled.kern`/`h_advance` per occurrence
                // recomputed gvar phantoms on variable fonts lacking
                // `hvar`, before any budget gate could stop it.
                x += metrics.kern(p, c);
                raster_budget = raster_budget.saturating_sub(metrics.take_scan_work());
            }
            prev = Some(c);
            let glyph = id.with_scale_and_position(metrics.scale, point(x, line.baseline));
            let adv = metrics.advance(c);
            x += adv;
            raster_budget = raster_budget.saturating_sub(metrics.take_scan_work());
            // Budget exhausted: skip the outline parse for every glyph —
            // zero-advance repeats, kern-cancelled repeats (`adv + kern ==
            // 0`, the pen never moved), and plain advancing glyphs alike.
            // The pen advance above is already applied, so layout is
            // unaffected; only the (already unaffordable) raster is skipped.
            if raster_budget == 0 {
                continue;
            }
            let Some(outlined) =
                cached_outline_glyph(font, glyph, &mut outline_cache, &mut raster_budget, 0)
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
    /// Memoised expansion-check verdicts by `(font identity, glyph
    /// id)`: the raw-table walk (glyf composite tree or CFF
    /// charstring execution) is independent of scale/position, so
    /// repeats of the same glyph at advancing pen positions must not
    /// re-pay the full scan on every outline-cache miss. The stored
    /// work estimate is still drained per `outline()` execution
    /// (the outline cache key includes pen position, so advancing
    /// repeats re-execute the outline — charging only on the
    /// expansion miss let a ~65k-op no-curve glyph execute ~1e10 ops
    /// over a long string for the flat parse charge alone). Bounded
    /// by entry count (bool + work verdicts are small).
    expansion_cache: HashMap<(usize, u32), (bool, u64)>,
    /// Memoised CFF INDEX offset tables parsed by the expansion
    /// precheck (shared across glyph ids in this rasterize call).
    cff_index_memo: CffIndexMemo,
    /// Per-(font, scale) glyph scale factors: `as_scaled` re-evaluated
    /// the mvar height on every outline-cache miss; the factor is
    /// computed once per (font, scale) in this cache (charged once to
    /// the raster budget on first computation).
    scale_factors: HashMap<(usize, u32, u32), ab_glyph::PxScaleFactor>,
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
#[allow(dead_code)]
fn sfnt_table_range_at(data: &[u8], base: usize, tag: &[u8; 4]) -> Option<(usize, usize)> {
    sfnt_parse_directory(data, base)
        .0
        .get(tag)
        .copied()
        .flatten()
}

/// Parses a face's whole sfnt table directory in one scan: tag ->
/// `(offset, end)` of its LAST record (`None` when that record's range
/// falls outside the buffer), plus the records scanned. One scan per
/// face instead of one 65535-record walk per looked-up tag.
fn sfnt_parse_directory(
    data: &[u8],
    base: usize,
) -> (HashMap<[u8; 4], Option<(usize, usize)>>, u64) {
    let mut dir: HashMap<[u8; 4], Option<(usize, usize)>> = HashMap::new();
    if base == 0 && data.get(..4) == Some(b"ttcf".as_slice()) {
        return (dir, 0);
    }
    let Some(num_tables) = base
        .checked_add(4)
        .and_then(|at| sfnt_be_u16(data, at))
        .map(|v| v as usize)
    else {
        return (dir, 0);
    };
    let mut scanned = 0u64;
    for i in 0..num_tables {
        let Some(rec) = base
            .checked_add(12)
            .and_then(|b| i.checked_mul(16).and_then(|o| b.checked_add(o)))
        else {
            break;
        };
        let Some(rec_tag) = data.get(rec..rec + 4) else {
            break;
        };
        // Charge 16 per record (the 16-byte directory record read),
        // matching the ranges scan's per-record unit — a 1-per-record
        // charge let a 65535-record directory scan register as 1/65536
        // of the work it actually performed.
        scanned = scanned.saturating_add(16);
        let tag: [u8; 4] = [rec_tag[0], rec_tag[1], rec_tag[2], rec_tag[3]];
        let range = match (sfnt_be_u32(data, rec + 8), sfnt_be_u32(data, rec + 12)) {
            (Some(off), Some(len)) => {
                let (off, len) = (off as usize, len as usize);
                off.checked_add(len)
                    .filter(|end| *end <= data.len())
                    .map(|end| (off, end))
            }
            _ => None,
        };
        dir.insert(tag, range);
    }
    (dir, scanned)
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
#[cfg(test)]
fn glyph_expansion_exceeds_cap(data: &[u8], glyph_id: u32) -> bool {
    glyph_expansion_exceeds_cap_charged(data, glyph_id).0
}

/// [`glyph_expansion_exceeds_cap`] plus a work estimate (raw-table
/// bytes/operations visited) the caller charges to the raster
/// budget *before* `outline()` runs, so the pre-check scan itself
/// is never free on an outline-cache miss.
#[cfg(test)]
fn glyph_expansion_exceeds_cap_charged(data: &[u8], glyph_id: u32) -> (bool, u64) {
    // Cold-parse charges (no memo): the entry points that rasterize pass
    // the per-call memo so repeated glyph ids share INDEX parses.
    glyph_expansion_exceeds_cap_charged_memo(data, glyph_id, &mut CffIndexMemo::disabled())
}

fn glyph_expansion_exceeds_cap_charged_memo(
    data: &[u8],
    glyph_id: u32,
    memo: &mut CffIndexMemo,
) -> (bool, u64) {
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
                let off = off as usize;
                // Duplicate offsets (64 entries all aliasing one face)
                // check that face once, not 64 times.
                if !bases.contains(&off) {
                    bases.push(off);
                }
            }
        }
        if bases.is_empty() {
            return (false, 0);
        }
    } else {
        bases.push(0);
    }
    let mut work = 0u64;
    let mut exceeds = false;
    for &base in &bases {
        if glyph_expansion_exceeds_cap_in_face(data, base, glyph_id, &mut work, memo) {
            exceeds = true;
            break;
        }
    }
    (exceeds, work)
}

/// Largest tuple×point work estimate (per expanded glyph instance,
/// summed over the component expansion) a variable-font glyph's
/// `gvar` outline may carry before it is refused: at the default
/// instance coordinates (the only ones `ab_glyph` outlines with here)
/// peak-0 tuples are active with scalar 1, and a crafted font can
/// declare 4095 of them against a ~1k-point glyph — ttf-parser's
/// `infer_deltas`/`PackedPoints` then pays points×tuples×(contour
/// scans) inside `outline()` while the raster budget only charged
/// curve points *after* the parse. Legitimate default-instance work
/// (a handful of active tuples over normal glyphs) stays orders of
/// magnitude below this.
const MAX_GVAR_WORK: u64 = 4_194_304;

/// Parsed `gvar` header facts (ttf-parser `gvar::Table::parse` shape),
/// offsets slice-relative to the `gvar` table in the face bytes.
struct GvarInfo {
    axis_count: usize,
    shared_tuples_offset: usize,
    glyph_count: usize,
    long_offsets: bool,
    data_array_offset: usize,
}

fn gvar_parse(gvar: &[u8]) -> Option<GvarInfo> {
    if sfnt_be_u32(gvar, 0)? != 0x0001_0000 {
        return None;
    }
    let axis_count = sfnt_be_u16(gvar, 4)? as usize;
    if axis_count == 0 {
        return None;
    }
    let shared_count = sfnt_be_u16(gvar, 6)? as usize;
    let shared_tuples_offset = sfnt_be_u32(gvar, 8)? as usize;
    let glyph_count = sfnt_be_u16(gvar, 12)? as usize;
    let flags = sfnt_be_u16(gvar, 14)?;
    let data_array_offset = sfnt_be_u32(gvar, 16)? as usize;
    // Shared tuple records must lie inside the table.
    let shared_len = shared_count.checked_mul(axis_count)?.checked_mul(2)?;
    let shared_end = shared_tuples_offset.checked_add(shared_len)?;
    if shared_end > gvar.len() {
        return None;
    }
    // The glyph-variation data array must start inside the table.
    if data_array_offset > gvar.len() {
        return None;
    }
    // The offsets array (glyph_count + 1 entries) sits right after the
    // 20-byte header in the parser's stream and must fit as well.
    let long_offsets = flags & 1 == 1;
    let entry_size = if long_offsets { 4 } else { 2 };
    let offsets_len = glyph_count.checked_add(1)?.checked_mul(entry_size)?;
    if 20usize.checked_add(offsets_len)? > gvar.len() {
        return None;
    }
    Some(GvarInfo {
        axis_count,
        shared_tuples_offset,
        glyph_count,
        long_offsets,
        data_array_offset,
    })
}

/// Normalized-coordinate count the parser outlines with (`coords`
/// len): the fvar axis count (capped at 64) when `fvar` parses, else
/// 0. Every coordinate is the default (0) here — this crate never
/// calls `set_variation`.
fn fvar_coords_len(fvar: Option<&[u8]>) -> usize {
    let Some(fvar) = fvar else { return 0 };
    if sfnt_be_u32(fvar, 0) != Some(0x0001_0000) {
        return 0;
    }
    let Some(axes_offset) = sfnt_be_u16(fvar, 4).map(|v| v as usize) else {
        return 0;
    };
    let Some(axis_count) = sfnt_be_u16(fvar, 8) else {
        return 0;
    };
    if axis_count == 0 {
        return 0;
    }
    let axes_len = (axis_count as usize).checked_mul(20).unwrap_or(usize::MAX);
    if axes_offset
        .checked_add(axes_len)
        .is_none_or(|e| e > fvar.len())
    {
        return 0;
    }
    (axis_count as usize).min(64)
}

/// Glyph `gid`'s variation-data range within the `gvar` slice
/// (offsets are relative to the data array), mirroring the parser's
/// short (value ×2) / long offset arrays.
fn gvar_glyph_range(gvar: &[u8], info: &GvarInfo, gid: u32) -> Option<(usize, usize)> {
    if gid as usize >= info.glyph_count {
        return None;
    }
    let read_off = |idx: u32| -> Option<usize> {
        let at = 20usize.checked_add((idx as usize).checked_mul(if info.long_offsets {
            4
        } else {
            2
        })?)?;
        if info.long_offsets {
            sfnt_be_u32(gvar, at).map(|v| v as usize)
        } else {
            sfnt_be_u16(gvar, at).map(|v| v as usize * 2)
        }
    };
    let start = info.data_array_offset.checked_add(read_off(gid)?)?;
    let end = info.data_array_offset.checked_add(read_off(gid + 1)?)?;
    if start > end || end > gvar.len() {
        return None;
    }
    Some((start, end))
}

/// Parses one packed-point-numbers blob at `at` (ttf-parser
/// `PackedPointsIter::new`): `(has_points, bytes_consumed)`. `has` is
/// false only for a zero count ("no points"); malformed runs
/// (overrun/undersized buffer) fail like the parser.
fn gvar_packed_points(data: &[u8], at: usize) -> Option<(bool, usize, usize)> {
    let b1 = *data.get(at)?;
    let (count, mut p) = if b1 & 0x80 != 0 {
        let b2 = *data.get(at.checked_add(1)?)?;
        (
            (((b1 & 0x7f) as usize) << 8) | b2 as usize,
            at.checked_add(2)?,
        )
    } else {
        (b1 as usize, at.checked_add(1)?)
    };
    if count == 0 {
        return Some((false, p - at, 0));
    }
    // Points-data start (past the 1-2 byte count header): the parser
    // bounds the packed data length from here (`s.offset() - start`),
    // so a 65535-byte data block behind a 2-byte header is valid.
    let data_start = p;
    let mut i = 0usize;
    while i < count {
        let control = *data.get(p)?;
        p += 1;
        let run = ((control & 0x7f) as usize) + 1;
        let adv = if control & 0x80 != 0 {
            run.checked_mul(2)?
        } else {
            run
        };
        data.get(p..p.checked_add(adv)?)?;
        p = p.checked_add(adv)?;
        i = i.checked_add(run)?;
    }
    if i > count || p - data_start > u16::MAX as usize {
        return None;
    }
    Some((true, p - at, i))
}

/// Tuple scalar at the all-zero instance coordinates (ttf-parser
/// `parse_tuple_variation_header` with `v == 0` on every axis; raw
/// F2DOT14 values keep the ratios exact). Peak-0 tuples keep scalar
/// 1; non-intermediate non-zero peaks are out of range at `v == 0`.
fn gvar_scalar_zero(peak: &[i16], start: Option<&[i16]>, end: Option<&[i16]>) -> f32 {
    let mut scalar = 1.0f32;
    for (ax, &peak_v) in peak.iter().enumerate() {
        if peak_v == 0 {
            continue;
        }
        if let (Some(s), Some(e)) = (start, end) {
            let (s, e) = (s[ax], e[ax]);
            if s > peak_v || peak_v > e || (s < 0 && e > 0) {
                continue;
            }
            if 0 < s || 0 > e {
                return 0.0;
            }
            if 0 < peak_v {
                if peak_v != s {
                    scalar *= (0 - s) as f32 / (peak_v - s) as f32;
                }
            } else if peak_v != e {
                scalar *= (e - 0) as f32 / (e - peak_v) as f32;
            }
        } else {
            return 0.0;
        }
    }
    scalar
}

/// Work estimate for one glyph instance's `gvar` outline: active
/// tuples (scalar > 0 at the default coordinates — peak-0 tuples are
/// always active) times the glyph's point count (+ phantom points),
/// squared for tuples carrying point numbers (shared or private),
/// whose unreferenced points drive `infer_deltas` contour rescans in
/// the parser. Header/data shapes the parser would refuse return the
/// work accumulated so far (the outline then fails closed in the
/// parser, bounded by the headers actually walked).
fn gvar_work_for_glyph(
    gvar: &[u8],
    info: &GvarInfo,
    coords_len: usize,
    gid: u32,
    points_len: usize,
) -> u64 {
    // Coordinate-count mismatch makes the parser's variation parse
    // fail before any tuple work happens.
    if coords_len != info.axis_count {
        return 0;
    }
    let Some((ds, de)) = gvar_glyph_range(gvar, info, gid) else {
        return 0;
    };
    if ds == de {
        return 0;
    }
    let d = &gvar[ds..de];
    let (Some(count_raw), Some(data_offset)) = (sfnt_be_u16(d, 0), sfnt_be_u16(d, 2)) else {
        return 0;
    };
    let tuple_count = (count_raw & 0x0fff) as usize;
    if tuple_count == 0 {
        return 0;
    }
    let mut ser = data_offset as usize;
    let mut shared_has_points = false;
    let mut shared_point_count = 0usize;
    if count_raw & 0x8000 != 0 {
        match gvar_packed_points(d, ser) {
            Some((has, consumed, points)) => {
                shared_has_points = has;
                shared_point_count = points;
                ser += consumed;
            }
            None => return 0,
        }
    }
    let points = points_len.saturating_add(4) as u64;
    let read_tuple = |buf: &[u8], at: usize| -> Option<Vec<i16>> {
        let mut out = Vec::with_capacity(info.axis_count);
        for k in 0..info.axis_count {
            out.push(sfnt_be_u16(buf, at.checked_add(k.checked_mul(2)?)?).map(|v| v as i16)?);
        }
        Some(out)
    };
    let mut pos = 4usize;
    let mut work = 0u64;
    for _ in 0..tuple_count {
        // The parser walks every tuple header (`parse_variation_tuples`)
        // whether or not its scalar ends up positive, reading the peak
        // coordinate set (plus start/end sets for intermediate tuples)
        // and evaluating the scalar over every axis: at the 64-axis cap
        // that is up to 3 coord sets × 64 reads plus the scalar pass per
        // tuple, so charge axes × coord-sets (peak + optional
        // intermediate pair + the scalar evaluation pass), never a flat
        // 1 per tuple.
        let (Some(slen), Some(tidx)) = (sfnt_be_u16(d, pos), sfnt_be_u16(d, pos + 2)) else {
            return work;
        };
        pos += 4;
        let embedded = tidx & 0x8000 != 0;
        let intermediate = tidx & 0x4000 != 0;
        let coord_sets = 2u64 + if intermediate { 2 } else { 0 };
        work = work.saturating_add(
            1u64.saturating_add((info.axis_count as u64).saturating_mul(coord_sets)),
        );
        if work > MAX_GVAR_WORK {
            return work;
        }
        let private_points = tidx & 0x2000 != 0;
        let index = (tidx & 0x0fff) as usize;
        let peak = if embedded {
            let Some(p) = read_tuple(d, pos) else {
                return work;
            };
            pos += info.axis_count * 2;
            p
        } else {
            let at = info.shared_tuples_offset.checked_add(
                index
                    .checked_mul(info.axis_count)
                    .and_then(|v| v.checked_mul(2))
                    .unwrap_or(usize::MAX),
            );
            let Some(at) = at else { return work };
            // Shared records live in the `gvar` table, not in this
            // glyph's variation-data slice.
            let Some(p) = read_tuple(gvar, at) else {
                return work;
            };
            p
        };
        let (start_t, end_t) = if intermediate {
            let (Some(s), Some(e)) = (read_tuple(d, pos), read_tuple(d, pos + info.axis_count * 2))
            else {
                return work;
            };
            pos += info.axis_count * 4;
            (Some(s), Some(e))
        } else {
            (None, None)
        };
        let scalar = gvar_scalar_zero(&peak, start_t.as_deref(), end_t.as_deref());
        if scalar > 0.0 {
            let (has_points, referenced) = if private_points {
                match gvar_packed_points(d, ser) {
                    Some((has, _, count)) => (has, count as u64),
                    None => return work,
                }
            } else {
                (shared_has_points, shared_point_count as u64)
            };
            let per = if has_points {
                points.saturating_mul(points)
            } else {
                points
            };
            // The parser's `point_numbers.clone().count()` scan walks
            // every referenced point per active tuple evaluation
            // (4095 peak-0 tuples × 32767 shared points ≈ 134M
            // iterations the point-count charge alone missed), on top
            // of the per-point `infer_deltas` contour rescans `per`
            // approximates.
            work = work.saturating_add(per).saturating_add(referenced);
            if work > MAX_GVAR_WORK {
                return work;
            }
        }
        ser = ser.saturating_add(slen as usize);
    }
    work
}

fn glyph_expansion_exceeds_cap_in_face(
    data: &[u8],
    base: usize,
    glyph_id: u32,
    work: &mut u64,
    memo: &mut CffIndexMemo,
) -> bool {
    // Table selection mirrors ttf-parser's `Face::outline_glyph`:
    // it outlines from `glyf` only when the `loca` table parses
    // (built from head format + maxp glyph count in `parse_tables`),
    // else from `CFF `, else `CFF2`. A glyf record whose loca is
    // missing/invalid (bad format, no glyph count, or an entry count
    // past `u16::MAX`) must therefore fall through to the CFF
    // checks instead of failing open — but the glyf walk below still
    // runs when its basics are present (its per-glyph loca bounds
    // mirror the parser's truncated-loca tolerance), so a
    // truncated-loca composite bomb with no CFF table stays bounded
    // too, and its `gvar` work is charged below.
    // One directory scan per face (memoised across glyphs in the
    // per-rasterize cache) instead of a full record walk per tag.
    let (dir, dir_work) = memo.sfnt_directory(data, base);
    *work = work.saturating_add(dir_work);
    let table = |tag: &[u8; 4]| dir.get(tag).copied().flatten();
    let glyf_range = table(b"glyf");
    let loca_range = table(b"loca");
    let head_range = table(b"head");
    let maxp_range = table(b"maxp");
    let num_glyphs_opt = maxp_range.and_then(|(off, _)| sfnt_be_u16(data, off + 4));
    let loc_format_opt = head_range
        .and_then(|(off, _)| sfnt_be_u16(data, off + 50))
        .map(|v| v as i16);
    // Mirror ttf-parser's `loca::Table::parse`: it refuses a loca whose
    // entry count exceeds `u16::MAX` (`u16::try_from(actual_total)`), but
    // a *truncated* loca still parses — the entry total is
    // `min(numGlyphs + 1, available)` (with `numGlyphs == u16::MAX`
    // clamped to `numGlyphs`), so a glyph whose two entries lie inside
    // the available prefix outlines through `glyf`/`gvar` exactly like a
    // full loca. Only the oversized-entry-count case falls back to
    // CFF/CFF2 in the parser, so the CFF expansion check below must run
    // for it instead of trusting `glyf` alone. The old full-length
    // requirement therefore also disabled the `gvar` charge below for
    // truncated-loca faces the parser happily outlines (repeatable
    // sub-pixel positions re-paid the tuple×points² work for free).
    let glyf_usable = matches!(
        (glyf_range, loca_range, num_glyphs_opt, loc_format_opt),
        (Some(_), Some((loca_off, loca_end)), Some(n), Some(f))
            if n > 0
                && (f == 0 || f == 1)
                && (loca_end - loca_off) / if f == 0 { 2 } else { 4 } <= u16::MAX as usize
    );
    // Normalized-coordinate count for `blend` scalar evaluation (and
    // the `gvar` charge below): the parser outlines at the face's
    // fvar axis count, all-zero coordinates.
    let gvar_coords_len = fvar_coords_len(table(b"fvar").map(|(off, end)| &data[off..end]));
    let (cff_exceeds, cff_work) = if glyf_usable {
        (false, 0)
    } else {
        let mut result = (false, 0u64);
        for tag in [b"CFF ", b"CFF2"] {
            if let Some((cff_off, cff_end)) = table(tag) {
                let (exceeds, w) = cff_expansion_exceeds_cap_charged_memo(
                    &data[cff_off..cff_end],
                    glyph_id,
                    memo,
                    gvar_coords_len,
                );
                result.1 = result.1.saturating_add(w);
                if exceeds {
                    result.0 = true;
                    break;
                }
            }
        }
        result
    };
    *work = work.saturating_add(cff_work);
    let Some((glyf_off, glyf_end)) = glyf_range else {
        // No glyf table: a CFF/CFF2 face bounds its charstring
        // expansion instead (see `cff_expansion_exceeds_cap_charged`).
        return cff_exceeds;
    };
    let Some((loca_off, loca_end)) = loca_range else {
        return cff_exceeds;
    };
    let Some((head_off, _)) = head_range else {
        return cff_exceeds;
    };
    let Some((maxp_off, _)) = maxp_range else {
        return cff_exceeds;
    };
    let Some(num_glyphs) = sfnt_be_u16(data, maxp_off + 4) else {
        return cff_exceeds;
    };
    if num_glyphs == 0 || glyph_id >= num_glyphs as u32 {
        // Past the maxp glyph count the outline walk has no glyph
        // record — but a glyph inside the `gvar` glyph range still
        // pays phantom-point tuple work in `h_advance` (the gate
        // estimates by the gvar count, not maxp). Charge its tuples
        // (0 outline points) like the missing-glyph arm below instead
        // of returning uncharged.
        if let Some((go, ge)) = table(b"gvar") {
            if let Some(info) = gvar_parse(&data[go..ge]) {
                let w = gvar_work_for_glyph(&data[go..ge], &info, gvar_coords_len, glyph_id, 0);
                *work = work.saturating_add(w);
                if w > MAX_GVAR_WORK {
                    return true;
                }
            }
        }
        return cff_exceeds;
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
    // Variable-font `gvar` path: when the parser outlines through
    // `gvar` (glyf usable + a parseable `gvar` table), tuple×point
    // work is charged (and capped) per expanded instance below,
    // before `outline()` runs it.
    let gvar_range_opt = if glyf_usable { table(b"gvar") } else { None };
    let gvar_parsed = gvar_range_opt.and_then(|(off, end)| gvar_parse(&data[off..end]));
    let mut gvar_work_total: u64 = 0;
    let mut visited = 0usize;
    // Component references *pushed* so far (root included): bounding
    // pushes, not just pops, caps the stack itself — one glyph record
    // can carry length/4 components, so counting only on pop let the
    // stack grow by that many entries per visited glyph (unbounded
    // allocation in the pre-check itself) before the pop cap fired.
    let mut pushed = 1usize;
    let mut expanded_points = 0usize;
    let mut stack = vec![glyph_id];
    // Charge one glyph instance's `gvar` tuple×point work, returning
    // true (over budget) like the simple/composite arms below. Used
    // for EVERY glyph shape — including missing/truncated/empty/
    // contours==0 glyphs, whose outlines the parser may skip but
    // whose phantom points `h_advance` still walks (tuple headers +
    // shared point counts, estimated here from the `gvar` ranges
    // alone with 0 outline points).
    macro_rules! charge_gvar {
        ($gid:expr, $points:expr) => {{
            if let (Some(info), Some((go, ge))) = (&gvar_parsed, gvar_range_opt) {
                let w = gvar_work_for_glyph(&data[go..ge], info, gvar_coords_len, $gid, $points);
                *work = work.saturating_add(w);
                gvar_work_total = gvar_work_total.saturating_add(w);
                if gvar_work_total > MAX_GVAR_WORK {
                    return true;
                }
            }
        }};
    }
    while let Some(gid) = stack.pop() {
        visited += 1;
        if visited > MAX_EXPANDED_GLYPH_COMPONENTS {
            charge_gvar!(gid, 0);
            return true;
        }
        let Some((start, end)) = glyph_range(gid) else {
            // Missing/truncated glyph (bad loca entry): no outline to
            // charge points from, but phantom-point work still walks
            // this glyph's tuples — charge it (0 outline points).
            charge_gvar!(gid, 0);
            continue;
        };
        *work = work
            .saturating_add(end.saturating_sub(start) as u64)
            .saturating_add(16);
        if end.saturating_sub(start) < 10 {
            // Empty/truncated glyph record: same phantom charge.
            charge_gvar!(gid, 0);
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
                    // Truncated endpoints array: charge the phantom
                    // work (0 outline points) before refusing, so the
                    // advance gate's work total still reflects it.
                    charge_gvar!(gid, 0);
                    return true;
                }
                if let Some(last) = sfnt_be_u16(data, start + 10 + 2 * (n - 1)) {
                    expanded_points = expanded_points.saturating_add(last as usize + 1);
                    // Charge this glyph's tuple×point work BEFORE the
                    // points-cap early return: the advance gate reads
                    // (exceeds && work > MAX_GVAR_WORK), and returning
                    // first left `work` at the byte charge alone, so a
                    // >16384-point glyph's phantom work in `h_advance`
                    // was never gated.
                    charge_gvar!(gid, last as usize + 1);
                    if expanded_points > MAX_EXPANDED_GLYPH_POINTS {
                        return true;
                    }
                } else {
                    charge_gvar!(gid, 0);
                }
            }
            Some(c) if c < 0 => {}
            // contours == 0 (or unreadable): no outline points, but
            // phantom-point tuple work still runs in `h_advance`.
            _ => {
                charge_gvar!(gid, 0);
                continue;
            }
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
        let mut comp_count = 0usize;
        let mut components_overflow = false;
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
            comp_count += 1;
            if pushed > MAX_EXPANDED_GLYPH_COMPONENTS {
                if gid == glyph_id {
                    // Root glyph: keep counting its remaining records
                    // (bounded by this one record's length, walked
                    // once) so the phantom-points charge below uses
                    // the FULL component count — the parser's
                    // `points_len` for a composite — instead of the
                    // partial count at the early return, which left
                    // the advance gate's tuple×points estimate short.
                    // Nothing further is pushed.
                    components_overflow = true;
                } else {
                    // Non-root glyph (the root's own charge already
                    // ran): charge this glyph's partial tuple×points
                    // work before returning, mirroring the simple arm.
                    charge_gvar!(gid, comp_count);
                    return true;
                }
            } else {
                stack.push(comp as u32);
            }
            p += total;
            if flags & 0x0020 == 0 {
                break;
            }
        }
        // Composite `gvar` work is per component (the parser's
        // `points_len` for a composite glyph), charged like the
        // simple-glyph arm above.
        charge_gvar!(gid, comp_count);
        if components_overflow {
            return true;
        }
    }
    cff_exceeds
}

/// One CFF INDEX, parsed lazily per item like ttf-parser's
/// `parse_index`: the raw offset table and the offset just past the
/// index are recorded, and each entry's byte range is computed on
/// demand by [`CffIndex::item`]. A malformed entry (zero first/next
/// offset, non-monotonic, out of table, unreadable offset bytes)
/// invalidates only that item — unused malformed entries must not
/// disable the whole precheck. `after` is `None` only when the
/// following structure cannot be located at all (last offset
/// unreadable or past the buffer), which fails open at the caller.
struct CffIndex {
    count: usize,
    data_start: usize,
    offsets: CffOffsets,
    after: Option<usize>,
    /// Offset-table entries actually scanned while parsing this INDEX
    /// (the allocation + per-entry read work). Charged to the caller's
    /// raster budget by the expansion precheck: re-parsing a 65535-entry
    /// INDEX per glyph id previously cost the budget nothing, so many
    /// distinct glyph ids re-paid the scan for free.
    scan_work: u64,
}

/// How a `CffIndex`'s offset table is stored. The u16-count CFF1 path
/// materialises (count ≤ 65535, bounded); the u32-count CFF2 path
/// streams: only the header facts are kept and each requested entry's
/// offset is read on demand from the table bytes in `item()`, so a
/// crafted ~64 MB offset table no longer allocates ~1 GB of
/// `Vec<Option<usize>>` before the memo budget caps apply.
enum CffOffsets {
    Materialized(Vec<Option<usize>>),
    Streamed {
        offsets_start: usize,
        off_size: usize,
        /// Entries whose bytes lie inside the buffer (≤ count + 1).
        available: usize,
    },
}

impl CffIndex {
    /// Raw offset-table entry `idx` (0-based over `count + 1` entries),
    /// read on demand for streamed indexes.
    fn offset_at(&self, data: &[u8], idx: usize) -> Option<usize> {
        match &self.offsets {
            CffOffsets::Materialized(offsets) => offsets.get(idx).copied().flatten(),
            CffOffsets::Streamed {
                offsets_start,
                off_size,
                available,
            } => {
                if idx >= *available {
                    return None;
                }
                let at = offsets_start.checked_add(idx.checked_mul(*off_size)?)?;
                let bytes = data.get(at..at.checked_add(*off_size)?)?;
                let mut v = 0usize;
                for &b in bytes {
                    v = (v << 8) | b as usize;
                }
                Some(v)
            }
        }
    }

    /// Byte range of entry `idx` (absolute in the CFF table), or
    /// `None` when this entry alone is malformed.
    fn item(&self, data: &[u8], idx: usize) -> Option<(usize, usize)> {
        let raw_start = self.offset_at(data, idx)?;
        let raw_end = self.offset_at(data, idx + 1)?;
        if raw_start == 0 || raw_end == 0 {
            return None;
        }
        let s = self.data_start.checked_add(raw_start - 1)?;
        let e = self.data_start.checked_add(raw_end - 1)?;
        if s > e || e > data.len() {
            return None;
        }
        Some((s, e))
    }
}

/// Per-`rasterize` memo of parsed CFF INDEX offset tables, keyed by
/// `(table pointer, index start, is-u32-count)`: many distinct glyph ids
/// in one text layer re-parse the same Name/Top/String/Global/CharStrings
/// (and local-subr) indexes, each up to 65535 scanned entries — without
/// the memo every glyph id paid that allocation again. The font buffers
/// behind a memo key stay alive for the whole `rasterize` call that owns
/// the cache (the primary font by reference, fallbacks as statics), so a
/// pointer key cannot alias a different buffer within the call. A miss
/// charges its scanned entries (×4, like expanded ops); a hit charges a
/// flat 1. Retained tables are capped by entry and total scanned entries.
struct CffIndexMemo {
    map: HashMap<(usize, usize, bool), Rc<CffIndex>>,
    scanned_entries: u64,
    enabled: bool,
    /// Parsed sfnt table directories by `(data ptr, face base)`: a face
    /// check looks up ~6 tags, and rescanning up to 65535 directory
    /// records per tag per glyph froze on crafted faces.
    sfnt_dirs: HashMap<(usize, usize), Rc<HashMap<[u8; 4], Option<(usize, usize)>>>>,
    /// Insertion/access order of `sfnt_dirs` keys (oldest first) for
    /// eviction once the aggregate retained-record cap is reached.
    sfnt_dir_order: std::collections::VecDeque<(usize, usize)>,
    /// Total directory records retained across `sfnt_dirs` (sum of the
    /// per-face map lengths): the entry cap alone (64 faces) retained
    /// 64 × 65535 records — hundreds of MB from a ~1 MB crafted TTC —
    /// per `rasterize` call.
    sfnt_dir_records: usize,
}

/// The memo owned by an `OutlineCache` is enabled; the standalone
/// precheck entry points build a disabled one so their charges reflect
/// a cold parse.
impl Default for CffIndexMemo {
    fn default() -> Self {
        Self {
            map: HashMap::new(),
            scanned_entries: 0,
            enabled: true,
            sfnt_dirs: HashMap::new(),
            sfnt_dir_order: std::collections::VecDeque::new(),
            sfnt_dir_records: 0,
        }
    }
}

/// Retained sfnt directories per memo (in addition to the aggregate
/// record cap below, which is the binding constraint for TTC faces
/// with near-65535-record directories).
const SFNT_DIR_MEMO_MAX_DIRS: usize = 64;
/// Total directory records retained across all memoised sfnt
/// directories plus the CFF INDEX scan budget: one 65535-record
/// directory is a few MB of map entries, so this bounds the memo to
/// a handful of MB even for a 64-face crafted TTC.
const SFNT_DIR_MEMO_MAX_RECORDS: usize = 65_535;
const CFF_INDEX_MEMO_MAX_ENTRIES: usize = 128;
const CFF_INDEX_MEMO_MAX_SCANNED: u64 = 4_000_000;
/// Budget units charged per INDEX offset entry scanned on a memo miss.
const CFF_INDEX_WORK_PER_ENTRY: u64 = 4;

impl CffIndexMemo {
    #[cfg(test)]
    fn disabled() -> Self {
        Self {
            map: HashMap::new(),
            scanned_entries: 0,
            enabled: false,
            sfnt_dirs: HashMap::new(),
            sfnt_dir_order: std::collections::VecDeque::new(),
            sfnt_dir_records: 0,
        }
    }

    /// The parsed sfnt directory of the face at `base` in `data`, plus
    /// the budget charge (records scanned on a miss, flat 1 on a hit).
    fn sfnt_directory(
        &mut self,
        data: &[u8],
        base: usize,
    ) -> (Rc<HashMap<[u8; 4], Option<(usize, usize)>>>, u64) {
        let key = (data.as_ptr() as usize, base);
        if self.enabled {
            if let Some(dir) = self.sfnt_dirs.get(&key) {
                // Refresh recency so eviction drops the least recently
                // used directory first.
                if let Some(pos) = self.sfnt_dir_order.iter().position(|k| *k == key) {
                    if let Some(k) = self.sfnt_dir_order.remove(pos) {
                        self.sfnt_dir_order.push_back(k);
                    }
                }
                return (dir.clone(), 1);
            }
        }
        let (dir, scanned) = sfnt_parse_directory(data, base);
        let records = dir.len();
        let rc = Rc::new(dir);
        if self.enabled && records <= SFNT_DIR_MEMO_MAX_RECORDS {
            // Aggregate record cap: evict oldest directories until the
            // new one fits (total retained records and directory count).
            while self.sfnt_dir_records.saturating_add(records) > SFNT_DIR_MEMO_MAX_RECORDS
                || self.sfnt_dirs.len() >= SFNT_DIR_MEMO_MAX_DIRS
            {
                let Some(old_key) = self.sfnt_dir_order.pop_front() else {
                    break;
                };
                if let Some(old) = self.sfnt_dirs.remove(&old_key) {
                    self.sfnt_dir_records = self.sfnt_dir_records.saturating_sub(old.len());
                }
            }
            if self.sfnt_dir_records.saturating_add(records) <= SFNT_DIR_MEMO_MAX_RECORDS
                && self.sfnt_dirs.len() < SFNT_DIR_MEMO_MAX_DIRS
            {
                self.sfnt_dir_records = self.sfnt_dir_records.saturating_add(records);
                self.sfnt_dir_order.push_back(key);
                self.sfnt_dirs.insert(key, rc.clone());
            }
        }
        (rc, scanned)
    }

    /// The INDEX at `start` in `data` (`cff2` selects the u32 count),
    /// plus the budget charge for obtaining it.
    fn index(&mut self, data: &[u8], start: usize, cff2: bool) -> (Option<Rc<CffIndex>>, u64) {
        let key = (data.as_ptr() as usize, start, cff2);
        if self.enabled {
            if let Some(idx) = self.map.get(&key) {
                return (Some(idx.clone()), 1);
            }
        }
        let parsed = if cff2 {
            cff_index_u32(data, start)
        } else {
            cff_index(data, start)
        };
        let Some(idx) = parsed else {
            return (None, 1);
        };
        let charge = idx.scan_work.saturating_mul(CFF_INDEX_WORK_PER_ENTRY);
        if self.enabled
            && self.map.len() < CFF_INDEX_MEMO_MAX_ENTRIES
            && self.scanned_entries.saturating_add(idx.scan_work) <= CFF_INDEX_MEMO_MAX_SCANNED
        {
            self.scanned_entries = self.scanned_entries.saturating_add(idx.scan_work);
            let rc = Rc::new(idx);
            self.map.insert(key, rc.clone());
            return (Some(rc), charge);
        }
        (Some(Rc::new(idx)), charge)
    }
}

fn cff_index(data: &[u8], start: usize) -> Option<CffIndex> {
    let count = sfnt_be_u16(data, start)? as usize;
    if count == 0 {
        return Some(CffIndex {
            count: 0,
            data_start: start.checked_add(2)?,
            offsets: CffOffsets::Materialized(Vec::new()),
            after: start.checked_add(2),
            scan_work: 1,
        });
    }
    let off_size = *data.get(start.checked_add(2)?)? as usize;
    if !(1..=4).contains(&off_size) {
        return None;
    }
    let offsets_start = start.checked_add(3)?;
    let data_start = offsets_start
        .checked_add((count + 1).checked_mul(off_size)?)
        .unwrap_or(usize::MAX);
    let mut offsets = Vec::with_capacity(count + 1);
    for i in 0..=count {
        let raw = offsets_start
            .checked_add(i.checked_mul(off_size)?)
            .and_then(|at| {
                let bytes = data.get(at..at.checked_add(off_size)?)?;
                let mut v = 0usize;
                for &b in bytes {
                    v = (v << 8) | b as usize;
                }
                Some(v)
            });
        offsets.push(raw);
    }
    // Offset just past the index data (from the last raw offset,
    // zero meaning empty data at `data_start`); `None` when the
    // next structure cannot be located.
    let after = match offsets.last().copied().flatten() {
        Some(0) => (data_start <= data.len()).then_some(data_start),
        Some(last) => data_start
            .checked_add(last - 1)
            .filter(|e| *e <= data.len()),
        None => None,
    };
    Some(CffIndex {
        count,
        data_start,
        offsets: CffOffsets::Materialized(offsets),
        after,
        scan_work: count as u64 + 1,
    })
}

/// CFF2 INDEX (ttf-parser `parse_index::<u32>`): the count is a `u32`
/// instead of the CFF1 `u16`. A count of 0 or `u32::MAX` is the empty
/// index. The offset table is streamed (see `CffOffsets`): entries are
/// read on demand in `item()`, so a crafted huge count allocates
/// nothing past the header — the entries beyond the buffer read as
/// malformed (`None`) items, exactly like unreadable CFF1 entries.
fn cff_index_u32(data: &[u8], start: usize) -> Option<CffIndex> {
    let count_raw = sfnt_be_u32(data, start)?;
    let after_count = start.checked_add(4)?;
    if count_raw == 0 || count_raw == u32::MAX {
        return Some(CffIndex {
            count: 0,
            data_start: after_count,
            offsets: CffOffsets::Materialized(Vec::new()),
            after: Some(after_count),
            scan_work: 1,
        });
    }
    let count = count_raw as usize;
    let off_size = *data.get(after_count)? as usize;
    if !(1..=4).contains(&off_size) {
        return None;
    }
    let offsets_start = after_count.checked_add(1)?;
    let data_start = offsets_start
        .checked_add((count + 1).checked_mul(off_size)?)
        .unwrap_or(usize::MAX);
    // Entries whose bytes lie inside the buffer. The offsets are NOT
    // materialised: `available` is pure arithmetic, the last entry is
    // read on demand below, and `item()` streams each requested entry.
    // `scan_work` keeps counting the entries in the buffer so the
    // memo/raster budget charges exactly as before (the memo retains
    // only the streamed header, but the charge bounds table sizes).
    let available = (data.len().saturating_sub(offsets_start) / off_size).min(count + 1);
    // Entries past the buffer are present in count but unreadable:
    // `item()` past `available` reads as a malformed entry, matching
    // the parser's refusal of the table.
    let scanned_all = available == count + 1;
    let after = if scanned_all {
        // Only the last offset locates the following structure; read
        // just that entry instead of scanning the whole table.
        let last_at = offsets_start + count * off_size;
        let last = data.get(last_at..last_at + off_size).map(|bytes| {
            let mut v = 0usize;
            for &b in bytes {
                v = (v << 8) | b as usize;
            }
            v
        });
        match last {
            Some(0) => (data_start <= data.len()).then_some(data_start),
            Some(last) => data_start
                .checked_add(last - 1)
                .filter(|e| *e <= data.len()),
            None => None,
        }
    } else {
        None
    };
    Some(CffIndex {
        count,
        data_start,
        offsets: CffOffsets::Streamed {
            offsets_start,
            off_size,
            available,
        },
        after,
        scan_work: if scanned_all {
            count as u64 + 1
        } else {
            available as u64
        },
    })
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
            // Fixed16.16 converts through f32 in the parser
            // (`Fixed(n as f32 / 65536.0)` on its f32 argument stack): an
            // exact-f64 value here truncates differently at integer
            // boundaries a large Fixed sits just below (f32 rounds it up
            // to the integer), shifting a following subr/seac/blend
            // operand by one versus the outline the parser executes.
            let v = i32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]) as f32 / 65536.0;
            *i += 5;
            Some(f64::from(v))
        }
        _ => None,
    }
}

/// One DICT number at `*i`: the Type2 ranges of [`cff_number`] plus
/// the DICT-only encodings 29 (longint, i32) and 30 (real, nibble
/// string) from ttf-parser's `parse_number`. The cursor advances
/// only on success, so a malformed operand is non-fatal: callers
/// drop it and resync one byte later instead of discarding the
/// whole Top/Private scan. (255 is a reserved DICT operator, not a
/// number — callers dispatch it as an operator before this.)
fn cff_dict_number(data: &[u8], i: &mut usize) -> Option<f64> {
    let b = *data.get(*i)?;
    match b {
        29 => {
            let bytes = data.get(*i + 1..*i + 5)?;
            let v = i32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]) as f64;
            *i += 5;
            Some(v)
        }
        30 => {
            // Real number: nibble-encoded ASCII, `f` nibble ends it
            // (the byte carrying it is consumed whole).
            let mut j = *i + 1;
            let mut text: Vec<u8> = Vec::new();
            loop {
                let byte = *data.get(j)?;
                j += 1;
                for nib in [byte >> 4, byte & 0x0f] {
                    match nib {
                        15 => {
                            let s = std::str::from_utf8(&text).ok()?;
                            let v = s.parse::<f64>().ok()?;
                            *i = j;
                            return Some(v);
                        }
                        0..=9 => text.push(b'0' + nib),
                        10 => text.push(b'.'),
                        11 => text.push(b'E'),
                        12 => {
                            text.push(b'E');
                            text.push(b'-');
                        }
                        14 => text.push(b'-'),
                        _ => return None,
                    }
                    if text.len() > 64 {
                        return None;
                    }
                }
            }
        }
        _ => cff_number(data, i),
    }
}

/// Length-aware skip of one DICT number at `*i`, mirroring ttf-parser's
/// `skip_number`: fixed-width payloads are skipped by length, and a
/// real (30) is skipped to the byte carrying an `f` nibble regardless
/// of nibble validity/length (invalid reals — nibble 13, unparseable
/// text, past the 64-char float stack — are still consumed whole, so
/// the following operator tokens stay aligned with the parser's
/// operator search). `None` only when the payload runs past the
/// buffer (truncated): the parser's operator search ends there.
fn cff_dict_skip_number(data: &[u8], i: &mut usize) -> Option<()> {
    let b = *data.get(*i)?;
    match b {
        28 => {
            data.get(*i + 1..*i + 3)?;
            *i += 3;
        }
        29 => {
            data.get(*i + 1..*i + 5)?;
            *i += 5;
        }
        30 => {
            let mut j = *i + 1;
            loop {
                let byte = *data.get(j)?;
                j += 1;
                if byte >> 4 == 15 || byte & 0x0f == 15 {
                    break;
                }
            }
            *i = j;
        }
        32..=246 => {
            *i += 1;
        }
        247..=254 => {
            data.get(*i + 1)?;
            *i += 2;
        }
        _ => return None,
    }
    Some(())
}

/// Outcome of reading one DICT number leniently (see
/// [`cff_dict_skip_number`]): a strict value, a complete-but-invalid
/// number (consumed whole, no value), or a truncated payload (the
/// scan ends, retaining offsets found so far — the parser's operator
/// search ends there instead of reinterpreting payload bytes as
/// phantom operators that overwrite parsed offsets).
enum DictNumber {
    Value(f64),
    Invalid,
    Truncated,
}

fn cff_dict_number_lenient(data: &[u8], i: &mut usize) -> DictNumber {
    let start = *i;
    match cff_dict_number(data, i) {
        Some(v) => DictNumber::Value(v),
        None => {
            let mut j = start;
            match cff_dict_skip_number(data, &mut j) {
                Some(()) => {
                    *i = j;
                    DictNumber::Invalid
                }
                None => DictNumber::Truncated,
            }
        }
    }
}

/// One operator run of a DICT scan: operands are stored only up to the
/// parser's arguments-buffer cap (ttf-parser `parse_operands` stops
/// storing at the buffer length but keeps the operator search going),
/// the total count is still tracked (exactly-one/two-operand forms
/// fail closed when the run overflows the cap, exactly like the
/// parser's truncated `operands_len == cap`), and a complete-but-
/// invalid number poisons the run (the parser's `parse_number` fails
/// for that operator's operands) without ending the scan. Numbers are
/// always consumed by length, never rescanned byte-wise, so payload
/// bytes can never be reinterpreted as phantom operators.
struct DictRun {
    operands: Vec<f64>,
    total: usize,
    invalid: bool,
    cap: usize,
}

impl DictRun {
    fn new(cap: usize) -> Self {
        Self {
            operands: Vec::new(),
            total: 0,
            invalid: false,
            cap,
        }
    }
    fn clear(&mut self) {
        self.operands.clear();
        self.total = 0;
        self.invalid = false;
    }
    /// The stored operands when the run is exactly `n` valid operands
    /// (parser `parse_offset`/`parse_range` shape), else `None`.
    fn exact(&self, n: usize) -> Option<&[f64]> {
        if self.invalid || self.total != n {
            None
        } else {
            Some(&self.operands)
        }
    }
    fn push(&mut self, v: f64) {
        self.total = self.total.saturating_add(1);
        if self.operands.len() < self.cap {
            self.operands.push(v);
        }
    }
}

/// Whether `b` is a one-byte DICT operator (ttf-parser
/// `is_dict_one_byte_op`): 0..=27, 31 and 255 are operators;
/// 28/29/30/32..=254 are numbers.
fn cff_dict_is_operator(b: u8) -> bool {
    b <= 27 || b == 31 || b == 255
}

/// Offset operand -> `usize` the way ttf-parser's `parse_offset` does:
/// through `i32` (`operands[0] as i32`, then `usize::try_from`), which
/// truncates toward zero — so a fractional operand in `(-1, 0)` becomes
/// offset 0 and resolves (a Private/Subrs offset of `-0.5` executes the
/// locals at table offset 0 in the parser, and must here too, or the
/// estimator dropped the Private DICT and treated its calls as leaves).
/// Negative integers, non-finite and out-of-i32-range values still
/// reject instead of saturating (`1e999 as usize` overflowed offsets
/// into panics downstream).
fn cff_offset_usize(v: f64) -> Option<usize> {
    if !v.is_finite() {
        return None;
    }
    let t = v.trunc();
    (t >= 0.0 && t <= i32::MAX as f64).then_some(t as usize)
}

/// Top DICT scan: `(CharStrings offset, Private DICT (size, offset),
/// is_cid, charset offset)`, mirroring ttf-parser's two-phase
/// `DictionaryParser` (operator search with length-aware
/// `skip_number`, operands parsed per operator): a truncated number
/// ends the search retaining offsets found so far (payload bytes are
/// never reinterpreted as phantom operators overwriting them), a
/// complete-but-invalid number poisons only its operand run, and
/// over-cap runs truncate the stored stack per operator instead of
/// aborting the scan (the caller charges the dict bytes scanned).
/// An op 17 whose operands do not parse as exactly one offset fails
/// the whole scan, like the parser's `parse_offset()?`.
fn cff_top_dict(
    data: &[u8],
) -> Option<(Option<usize>, Option<(usize, usize)>, bool, Option<usize>)> {
    let mut run = DictRun::new(MAX_CFF_STACK);
    let mut charstrings = None;
    let mut private = None;
    let mut cid = false;
    let mut charset = None;
    let mut i = 0usize;
    while i < data.len() {
        let b = data[i];
        if b == 12 {
            match data.get(i + 1) {
                Some(&op2) => {
                    if op2 == 30 {
                        cid = true; // ROS: CID-keyed font
                    }
                    i += 2;
                    run.clear();
                }
                None => break,
            }
        } else if cff_dict_is_operator(b) {
            match b {
                17 => {
                    let v = run.exact(1).and_then(|ops| cff_offset_usize(ops[0]))?;
                    charstrings = Some(v);
                }
                18 => {
                    private = run.exact(2).and_then(|ops| {
                        Some((cff_offset_usize(ops[0])?, cff_offset_usize(ops[1])?))
                    });
                }
                15 => {
                    // ttf-parser's `parse_offset` requires exactly one
                    // operand; any other count leaves the default
                    // (ISOAdobe) charset in place — taking the last of
                    // several operands resolved seac codes through a
                    // charset the parser never uses, so seac glyphs
                    // expanded through the wrong glyphs uncounted.
                    charset = run.exact(1).and_then(|ops| cff_offset_usize(ops[0]));
                }
                _ => {}
            }
            i += 1;
            run.clear();
        } else {
            match cff_dict_number_lenient(data, &mut i) {
                DictNumber::Value(v) => run.push(v),
                DictNumber::Invalid => {
                    run.invalid = true;
                    run.total = run.total.saturating_add(1);
                }
                // Truncated payload: the parser's operator search ends
                // here; offsets found so far stand.
                DictNumber::Truncated => break,
            }
        }
    }
    Some((charstrings, private, cid, charset))
}

/// Private DICT scan: the `Subrs` offset (op 19, exactly one operand
/// like the parser's `parse_offset`), if present. Number handling
/// mirrors [`cff_top_dict`]: length-aware consumption, truncated
/// payloads end the scan retaining the offset found so far, invalid
/// or over-cap runs fail the operator's operands (assigning `None`,
/// like the parser) without aborting the scan.
fn cff_private_subrs(data: &[u8]) -> Option<usize> {
    let mut run = DictRun::new(MAX_CFF_STACK);
    let mut subrs = None;
    let mut i = 0usize;
    while i < data.len() {
        let b = data[i];
        if b == 12 {
            match data.get(i + 1) {
                Some(_) => {
                    i += 2;
                    run.clear();
                }
                None => break,
            }
        } else if cff_dict_is_operator(b) {
            if b == 19 {
                subrs = run.exact(1).and_then(|ops| cff_offset_usize(ops[0]));
            }
            i += 1;
            run.clear();
        } else {
            match cff_dict_number_lenient(data, &mut i) {
                DictNumber::Value(v) => run.push(v),
                DictNumber::Invalid => {
                    run.invalid = true;
                    run.total = run.total.saturating_add(1);
                }
                DictNumber::Truncated => break,
            }
        }
    }
    subrs
}

/// ttf-parser `DictionaryParser::parse_offset`: exactly one operand,
/// converted through `i32` (negative/huge operands fail).
fn cff2_parse_offset(operands: &[f64]) -> Option<usize> {
    if operands.len() == 1 {
        cff_offset_usize(operands[0])
    } else {
        None
    }
}

/// CFF2 Top DICT scan (ttf-parser `parse_top_dict`): `(CharStrings
/// offset, FDArray offset, VariationStore offset)`. Two-byte operators
/// read as `1200 + second byte` (FDArray is 12 36 → 1236). A CharStrings
/// offset that does not parse exactly-one-operand fails the whole scan,
/// as does a final offset of 0; FDArray/VariationStore offsets simply
/// stay unset when malformed. Number handling mirrors the parser's
/// `skip_number`/`parse_operands`: complete-but-invalid numbers
/// (invalid/unparseable/over-long reals) are consumed whole as
/// operands and scanning continues to later clean operators, over-cap
/// runs truncate the stored stack per operator, and only a truncated
/// payload ends the operator search.
fn cff2_top_dict(data: &[u8]) -> Option<(usize, Option<usize>, Option<usize>)> {
    let mut run = DictRun::new(MAX_CFF2_STACK);
    let mut charstrings = None;
    let mut fdarray = None;
    let mut varstore = None;
    let mut i = 0usize;
    while i < data.len() {
        let b = data[i];
        if b == 12 {
            let Some(&op2) = data.get(i + 1) else { break };
            if op2 == 36 {
                fdarray = run.exact(1).and_then(cff2_parse_offset);
            }
            i += 2;
            run.clear();
        } else if cff_dict_is_operator(b) {
            match b {
                17 => {
                    charstrings = Some(run.exact(1).and_then(cff2_parse_offset)?);
                }
                24 => {
                    varstore = run.exact(1).and_then(cff2_parse_offset);
                }
                _ => {}
            }
            i += 1;
            run.clear();
        } else {
            match cff_dict_number_lenient(data, &mut i) {
                DictNumber::Value(v) => run.push(v),
                DictNumber::Invalid => {
                    run.invalid = true;
                    run.total = run.total.saturating_add(1);
                }
                DictNumber::Truncated => break,
            }
        }
    }
    let charstrings = charstrings?;
    if charstrings == 0 {
        return None;
    }
    Some((charstrings, fdarray, varstore))
}

/// CFF2 Font DICT scan: the Private DICT `(size, offset)` range from
/// op 18 (exactly two operands, through `i32`), stopping at the first
/// op 18 like the parser.
fn cff2_font_dict_private(data: &[u8]) -> Option<(usize, usize)> {
    let mut run = DictRun::new(MAX_CFF2_STACK);
    let mut i = 0usize;
    while i < data.len() {
        let b = data[i];
        if b == 12 {
            data.get(i + 1)?;
            i += 2;
            run.clear();
        } else if cff_dict_is_operator(b) {
            if b == 18 {
                // Invalid/over-cap/over-long operand runs fail this
                // operator's operands (the parser stops the Font DICT
                // search here with no range), like a wrong count.
                let ops = run.exact(2)?;
                let size = cff_offset_usize(ops[0])?;
                let off = cff_offset_usize(ops[1])?;
                return Some((size, off));
            }
            i += 1;
            run.clear();
        } else {
            match cff_dict_number_lenient(data, &mut i) {
                DictNumber::Value(v) => run.push(v),
                DictNumber::Invalid => {
                    run.invalid = true;
                    run.total = run.total.saturating_add(1);
                }
                DictNumber::Truncated => break,
            }
        }
    }
    None
}

/// CFF2 Private DICT scan: the `Subrs` offset (op 19, exactly one
/// operand), stopping at the first op 19 like the parser.
fn cff2_private_subrs(data: &[u8]) -> Option<usize> {
    let mut run = DictRun::new(MAX_CFF2_STACK);
    let mut i = 0usize;
    while i < data.len() {
        let b = data[i];
        if b == 12 {
            data.get(i + 1)?;
            i += 2;
            run.clear();
        } else if cff_dict_is_operator(b) {
            if b == 19 {
                return run.exact(1).and_then(cff2_parse_offset);
            }
            i += 1;
            run.clear();
        } else {
            match cff_dict_number_lenient(data, &mut i) {
                DictNumber::Value(v) => run.push(v),
                DictNumber::Invalid => {
                    run.invalid = true;
                    run.total = run.total.saturating_add(1);
                }
                DictNumber::Truncated => break,
            }
        }
    }
    None
}

/// Expanded-work bounds for one glyph's charstring execution
/// (mirrors the caps the old per-charstring scan traversal used).
const MAX_CFF_EXPANDED_OPS: u64 = 65_536;
const MAX_CFF_EXPANDED_VISITS: u64 = 4096;
/// ttf-parser's CFF1 arguments-stack cap.
const MAX_CFF_STACK: usize = 48;
/// ttf-parser's CFF2 arguments-stack cap (DICT operand runs cap here too).
const MAX_CFF2_STACK: usize = 513;
/// ttf-parser's charstring nesting limit (`STACK_LIMIT`).
const CFF_STACK_LIMIT: u8 = 10;

/// Standard Encoding (Adobe TN #5176 App. B): seac code → SID,
/// shared with ttf-parser's `seac_code_to_glyph_id`.
const CFF_STANDARD_ENCODING: [u8; 256] = [
    0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
    1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16, 17, 18, 19, 20, 21, 22, 23, 24, 25, 26,
    27, 28, 29, 30, 31, 32, 33, 34, 35, 36, 37, 38, 39, 40, 41, 42, 43, 44, 45, 46, 47, 48, 49, 50,
    51, 52, 53, 54, 55, 56, 57, 58, 59, 60, 61, 62, 63, 64, 65, 66, 67, 68, 69, 70, 71, 72, 73, 74,
    75, 76, 77, 78, 79, 80, 81, 82, 83, 84, 85, 86, 87, 88, 89, 90, 91, 92, 93, 94, 95, 0, 0, 0, 0,
    0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 96,
    97, 98, 99, 100, 101, 102, 103, 104, 105, 106, 107, 108, 109, 110, 0, 111, 112, 113, 114, 0,
    115, 116, 117, 118, 119, 120, 121, 122, 0, 123, 0, 124, 125, 126, 127, 128, 129, 130, 131, 0,
    132, 133, 0, 134, 135, 136, 137, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 138, 0, 139,
    0, 0, 0, 0, 140, 141, 142, 143, 0, 0, 0, 0, 0, 144, 0, 0, 0, 145, 0, 0, 146, 147, 148, 149, 0,
    0, 0, 0,
];

/// Charset resolution for seac codes (ttf-parser `seac_code_to_glyph_id`):
/// ISOAdobe maps SID→GID directly, Expert/ExpertSubset never
/// resolve a seac code, custom charsets go through their SID table.
enum CffCharset {
    IsoAdobe,
    Unresolved,
    SidToGid(Vec<u32>),
}

impl CffCharset {
    fn seac_gid(&self, code: f64) -> Option<u32> {
        // Mirror the parser's `u8::try_num_from`: truncate toward zero
        // through `i32` (exclusive range `(MIN-1, MAX+1)`), then require
        // the `u8` range. A fractional code (65.9) therefore executes
        // base/accent glyph 65 in the parser and must be counted here;
        // negative/huge truncations are real `InvalidSeacCode`
        // failures (the caller aborts `exceeded`, fail-closed).
        if !(code >= i32::MIN as f64 && code < 2_147_483_648.0) {
            return None;
        }
        let code = u8::try_from(code.trunc() as i32).ok()? as usize;
        let sid = CFF_STANDARD_ENCODING[code] as usize;
        match self {
            CffCharset::IsoAdobe => (code <= 228).then_some(sid as u32),
            CffCharset::Unresolved => None,
            CffCharset::SidToGid(map) => {
                if sid == 0 {
                    Some(0)
                } else {
                    map.get(sid).copied().filter(|g| *g != u32::MAX)
                }
            }
        }
    }
}

/// Parses the charset at the Top DICT `charset` offset (absent/0 =
/// ISOAdobe, 1/2 = Expert (seac-unresolvable), else a format 0/1/2
/// SID table at that offset), bounded by the CharStrings count and
/// the buffer.
fn cff_charset(cff: &[u8], offset: Option<usize>, num_glyphs: usize) -> CffCharset {
    match offset {
        None | Some(0) => return CffCharset::IsoAdobe,
        Some(1) | Some(2) => return CffCharset::Unresolved,
        Some(off) => {
            let Some(&format) = cff.get(off) else {
                return CffCharset::Unresolved;
            };
            let mut map = vec![u32::MAX; 65536];
            map[0] = 0;
            let mut record = |sid: usize, gid: usize| {
                if sid < map.len() && map[sid] == u32::MAX {
                    map[sid] = gid as u32;
                }
            };
            let mut pos = off + 1;
            let mut gid = 1usize;
            match format {
                0 => {
                    while gid < num_glyphs {
                        let Some(b) = cff.get(pos..pos + 2) else {
                            return CffCharset::Unresolved;
                        };
                        record(u16::from_be_bytes([b[0], b[1]]) as usize, gid);
                        pos += 2;
                        gid += 1;
                    }
                }
                1 | 2 => {
                    while gid < num_glyphs {
                        let Some(b) = cff.get(pos..pos + 2) else {
                            return CffCharset::Unresolved;
                        };
                        let first = u16::from_be_bytes([b[0], b[1]]) as usize;
                        pos += 2;
                        let left = if format == 1 {
                            let Some(&v) = cff.get(pos) else {
                                return CffCharset::Unresolved;
                            };
                            pos += 1;
                            v as usize
                        } else {
                            let Some(b) = cff.get(pos..pos + 2) else {
                                return CffCharset::Unresolved;
                            };
                            pos += 2;
                            u16::from_be_bytes([b[0], b[1]]) as usize
                        };
                        for k in 0..=left {
                            record(first + k, gid);
                            gid += 1;
                        }
                    }
                }
                _ => return CffCharset::Unresolved,
            }
            CffCharset::SidToGid(map)
        }
    }
}

/// Shared execution state across a charstring call chain, mirroring
/// ttf-parser's single `ArgumentsStack` + stem/width context: a
/// subroutine inherits the caller's operand stack (its call index
/// may be an operand pushed before the call, or left below its own
/// pushes), and hintmask/cntrmask byte counts derive from the
/// cumulative stem count.
struct CffExecState {
    stack: Vec<f64>,
    stems: u32,
    width_seen: bool,
    /// A plain `endchar` (or a completed seac) terminated the
    /// innermost invocation.
    ended: bool,
    /// A seac ran somewhere in this glyph execution (the parser's
    /// context-global flag): after a subroutine returns, the caller
    /// only breaks on `ended` when no seac has run.
    has_seac: bool,
    /// The parser would error here (reserved op, bad subr index,
    /// nesting limit, stack overflow, truncated stream): execution
    /// stops entirely, exactly as `outline()` would fail.
    failed: bool,
}

struct CffExec<'a> {
    cff: &'a [u8],
    charstrings: &'a CffIndex,
    local: Option<&'a CffIndex>,
    global: &'a CffIndex,
    cid: bool,
    charset: CffCharset,
    ops: u64,
    visits: u64,
    exceeded: bool,
    /// CFF2 charstrings: `vsindex`/`blend` replace `endchar`/seac, the
    /// argument-stack cap is 513 (not 48), and stem/mask/width handling
    /// follows ttf-parser's CFF2 interpreter.
    cff2: bool,
    max_stack: usize,
    /// Region scalar *values* (`k` of them) for the current vsindex
    /// selection, evaluated at the default (all-zero) instance
    /// coordinates the parser outlines with; `None` when the store
    /// (or the index) could not be read, which makes any `blend`
    /// fail closed.
    blend_scalars: Option<Vec<f32>>,
    /// Normalized-coordinate count the parser outlines with (the
    /// face's fvar axis count, capped at 64; 0 when no fvar parses):
    /// region scalars evaluate over exactly this many axes.
    coords_len: usize,
    had_vsindex: bool,
    had_blend: bool,
    /// `(data_start, offsets_start, entry_count, regions_start,
    /// axis_count, regions_end)` of the Item Variation Store data
    /// (after its skipped length word), for resolving a vsindex to
    /// its region scalars.
    varstore: Option<(usize, usize, usize, usize, usize, usize)>,
    /// Work charged for region-scalar evaluations: the parser
    /// re-evaluates `update_scalars` on every `blend` (and once per
    /// `vsindex`), each costing regions × axes, up to thousands of
    /// evaluations per outline — charging only the op count left that
    /// recomputation free.
    scalar_work: u64,
}

/// The parser's `u16::try_num_from(f32)` (vsindex/blend operands):
/// truncate toward zero through `i32` (exclusive `(MIN-1, MAX+1)`
/// range), then require the `u16` range. Fractional operands execute
/// at their truncated value in the parser; negative/huge truncations
/// are real failures.
fn cff_trunc_to_u16(raw: f64) -> Option<u16> {
    if !(raw >= i32::MIN as f64 && raw < 2_147_483_648.0) {
        return None;
    }
    u16::try_from(raw.trunc() as i32).ok()
}

fn cff_exec_call(exec: &mut CffExec, is_local: bool, depth: u8, st: &mut CffExecState) {
    exec.visits = exec.visits.saturating_add(1);
    if exec.visits > MAX_CFF_EXPANDED_VISITS {
        exec.exceeded = true;
        return;
    }
    let Some(raw) = st.stack.pop() else {
        // Stack underflow on a call operand: in CFF2 also fail closed
        // (`exceeded`), like blend underflow below.
        if exec.cff2 {
            exec.exceeded = true;
        }
        st.failed = true;
        return;
    };
    if depth >= CFF_STACK_LIMIT {
        st.failed = true;
        return;
    }
    let index = if is_local {
        exec.local
    } else {
        Some(exec.global)
    };
    // Mirror `conv_subroutine_index`: truncate the operand toward
    // zero through `i32`, add the bias in `i32`, then require the
    // unsigned range. A fractional operand therefore executes its
    // truncated subroutine in the parser (and must be counted here);
    // only a truncated index outside the subroutine range is a real
    // failure, which aborts `exceeded` (fail-closed) instead of
    // merely `failed` (which would let the outline run unchecked).
    let mut index_invalid = false;
    let range = index.and_then(|idx| {
        let biased = (|| -> Option<i32> {
            if !(raw >= i32::MIN as f64 && raw < 2_147_483_648.0) {
                return None;
            }
            let bias = cff_subr_bias(idx.count);
            (raw.trunc() as i32).checked_add(bias as i32)
        })();
        match biased {
            Some(b) if b >= 0 => idx.item(exec.cff, b as usize),
            _ => {
                index_invalid = true;
                None
            }
        }
    });
    // A truncated index inside the `i32` range but past the
    // subroutine count is equally out of range (parser
    // `InvalidSubroutineIndex`): fail closed.
    if range.is_none() && index.is_some() {
        index_invalid = true;
    }
    match range {
        Some((s, e)) => {
            let sub = &exec.cff[s..e];
            cff_exec_charstring(exec, sub, depth + 1, st);
        }
        // CID fonts' per-FD local subroutines are not resolved here
        // (documented residual): their calls stay leaf visits. A
        // missing local index in a SID font errors in the parser.
        None if is_local && exec.local.is_none() && exec.cid && !index_invalid => {}
        None if index_invalid => {
            exec.exceeded = true;
            st.failed = true;
        }
        None => st.failed = true,
    }
}

/// Executes one Type2 charstring against the shared state (see
/// [`CffExecState`]), recursing into local/global subroutines and
/// seac base/accent glyphs exactly as the parser interpreter does,
/// counting expanded operators AND number operands/visits against
/// the caps (the work estimators charge `ops` in both counts).
fn cff_exec_charstring(exec: &mut CffExec, cs: &[u8], depth: u8, st: &mut CffExecState) {
    macro_rules! count_op {
        () => {{
            exec.ops = exec.ops.saturating_add(1);
            if exec.ops > MAX_CFF_EXPANDED_OPS {
                exec.exceeded = true;
                return;
            }
        }};
    }
    let mut i = 0usize;
    while i < cs.len() {
        if exec.exceeded || st.failed {
            return;
        }
        let b = cs[i];
        if b == 28 || b >= 32 {
            match cff_number(cs, &mut i) {
                Some(v) => {
                    // Charge number operands exactly like operators:
                    // the parser decodes (and pushes) every one on
                    // every subroutine visit, so an expansion made of
                    // number-heavy subroutines (up to the 48/513-entry
                    // stack per visit) otherwise paid almost nothing
                    // against the ops cap and the estimators' work
                    // (`ops * 4 + …` in both the CFF1 and CFF2 charge
                    // computations) while `outline()` executed it all.
                    count_op!();
                    if st.stack.len() >= exec.max_stack {
                        st.failed = true;
                        return;
                    }
                    st.stack.push(v);
                }
                None => {
                    st.failed = true;
                    return;
                }
            }
            continue;
        }
        match b {
            10 | 29 => {
                count_op!();
                i += 1;
                cff_exec_call(exec, b == 10, depth, st);
                if exec.exceeded || st.failed {
                    return;
                }
                if st.ended && !st.has_seac {
                    // The subr ran `endchar` (and no seac has run
                    // in this glyph): the parser breaks the caller
                    // here too (data after endchar errors).
                    st.ended = false;
                    return;
                }
                st.ended = false;
            }
            11 => {
                count_op!();
                return;
            }
            14 => {
                count_op!();
                if exec.cff2 {
                    // CFF2 reserves `endchar` (14): the parser errors here,
                    // so nothing after it executes (mirrors failure-stop).
                    st.failed = true;
                    return;
                }
                let is_seac = st.stack.len() == 4 || (st.stack.len() == 5 && !st.width_seen);
                if is_seac {
                    let accent = st.stack.pop();
                    let base = st.stack.pop();
                    let (accent, base) = match (accent, base) {
                        (Some(a), Some(b)) => (a, b),
                        _ => {
                            st.failed = true;
                            return;
                        }
                    };
                    st.stack.pop(); // dy
                    st.stack.pop(); // dx
                    if !st.width_seen && !st.stack.is_empty() {
                        st.width_seen = true;
                        st.stack.pop();
                    }
                    if depth >= CFF_STACK_LIMIT {
                        st.failed = true;
                        return;
                    }
                    st.has_seac = true;
                    let gids = (exec.charset.seac_gid(base), exec.charset.seac_gid(accent));
                    let (Some(base_gid), Some(accent_gid)) = gids else {
                        // Real seac failures (truncated code outside the
                        // `u8` range, Expert charset, unmapped SID):
                        // the parser errors here, so abort fail-closed
                        // (`exceeded`) rather than merely `failed`.
                        exec.exceeded = true;
                        st.failed = true;
                        return;
                    };
                    for gid in [base_gid, accent_gid] {
                        exec.visits = exec.visits.saturating_add(1);
                        if exec.visits > MAX_CFF_EXPANDED_VISITS {
                            exec.exceeded = true;
                            return;
                        }
                        match exec.charstrings.item(exec.cff, gid as usize) {
                            Some((s, e)) => {
                                let glyph_cs = &exec.cff[s..e];
                                st.ended = false;
                                cff_exec_charstring(exec, glyph_cs, depth + 1, st);
                                if exec.exceeded || st.failed {
                                    return;
                                }
                            }
                            None => {
                                // Missing seac charstring: parser
                                // `InvalidSeacCode` — fail closed.
                                exec.exceeded = true;
                                st.failed = true;
                                return;
                            }
                        }
                    }
                    st.ended = true;
                    return;
                }
                if st.stack.len() == 1 && !st.width_seen {
                    // Plain endchar pops the width operand (ttf-parser):
                    // leaving it on the shared stack made a following
                    // seac glyph read stack 5 where the parser reads 4,
                    // so nested seac expansions escaped counting.
                    st.width_seen = true;
                    st.stack.pop();
                }
                st.ended = true;
                return;
            }
            1 | 3 | 18 | 23 => {
                // hstem/vstem/hstemhm/vstemhm: an odd stack carries
                // the width first (once).
                count_op!();
                let mut len = st.stack.len();
                // CFF2's stem ops add `stack.len() >> 1` stems with no
                // width-operand adjustment (ttf-parser cff2 stem arm).
                if !exec.cff2 && len % 2 == 1 && !st.width_seen {
                    st.width_seen = true;
                    len -= 1;
                }
                st.stems = st.stems.saturating_add((len / 2) as u32);
                st.stack.clear();
                i += 1;
            }
            19 | 20 => {
                // hintmask/cntrmask: skip ceil(cumulative stems / 8)
                // mask bytes — they are not operators.
                count_op!();
                let mut len = st.stack.len();
                // CFF2 hintmask/cntrmask add `stack.len() >> 1` stems with
                // no width adjustment, like its stem ops.
                if !exec.cff2 && len % 2 == 1 {
                    if !st.width_seen {
                        st.width_seen = true;
                    }
                    len -= 1;
                }
                st.stems = st.stems.saturating_add((len / 2) as u32);
                st.stack.clear();
                i += 1 + ((st.stems as usize + 7) / 8);
                if i > cs.len() {
                    // Mask overrun: the parser's unchecked stream
                    // advance lands past the end and the charstring
                    // loop simply ends — in a subroutine the caller
                    // then continues (and its later calls still count).
                    // End this charstring successfully, not failed.
                    return;
                }
            }
            12 => {
                count_op!();
                if i + 1 >= cs.len() {
                    st.failed = true;
                    return;
                }
                i += 2;
                st.stack.clear();
            }
            15 if exec.cff2 => {
                // vsindex (CFF2 only): select the variation-store index
                // whose region scalars later `blend`s consume. Mirrors
                // ttf-parser: at most once, never after a blend, exactly
                // one operand; an unreadable store/index fails closed
                // (blend counts would otherwise be unbounded guesses).
                count_op!();
                if exec.had_blend || exec.had_vsindex || st.stack.len() != 1 {
                    st.failed = true;
                    return;
                }
                let raw = st.stack.pop().unwrap_or(f64::NAN);
                // Fractional operands truncate toward zero in the
                // parser (`u16::try_num_from`); only a truncated value
                // outside the `u16` range is a real failure, and it
                // aborts fail-closed.
                let Some(vsindex) = cff_trunc_to_u16(raw) else {
                    exec.exceeded = true;
                    st.failed = true;
                    return;
                };
                exec.had_vsindex = true;
                match cff2_varstore_scalars(
                    exec.cff,
                    exec.varstore,
                    vsindex as usize,
                    exec.coords_len,
                ) {
                    Some(scalars) => {
                        // `update_scalars` runs once per vsindex: charge
                        // regions × axes for this evaluation.
                        let axes = exec
                            .varstore
                            .map(|vs| vs.4)
                            .unwrap_or(0)
                            .max(exec.coords_len) as u64;
                        exec.scalar_work = exec
                            .scalar_work
                            .saturating_add((scalars.len() as u64).saturating_mul(axes));
                        exec.blend_scalars = Some(scalars);
                    }
                    None => {
                        exec.exceeded = true;
                        return;
                    }
                }
                st.stack.clear();
                i += 1;
            }
            16 if exec.cff2 => {
                // blend (CFF2 only): `n` base values are adjusted by
                // `n * k` deltas (`k` = current region-scalar count) and
                // stay on the stack: `base[i] += delta[i][j] * scalar[j]`
                // in f32, exactly as ttf-parser applies it (it pops the
                // deltas last-in-first, so each base accumulates its
                // delta group from the last scalar down). Keeping the
                // *modified* bases matters beyond stack shape: a
                // following callsubr/callgsubr pops the modified base
                // as its subroutine index, so leaving bases untouched
                // estimated a benign subroutine while the parser
                // executed the bomb the deltas select.
                count_op!();
                exec.had_blend = true;
                let Some(scalars) = exec.blend_scalars.as_ref() else {
                    exec.exceeded = true;
                    return;
                };
                let k = scalars.len();
                // The parser re-evaluates `update_scalars` on every
                // blend (its scalars are recomputed for the current
                // vsindex, up to thousands of times across subroutine
                // visits in one outline): charge regions × axes per
                // blend occurrence.
                let scalar_cost = (k as u64).saturating_mul(
                    exec.varstore
                        .map(|vs| vs.4)
                        .unwrap_or(0)
                        .max(exec.coords_len) as u64,
                );
                let Some(raw) = st.stack.pop() else {
                    // Empty-stack blend: ttf-parser pops an empty
                    // ArgumentsStack here (length underflow panic in
                    // `outline()`), so this must fail closed as
                    // `exceeded` (skip the glyph), not merely `failed`.
                    exec.exceeded = true;
                    st.failed = true;
                    return;
                };
                let Some(blend_n) = cff_trunc_to_u16(raw) else {
                    exec.exceeded = true;
                    st.failed = true;
                    return;
                };
                let n = blend_n as usize;
                let Some(blend_len) = n.checked_mul(k + 1) else {
                    exec.exceeded = true;
                    return;
                };
                if st.stack.len() < blend_len {
                    // Short-stack blend is the same underflow class:
                    // fail closed so `outline()` never runs it.
                    exec.exceeded = true;
                    st.failed = true;
                    return;
                }
                let top = st.stack.len() - blend_len;
                for base_i in 0..n {
                    let mut base = st.stack[top + base_i] as f32;
                    for j in (0..k).rev() {
                        let delta = st.stack[top + n + base_i * k + j] as f32;
                        base += delta * scalars[j];
                    }
                    st.stack[top + base_i] = f64::from(base);
                }
                exec.scalar_work = exec.scalar_work.saturating_add(scalar_cost);
                st.stack.truncate(top + n);
                i += 1;
            }
            0 | 2 | 9 | 13 | 15 | 16 | 17 => {
                count_op!();
                st.failed = true;
                return;
            }
            _ => {
                count_op!();
                // Width-carrying movetos (rmoveto/vmoveto/hmoveto
                // with one extra operand) mark the width seen.
                let width_arity = match b {
                    21 => 3,
                    4 | 22 => 2,
                    _ => 0,
                };
                if width_arity > 0 && st.stack.len() == width_arity && !st.width_seen {
                    st.width_seen = true;
                }
                st.stack.clear();
                i += 1;
            }
        }
    }
}

/// Parses the head of a CFF2 Item Variation Store at `offset` (past its
/// skipped `length` word): `(data_start, offsets_start, count,
/// regions_start, axis_count, regions_end)` where the per-index
/// subtable offsets are `u32`s at `offsets_start`, relative to
/// `data_start` (ttf-parser reads the store's `tail()` that way), and
/// the region list (`axisCount`, `regionCount`, then that many
/// 6-byte axis records per region) sits at `regions_start`.
/// `None` when the format is not 1, the offset array runs past the
/// buffer, or the region list does not fit — the parser's store
/// parse fails the whole CFF2 table in every one of those shapes.
fn cff2_varstore(cff: &[u8], offset: usize) -> Option<(usize, usize, usize, usize, usize, usize)> {
    let pos = offset.checked_add(2)?;
    if sfnt_be_u16(cff, pos)? != 1 {
        return None;
    }
    let region_list_offset = sfnt_be_u32(cff, pos.checked_add(2)?)? as usize;
    let count = sfnt_be_u16(cff, pos.checked_add(6)?)? as usize;
    let offsets_start = pos.checked_add(8)?;
    let offsets_end = offsets_start.checked_add(count.checked_mul(4)?)?;
    if offsets_end > cff.len() {
        return None;
    }
    let regions_start = pos.checked_add(region_list_offset)?;
    let axis_count = sfnt_be_u16(cff, regions_start)? as usize;
    let region_count = sfnt_be_u16(cff, regions_start.checked_add(2)?)? as usize;
    let regions_end = regions_start
        .checked_add(4)?
        .checked_add(region_count.checked_mul(axis_count)?.checked_mul(6)?)?;
    if regions_end > cff.len() {
        return None;
    }
    Some((
        pos,
        offsets_start,
        count,
        regions_start,
        axis_count,
        regions_end,
    ))
}

/// One region's scalar at the all-zero instance coordinates
/// (ttf-parser `evaluate_region` over `coords_len` zero coordinates;
/// a record index past the region list reads as scalar 0 there).
fn cff2_region_scalar_zero(
    cff: &[u8],
    regions_start: usize,
    axis_count: usize,
    regions_end: usize,
    region_index: usize,
    coords_len: usize,
) -> f32 {
    let mut scalar = 1.0f32;
    for i in 0..coords_len {
        // Mirror ttf-parser's `evaluate_region`, which computes the
        // record index in `u16` (wrapping in release): an out-of-range
        // region index wraps onto an early record (e.g. peak-0, scalar 1)
        // instead of reading past the region list as usize math would.
        let record = (region_index as u16)
            .wrapping_mul(axis_count as u16)
            .wrapping_add(i as u16) as usize;
        let Some(at) = record
            .checked_mul(6)
            .and_then(|o| regions_start.checked_add(4)?.checked_add(o))
            .filter(|&at| at.checked_add(6).is_some_and(|e| e <= regions_end))
        else {
            return 0.0;
        };
        let (Some(start), Some(peak), Some(end)) = (
            sfnt_be_u16(cff, at).map(|v| v as i16),
            sfnt_be_u16(cff, at + 2).map(|v| v as i16),
            sfnt_be_u16(cff, at + 4).map(|v| v as i16),
        ) else {
            return 0.0;
        };
        // `RegionAxisCoordinatesRecord::evaluate_axis(0)`.
        let factor = if start > peak || peak > end {
            1.0
        } else if start < 0 && end > 0 && peak != 0 {
            1.0
        } else if peak == 0 {
            1.0
        } else if 0 <= start || end <= 0 {
            0.0
        } else if 0 < peak {
            f32::from(0 - start) / f32::from(peak - start)
        } else {
            f32::from(end - 0) / f32::from(end - peak)
        };
        if factor == 0.0 {
            return 0.0;
        }
        scalar *= factor;
    }
    scalar
}

/// Region-scalar *values* of variation-store index `ivs`, evaluated
/// at the default instance coordinates: its subtable skips the
/// item/word-delta counts, then reads the region-index count
/// (ttf-parser `region_indices` + `evaluate_region`). `None` for an
/// unreadable store/index or more than the parser's 64-scalar cap
/// allows (its `update_scalars` fails the outline there).
fn cff2_varstore_scalars(
    cff: &[u8],
    varstore: Option<(usize, usize, usize, usize, usize, usize)>,
    ivs: usize,
    coords_len: usize,
) -> Option<Vec<f32>> {
    let (data_start, offsets_start, count, regions_start, axis_count, regions_end) = varstore?;
    if ivs >= count {
        return None;
    }
    let off = sfnt_be_u32(cff, offsets_start.checked_add(ivs.checked_mul(4)?)?)? as usize;
    let sub = data_start.checked_add(off)?;
    let k = sfnt_be_u16(cff, sub.checked_add(4)?)? as usize;
    if k > 64 {
        return None;
    }
    let indices_end = sub.checked_add(6)?.checked_add(k.checked_mul(2)?)?;
    if indices_end > cff.len() {
        return None;
    }
    let mut scalars = Vec::with_capacity(k);
    for j in 0..k {
        let idx = sfnt_be_u16(cff, sub.checked_add(6)?.checked_add(j.checked_mul(2)?)?)? as usize;
        scalars.push(cff2_region_scalar_zero(
            cff,
            regions_start,
            axis_count,
            regions_end,
            idx,
            coords_len,
        ));
    }
    Some(scalars)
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
/// subroutine calls and seac base/accent recursion, depth-capped at
/// ttf-parser's nesting limit of 10, executed against the shared
/// argument stack/stem state) exceeds the expanded-ops/visits bound
/// or carries an oversized charstring — checked before `outline()`
/// executes the charstring interpreter, whose subroutine DAG expands
/// exponentially from a tiny table otherwise. CID fonts' per-FD
/// local subroutines are not resolved here (their calls count as
/// leaf visits; the glyph charstring length cap and global
/// subroutines still bound them). Returns the verdict plus a work
/// estimate (expanded ops/visits) for the caller's raster budget.
#[cfg(test)]
fn cff_expansion_exceeds_cap(cff: &[u8], glyph_id: u32) -> bool {
    cff_expansion_exceeds_cap_charged(cff, glyph_id).0
}

#[cfg(test)]
fn cff_expansion_exceeds_cap_charged(cff: &[u8], glyph_id: u32) -> (bool, u64) {
    // Raw CFF bytes carry no fvar: the parser outlines with zero
    // coordinates, so every region scalar evaluates to 1.
    cff_expansion_exceeds_cap_charged_memo(cff, glyph_id, &mut CffIndexMemo::disabled(), 0)
}

/// Charge for a CFF2 glyph whose container/execution could not be fully
/// parsed and bounded: fail closed (refuse the outline) rather than fail
/// open into an unbounded `outline()` expansion.
const CFF2_UNBOUNDED_WORK: u64 = 1_000_000;

fn cff_expansion_exceeds_cap_charged_memo(
    cff: &[u8],
    glyph_id: u32,
    memo: &mut CffIndexMemo,
    coords_len: usize,
) -> (bool, u64) {
    // A CFF2 table (major version 2) has a different container entirely:
    // a raw Top DICT of header-declared length, u32-count INDEXes, an
    // FDArray whose Font DICTs carry the Private DICTs, and
    // vsindex/blend charstring operators. The CFF1 walk below reads all
    // of that through CFF1 shapes and fails open (no glyph found, no
    // charge), so dispatch on the major version.
    if cff.first() == Some(&2) {
        return cff2_expansion_exceeds_cap_charged(cff, glyph_id, memo, coords_len);
    }
    const MAX_CFF_CHARSTRING_BYTES: usize = 64 * 1024;
    // Header size: values below the 4-byte fixed header are treated
    // as 4 (ttf-parser only advances past 4), clamped to the buffer.
    let Some(&hdr_raw) = cff.get(2) else {
        return (false, 0);
    };
    let hdr_size = (hdr_raw as usize).max(4).min(cff.len());
    // INDEX parses are memoised per rasterize call and their scanned
    // entries charged on a miss (see `CffIndexMemo`): the early exits
    // below return the charge accumulated so far instead of 0.
    let mut index_charge = 0u64;
    let fail_open = |index_charge: u64| (false, index_charge);
    let (name_idx, chg) = memo.index(cff, hdr_size, false);
    index_charge = index_charge.saturating_add(chg);
    let Some(name_idx) = name_idx else {
        return fail_open(index_charge);
    };
    let Some(after_name) = name_idx.after else {
        return fail_open(index_charge);
    };
    let (top_idx, chg) = memo.index(cff, after_name, false);
    index_charge = index_charge.saturating_add(chg);
    let Some(top_idx) = top_idx else {
        return fail_open(index_charge);
    };
    let Some(after_top) = top_idx.after else {
        return fail_open(index_charge);
    };
    let (strings_idx, chg) = memo.index(cff, after_top, false);
    index_charge = index_charge.saturating_add(chg);
    let Some(strings_idx) = strings_idx else {
        return fail_open(index_charge);
    };
    let Some(after_strings) = strings_idx.after else {
        return fail_open(index_charge);
    };
    let (global_idx, chg) = memo.index(cff, after_strings, false);
    index_charge = index_charge.saturating_add(chg);
    let Some(global_idx) = global_idx else {
        return fail_open(index_charge);
    };
    let Some((td_s, td_e)) = top_idx.item(cff, 0) else {
        return fail_open(index_charge);
    };
    let Some((charstrings_off, private, cid, charset_off)) = cff_top_dict(&cff[td_s..td_e]) else {
        return fail_open(index_charge);
    };
    // The Top DICT scan itself is work (rescanned per glyph id on a
    // memo miss): charge its bytes like the INDEX scans.
    index_charge = index_charge.saturating_add((td_e - td_s) as u64);
    let Some(charstrings_off) = charstrings_off else {
        return fail_open(index_charge);
    };
    let (charstrings_idx, chg) = memo.index(cff, charstrings_off, false);
    index_charge = index_charge.saturating_add(chg);
    let Some(charstrings_idx) = charstrings_idx else {
        return fail_open(index_charge);
    };
    let Some((cs_s, cs_e)) = charstrings_idx.item(cff, glyph_id as usize) else {
        return fail_open(index_charge);
    };
    let glyph_cs = &cff[cs_s..cs_e];
    if glyph_cs.len() > MAX_CFF_CHARSTRING_BYTES {
        return (true, glyph_cs.len() as u64 + index_charge);
    }
    // Local subroutines (non-CID only; see the doc comment): the
    // INDEX itself, resolved lazily per call during execution —
    // only subroutines actually reached are ever touched.
    let local_idx: Option<Rc<CffIndex>> = if cid {
        None
    } else {
        let parsed = private.and_then(|(size, off)| {
            let dict = cff.get(off..off.checked_add(size)?)?;
            let sub_off = cff_private_subrs(dict)?;
            Some(off.checked_add(sub_off)?)
        });
        match parsed {
            Some(start) => {
                let (idx, chg) = memo.index(cff, start, false);
                index_charge = index_charge.saturating_add(chg);
                idx
            }
            None => None,
        }
    };
    if let Some((priv_size, _)) = private {
        index_charge = index_charge.saturating_add(priv_size as u64);
    }
    let charset = cff_charset(cff, charset_off, charstrings_idx.count);
    // A custom charset scan walks (and allocates) per glyph id too.
    let charset_charge = if matches!(charset, CffCharset::SidToGid(_)) {
        charstrings_idx.count as u64 * CFF_INDEX_WORK_PER_ENTRY
    } else {
        0
    };
    let mut exec = CffExec {
        cff,
        charstrings: &charstrings_idx,
        local: local_idx.as_deref(),
        global: &global_idx,
        cid,
        charset,
        ops: 0,
        visits: 0,
        exceeded: false,
        cff2: false,
        max_stack: MAX_CFF_STACK,
        blend_scalars: None,
        coords_len: 0,
        had_vsindex: false,
        had_blend: false,
        varstore: None,
        scalar_work: 0,
    };
    let mut state = CffExecState {
        stack: Vec::new(),
        stems: 0,
        width_seen: false,
        ended: false,
        has_seac: false,
        failed: false,
    };
    cff_exec_charstring(&mut exec, glyph_cs, 0, &mut state);
    let work = exec
        .ops
        .saturating_mul(4)
        .saturating_add(exec.visits.saturating_mul(16))
        .saturating_add(64)
        .saturating_add(index_charge)
        .saturating_add(charset_charge);
    (exec.exceeded, work)
}

/// CFF2 expansion precheck, mirroring ttf-parser's `cff2::Table::parse`
/// container walk: 5-byte-minimum header (`major, minor, headerSize,
/// topDictLength: u16`), the raw Top DICT next, then the Global Subr
/// INDEX (u32 counts throughout), the CharStrings INDEX at the Top
/// DICT's op-17 offset, and the local subroutines from the first FDArray
/// Font DICT whose Private DICT names a Subrs INDEX — exactly the index
/// the parser outlines `callsubr`s against. Any structural failure the
/// parser would also fail on — and any failure to *locate* the glyph or
/// its subroutine indexes — returns exceeded (fail closed): a CFF2
/// glyph is only ever allowed through when its container parsed fully
/// and its charstring execution stayed inside the expanded-op/visit caps.
fn cff2_expansion_exceeds_cap_charged(
    cff: &[u8],
    glyph_id: u32,
    memo: &mut CffIndexMemo,
    coords_len: usize,
) -> (bool, u64) {
    const MAX_CFF_CHARSTRING_BYTES: usize = 64 * 1024;
    /// FDArray entries examined for a usable Private/Subrs before
    /// failing closed (real CID fonts declare a handful).
    const MAX_FD_SCAN: usize = 4096;
    let fail_closed = |charge: u64| (true, CFF2_UNBOUNDED_WORK.saturating_add(charge));
    if cff.first() != Some(&2) {
        return fail_closed(0);
    }
    let Some(&hdr_raw) = cff.get(2) else {
        return fail_closed(0);
    };
    let Some(top_len) = sfnt_be_u16(cff, 3).map(|v| v as usize) else {
        return fail_closed(0);
    };
    // The parser reads 5 header bytes, then skips to `headerSize` when
    // that is larger (never backwards).
    let top_start = (hdr_raw as usize).max(5);
    let Some(top_end) = top_start.checked_add(top_len) else {
        return fail_closed(0);
    };
    let Some(top_data) = cff.get(top_start..top_end) else {
        return fail_closed(0);
    };
    // Charge the Top DICT scan (rescanned per glyph id on a memo miss).
    let top_dict_charge = top_len as u64;
    let Some((charstrings_off, fdarray_off, varstore_off)) = cff2_top_dict(top_data) else {
        return fail_closed(top_dict_charge);
    };
    let mut index_charge = top_dict_charge;
    let (global_idx, chg) = memo.index(cff, top_end, true);
    index_charge = index_charge.saturating_add(chg);
    let Some(global_idx) = global_idx else {
        return fail_closed(index_charge);
    };
    let (charstrings_idx, chg) = memo.index(cff, charstrings_off, true);
    index_charge = index_charge.saturating_add(chg);
    let Some(charstrings_idx) = charstrings_idx else {
        return fail_closed(index_charge);
    };
    let Some((cs_s, cs_e)) = charstrings_idx.item(cff, glyph_id as usize) else {
        return fail_closed(index_charge);
    };
    let glyph_cs = &cff[cs_s..cs_e];
    if glyph_cs.len() > MAX_CFF_CHARSTRING_BYTES {
        return (true, glyph_cs.len() as u64 + index_charge);
    }
    // Variation store: a malformed header fails the parser's whole table
    // parse, so fail closed here too; otherwise `blend` resolves its
    // scalar count from it (unknown counts fail closed at the blend).
    let varstore = match varstore_off {
        Some(off) => match cff2_varstore(cff, off) {
            Some(vs) => Some(vs),
            None => return fail_closed(index_charge),
        },
        None => None,
    };
    // Local subroutines from the FDArray (ttf-parser uses the first FD
    // with a parseable Private `Subrs` offset, for every glyph).
    let mut local_idx: Option<Rc<CffIndex>> = None;
    if let Some(fd_off) = fdarray_off {
        let (fd_idx, chg) = memo.index(cff, fd_off, true);
        index_charge = index_charge.saturating_add(chg);
        let Some(fd_idx) = fd_idx else {
            return fail_closed(index_charge);
        };
        for fd_i in 0..fd_idx.count.min(MAX_FD_SCAN) {
            let Some((fs, fe)) = fd_idx.item(cff, fd_i) else {
                break;
            };
            index_charge = index_charge
                .saturating_add((fe - fs) as u64)
                .saturating_add(1);
            let Some((priv_size, priv_off)) = cff2_font_dict_private(&cff[fs..fe]) else {
                continue;
            };
            let Some(priv_end) = priv_off.checked_add(priv_size) else {
                return fail_closed(index_charge);
            };
            let Some(priv_data) = cff.get(priv_off..priv_end) else {
                return fail_closed(index_charge);
            };
            index_charge = index_charge.saturating_add(priv_size as u64);
            let Some(sub_off) = cff2_private_subrs(priv_data) else {
                continue;
            };
            let Some(local_start) = priv_off.checked_add(sub_off) else {
                return fail_closed(index_charge);
            };
            if local_start > cff.len() {
                return fail_closed(index_charge);
            }
            let (idx, chg) = memo.index(cff, local_start, true);
            index_charge = index_charge.saturating_add(chg);
            let Some(idx) = idx else {
                return fail_closed(index_charge);
            };
            local_idx = Some(idx);
            break;
        }
        if fd_idx.count > MAX_FD_SCAN && local_idx.is_none() {
            return fail_closed(index_charge);
        }
    }
    let blend_scalars = varstore.and_then(|vs| cff2_varstore_scalars(cff, Some(vs), 0, coords_len));
    // Charge the index-0 scalar evaluation itself (regions × axes):
    // computing it here was previously free, and the parser
    // re-evaluates `update_scalars(0)` per blend occurrence (charged
    // per occurrence in the exec via `scalar_work`).
    if let Some(scalars) = &blend_scalars {
        let axes = varstore.map(|vs| vs.4).unwrap_or(0).max(coords_len) as u64;
        index_charge = index_charge.saturating_add((scalars.len() as u64).saturating_mul(axes));
    }
    let mut exec = CffExec {
        cff,
        charstrings: &charstrings_idx,
        local: local_idx.as_deref(),
        global: &global_idx,
        // No per-FD local index resolved: the parser errors on the call,
        // so treating it as a leaf visit never undercounts an expansion
        // the parser would actually run.
        cid: true,
        charset: CffCharset::Unresolved,
        ops: 0,
        visits: 0,
        exceeded: false,
        cff2: true,
        max_stack: 513,
        blend_scalars,
        coords_len,
        had_vsindex: false,
        had_blend: false,
        varstore,
        scalar_work: 0,
    };
    let mut state = CffExecState {
        stack: Vec::new(),
        stems: 0,
        width_seen: false,
        ended: false,
        has_seac: false,
        failed: false,
    };
    cff_exec_charstring(&mut exec, glyph_cs, 0, &mut state);
    let work = exec
        .ops
        .saturating_mul(4)
        .saturating_add(exec.visits.saturating_mul(16))
        .saturating_add(64)
        .saturating_add(index_charge)
        .saturating_add(exec.scalar_work);
    (exec.exceeded, work)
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
    face_index: usize,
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
    // The verdict is memoised per (font, glyph) in the cache (bounded)
    // — the raw-table walk is scale/position-independent, so repeats
    // at advancing pen positions do not re-scan — and on a memo miss
    // the scan's work is charged to the budget *before* `outline()`
    // runs (the budget previously drained only after the outline).
    let verdict_key = (key.0, glyph.id.0 as u32);
    let exceeds = match cache.expansion_cache.get(&verdict_key) {
        Some(&(v, work)) => {
            // Charged per `outline()` execution (this outline-cache
            // miss re-executes the outline/charstring interpreter):
            // the flat parse charge alone (~64) let a 65k-op
            // no-curve glyph run ~1e10 ops over a long advancing
            // string before the 64M budget drained.
            *budget = budget.saturating_sub(work.max(1));
            v
        }
        None => {
            let (exceeds, work) = glyph_expansion_exceeds_cap_charged_memo(
                font.font_data(),
                glyph.id.0 as u32,
                &mut cache.cff_index_memo,
            );
            *budget = budget.saturating_sub(work.max(1));
            if cache.expansion_cache.len() < 8192 {
                cache.expansion_cache.insert(verdict_key, (exceeds, work));
            }
            exceeds
        }
    };
    if exceeds {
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
    // Scale factor cached per (font, scale) for this cache: computed
    // from the unscaled height ONCE (no per-miss `as_scaled`), with
    // the height's mvar work estimated from the raw tables and
    // charged to the budget on that first computation only. Over the
    // mvar budget the raw `hhea` height stands in (the same gate as
    // `text_px_scale`), never an unbounded delta evaluation.
    let scale_factor = {
        let sf_key = (key.0, glyph.scale.x.to_bits(), glyph.scale.y.to_bits());
        match cache.scale_factors.get(&sf_key) {
            Some(&f) => f,
            None => {
                let data = font.font_data();
                let works = mvar_tag_works_at(data, face_index);
                let work = works[0].saturating_add(works[1]);
                *budget = budget.saturating_sub(work);
                let height = if work > MAX_MVAR_WORK {
                    raw_hhea_height_at(data, face_index).unwrap_or(0.0)
                } else {
                    font.height_unscaled()
                };
                let factor = if height.is_finite() && height > 0.0 {
                    ab_glyph::PxScaleFactor {
                        horizontal: glyph.scale.x / height,
                        vertical: glyph.scale.y / height,
                    }
                } else {
                    ab_glyph::PxScaleFactor {
                        horizontal: 0.0,
                        vertical: 0.0,
                    }
                };
                cache.scale_factors.entry(sf_key).or_insert(factor);
                factor
            }
        }
    };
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

/// Face index of a fallback `FontRef` within its collection: the
/// static faces slice holds the faces in `try_from_slice_and_index`
/// order (sequential from 0, stopping at the first failure), so the
/// slice position is the RAW collection index — but `font_face_bases`
/// enumerates DEDUPED base offsets (a `.ttc` listing the same face
/// offset twice contributes it once), so the slice position must be
/// mapped through the raw offset table to the deduped base index the
/// `*_at` metric helpers enumerate, or a duplicated face read past
/// the bases list (or landed on the wrong face). `ab_glyph` exposes
/// no index accessor; pointer identity against the shared static
/// slices is the threading available. Unknown faces (not from the
/// fallback statics) read as face 0.
fn fallback_face_index(fb: &FontRef<'static>) -> usize {
    for i in 0..CJK_FALLBACK_FONTS.len() {
        for (pos, face) in cjk_fallback_fonts(i).iter().enumerate() {
            if std::ptr::eq(face, fb) {
                let data = face.font_data();
                if data.get(..4) == Some(b"ttcf".as_slice()) {
                    // Raw offset-table entry for this slice position,
                    // mapped to its first occurrence in the deduped
                    // bases `font_face_bases` returns.
                    if let Some(raw_off) = sfnt_be_u32(data, 12 + 4 * pos).map(|o| o as usize) {
                        if let Some(deduped) =
                            font_face_bases(data).iter().position(|&b| b == raw_off)
                        {
                            return deduped;
                        }
                    }
                }
                return pos;
            }
        }
    }
    0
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
            let set = m.get_or_insert_with(Default::default);
            // Cap the global missing set: a crafted stream of distinct
            // fallback-less chars (CJK ranges are ~100k codepoints)
            // otherwise grows it without bound for the process
            // lifetime. Clearing at the cap only loses the memo (those
            // chars re-scan their fallback fonts on next use).
            const MAX_MISSING_FALLBACK_CHARS: usize = 65536;
            if set.len() >= MAX_MISSING_FALLBACK_CHARS {
                set.clear();
            }
            set.insert(c);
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

    /// Retained bytes across all entries (CPU side of the aggregate
    /// scene text budget in the renderer).
    pub fn total_bytes(&self) -> u64 {
        self.total_bytes as u64
    }

    /// Whether `key` is already retained (switching back to it needs
    /// no new CPU charge, only the GPU re-upload).
    pub fn contains(&self, key: &TextKey) -> bool {
        self.entries.iter().any(|(k, _)| k == key)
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

    #[test]
    fn round19_center_alignment_clamps_pad_by_horizontal_slack() {
        // Narrow, tall box: the vertical-derived pad (82) exceeds half
        // the box width, so avail_w was 0 and centred text sat at
        // pad - width/2, far outside the box. Center now applies the
        // same slack clamp as Left/Right.
        let l = layout_text(
            &Fixed,
            "a",
            (30.0, 1000.0),
            &style(HAlign::Center, VAlign::Center, 82.0),
        );
        assert_eq!(l[0].x, 10.0);
        // Wider than the box: centred overflow is symmetric.
        let l = layout_text(
            &Fixed,
            "abcd",
            (30.0, 1000.0),
            &style(HAlign::Center, VAlign::Center, 82.0),
        );
        assert_eq!(l[0].x, -5.0);
    }

    #[test]
    fn round19_charset_operator_requires_exactly_one_operand() {
        let enc = |v: i16| vec![28u8, (v >> 8) as u8, (v & 0xff) as u8];
        // Two operands before op 15: ttf-parser's parse_offset fails
        // and the default ISOAdobe charset stays — taking the last
        // operand resolved seac through a charset never in effect.
        let mut dict = Vec::new();
        dict.extend(enc(7));
        dict.extend(enc(9));
        dict.push(15);
        assert_eq!(cff_top_dict(&dict), Some((None, None, false, None)));
        let mut dict = Vec::new();
        dict.extend(enc(9));
        dict.push(15);
        assert_eq!(cff_top_dict(&dict), Some((None, None, false, Some(9))));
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
        let first = cached_outline_glyph(&font, glyph.clone(), &mut cache, &mut budget, 0);
        assert!(first.is_some());
        let after_first = budget;
        assert!(after_first < 1_000_000, "parse must drain the budget");
        // Cache hit: no further parse charge.
        let second = cached_outline_glyph(&font, glyph, &mut cache, &mut budget, 0);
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

    /// Minimal CFF builder for the round-18 pre-check tests: fixed
    /// header, empty Name/String indexes, one Top DICT (CharStrings
    /// + Private via longint operands), the given Global Subr INDEX
    /// (raw offsets overridable for malformed-entry cases), a
    /// CharStrings INDEX, then the Private DICT + local Subrs INDEX.
    fn cff_enc29(v: i32) -> Vec<u8> {
        let mut out = vec![29u8];
        out.extend(v.to_be_bytes());
        out
    }

    fn cff_index_encode_raw(items: &[Vec<u8>], raw: Option<Vec<usize>>) -> Vec<u8> {
        if items.is_empty() && raw.is_none() {
            return vec![0, 0];
        }
        let offsets = raw.unwrap_or_else(|| {
            let mut v = vec![1usize];
            let mut cur = 1usize;
            for it in items {
                cur += it.len();
                v.push(cur);
            }
            v
        });
        let count = offsets.len() - 1;
        let max_off = offsets.iter().copied().max().unwrap_or(0);
        let off_size = if max_off < 256 {
            1
        } else if max_off < 65536 {
            2
        } else {
            3
        };
        let mut out = Vec::new();
        out.extend((count as u16).to_be_bytes());
        out.push(off_size as u8);
        for off in &offsets {
            let bytes = off.to_be_bytes();
            out.extend(&bytes[8 - off_size..]);
        }
        for it in items {
            out.extend(it.iter().copied());
        }
        out
    }

    fn cff_build(
        glyphs: &[Vec<u8>],
        globals: &[Vec<u8>],
        global_raw: Option<Vec<usize>>,
        private_subrs: Option<&[Vec<u8>]>,
    ) -> Vec<u8> {
        let global_idx = cff_index_encode_raw(globals, global_raw);
        let cs_idx = cff_index_encode_raw(glyphs, None);
        // Top DICT: [cs_off longint] 17 [priv_size] [priv_off] 18 —
        // fixed-length encodings, so layout lengths are stable.
        let topdict_len = 5 + 1 + 5 + 5 + 1;
        let top_idx_len = 2 + 1 + 2 + topdict_len;
        let cs_off = 4 + 2 + top_idx_len + 2 + global_idx.len();
        let priv_off = cs_off + cs_idx.len();
        let priv_size = if private_subrs.is_some() { 4 } else { 0 };
        let mut topdict = Vec::new();
        topdict.extend(cff_enc29(cs_off as i32));
        topdict.push(17);
        topdict.extend(cff_enc29(priv_size));
        topdict.extend(cff_enc29(priv_off as i32));
        topdict.push(18);
        assert_eq!(topdict.len(), topdict_len);
        let mut privdict = Vec::new();
        if private_subrs.is_some() {
            privdict.extend([28, 0, 4]); // Subrs at +4 (right after)
            privdict.push(19);
        }
        let mut out = vec![1u8, 0, 4, 0];
        out.extend([0, 0]); // Name INDEX (empty)
        out.extend(cff_index_encode_raw(&[topdict], None));
        out.extend([0, 0]); // String INDEX (empty)
        out.extend(global_idx);
        out.extend(cs_idx);
        out.extend(privdict);
        if let Some(subrs) = private_subrs {
            out.extend(cff_index_encode_raw(subrs, None));
        }
        out
    }

    /// `n` rmoveto operators (2 operands each), then endchar.
    fn cff_bomb_ops(n: usize) -> Vec<u8> {
        let mut out = Vec::with_capacity(n * 3 + 1);
        for _ in 0..n {
            out.extend([139, 139, 21]);
        }
        out.push(14);
        out
    }

    #[test]
    fn round18_cff_dict_numbers_nonfatal_and_unknown_ops() {
        let enc28 = |v: i16| vec![28u8, (v >> 8) as u8, (v & 0xff) as u8];
        let enc_real = |s: &str| -> Vec<u8> {
            let mut out = vec![30u8];
            let mut nibbles: Vec<u8> = Vec::new();
            for ch in s.chars() {
                nibbles.push(match ch {
                    '0'..='9' => ch as u8 - b'0',
                    '.' => 10,
                    'E' => 11,
                    '-' => 14,
                    _ => panic!("bad real char {ch}"),
                });
            }
            nibbles.push(15);
            for pair in nibbles.chunks(2) {
                out.push((pair[0] << 4) | pair.get(1).copied().unwrap_or(15));
            }
            out
        };
        // Real + longint operands, ROS-less, charset via longint.
        let mut dict = Vec::new();
        dict.extend(enc_real("0.001"));
        dict.extend([12, 7]); // FontMatrix (operands discarded)
        dict.extend(cff_enc29(4242));
        dict.push(17); // CharStrings
        dict.extend(cff_enc29(100));
        dict.extend(cff_enc29(200));
        dict.push(18); // Private
        dict.extend(cff_enc29(7));
        dict.push(15); // charset
        assert_eq!(
            cff_top_dict(&dict),
            Some((Some(4242), Some((100, 200)), false, Some(7)))
        );
        // Truncated longint at the end: earlier offsets survive.
        let mut dict = Vec::new();
        dict.extend(enc28(55));
        dict.push(17);
        dict.extend([29, 0, 0]);
        assert_eq!(cff_top_dict(&dict), Some((Some(55), None, false, None)));
        // Reserved operators 31/255 clear operands like any operator.
        let mut dict = Vec::new();
        dict.extend(enc28(66));
        dict.push(255);
        dict.extend(enc28(77));
        dict.push(17);
        dict.extend(enc28(88));
        dict.push(31);
        dict.extend(enc28(99));
        dict.push(17);
        assert_eq!(cff_top_dict(&dict), Some((Some(99), None, false, None)));
        // Private Subrs offset via longint.
        let mut priv_dict = Vec::new();
        priv_dict.extend(enc_real("-12.5"));
        priv_dict.extend([12, 9]);
        priv_dict.extend(cff_enc29(4096));
        priv_dict.push(19);
        assert_eq!(cff_private_subrs(&priv_dict), Some(4096));
    }

    #[test]
    fn round18_cff_hintmask_shared_stack_and_seac() {
        // hintmask: after 8 hstem pairs the mask is 1 byte; the
        // 0xFF mask byte must be skipped, not tokenized, so the
        // 4100 local calls after it surface (visit cap).
        let mut glyph = vec![139u8; 16];
        glyph.push(1); // hstem x8
        glyph.push(19); // hintmask
        glyph.push(0xff); // 1 mask byte
        for _ in 0..4100 {
            glyph.extend([32, 10]); // push -107 (local 0), callsubr
        }
        glyph.push(14);
        let cff = cff_build(&[glyph], &[], None, Some(&[vec![11]]));
        assert!(cff_expansion_exceeds_cap(&cff, 0));

        // Shared stack: glyph pushes B's index below A's; A calls B
        // with the inherited operand. B is the ops bomb.
        let glyph = vec![33, 32, 10, 14]; // push -106, push -107, callsubr, endchar
        let subr_a = vec![10, 11]; // callsubr (inherited idx), return
        let subr_b = cff_bomb_ops(70_000);
        let cff = cff_build(&[glyph], &[], None, Some(&[subr_a, subr_b]));
        assert!(cff_expansion_exceeds_cap(&cff, 0));

        // seac: endchar with 4 operands executes base (gid 2) and
        // accent (gid 3) glyphs; both bombs blow the ops cap.
        let root = vec![139, 139, 172, 173, 14]; // dx, dy, base=33, accent=34
        let cff = cff_build(
            &[root, vec![14], cff_bomb_ops(40_000), cff_bomb_ops(40_000)],
            &[],
            None,
            None,
        );
        assert!(cff_expansion_exceeds_cap(&cff, 0));
        assert!(!cff_expansion_exceeds_cap(&cff, 1));

        // Seac inside a subroutine: the parser's global has_seac
        // lets the caller continue after the subr returns, so the
        // caller's own bomb ops after the call still count.
        let mut glyph = vec![32, 10]; // push -107 (local 0), callsubr
        glyph.extend(cff_bomb_ops(70_000));
        let subr_seac = vec![139, 139, 172, 173, 14];
        let cff = cff_build(
            &[glyph, vec![14], vec![14], vec![14]],
            &[],
            None,
            Some(&[subr_seac]),
        );
        assert!(cff_expansion_exceeds_cap(&cff, 0));
    }

    #[test]
    fn round23_cff_fractional_operands_truncate_like_parser() {
        let enc_fixed = |v: f64| -> Vec<u8> {
            let mut out = vec![255u8];
            out.extend(((v * 65536.0) as i32).to_be_bytes());
            out
        };
        // Subroutine index -106.5 truncates to -106 (+107 bias = 1):
        // the parser executes bomb subr 1, so the estimator must too.
        let mut glyph = enc_fixed(-106.5);
        glyph.extend([10, 14]);
        let cff = cff_build(&[glyph], &[], None, Some(&[vec![11], cff_bomb_ops(70_000)]));
        assert!(cff_expansion_exceeds_cap(&cff, 0));
        // Truncated index out of range (-500 + 107 < 0): fail-closed.
        let mut glyph = enc_fixed(-500.0);
        glyph.extend([10, 14]);
        let cff = cff_build(&[glyph], &[], None, Some(&[vec![11]]));
        assert!(cff_expansion_exceeds_cap(&cff, 0));
        // Seac base code 33.9 truncates to 33 (gid 2 bomb): counted.
        let mut root = vec![139, 139];
        root.extend(enc_fixed(33.9));
        root.extend([173, 14]); // accent code 34, endchar
        let cff = cff_build(
            &[root, vec![14], cff_bomb_ops(40_000), cff_bomb_ops(40_000)],
            &[],
            None,
            None,
        );
        assert!(cff_expansion_exceeds_cap(&cff, 0));
        assert!(!cff_expansion_exceeds_cap(&cff, 1));
        // Hintmask overrun inside a subroutine ends it successfully:
        // the caller's bomb after the call still counts.
        let mut glyph = vec![32, 10];
        glyph.extend(cff_bomb_ops(70_000));
        let subr = vec![139, 139, 1, 19]; // 1 stem, hintmask with no mask byte
        let cff = cff_build(&[glyph], &[], None, Some(&[subr]));
        assert!(cff_expansion_exceeds_cap(&cff, 0));
        // vsindex/blend operand conversion mirrors `u16::try_num_from`.
        assert_eq!(cff_trunc_to_u16(1.9), Some(1));
        assert_eq!(cff_trunc_to_u16(-0.5), Some(0));
        assert_eq!(cff_trunc_to_u16(65_535.9), Some(65_535));
        assert_eq!(cff_trunc_to_u16(-1.2), None);
        assert_eq!(cff_trunc_to_u16(65_536.0), None);
        // Seac codes: fractional truncates; negative/huge fail.
        let iso = CffCharset::IsoAdobe;
        assert_eq!(iso.seac_gid(65.9), iso.seac_gid(65.0));
        assert_eq!(iso.seac_gid(-1.0), None);
        assert_eq!(iso.seac_gid(300.2), None);
    }

    #[test]
    fn round23_gvar_packed_points_data_len_excludes_header() {
        // 2-byte count header (32640 points) + 65535 bytes of packed
        // data (255 word runs of 128 points): the parser bounds the
        // data length from after the header, so this is valid.
        let mut data = vec![0xffu8, 0x80];
        for _ in 0..255 {
            data.push(0xff); // word run, 128 points
            data.extend(vec![0u8; 256]);
        }
        assert_eq!(data.len(), 65_537);
        assert_eq!(gvar_packed_points(&data, 0), Some((true, 65_537, 32_640)));
    }

    #[test]
    fn round18_cff_lazy_global_index_malformed_entries() {
        let bomb = cff_bomb_ops(70_000);
        // Non-monotonic middle entry: item 2 (the bomb) still valid.
        let glyph = vec![34, 29, 14]; // push -105 (global 2), callgsubr
        let filler = vec![139u8];
        let mut items = vec![filler, bomb.clone()];
        let raw = vec![1, 2, 1, 2 + bomb.len()];
        let cff = cff_build(&[glyph], &items, Some(raw), None);
        assert!(cff_expansion_exceeds_cap(&cff, 0));
        // Zero first offset kills only item 0; item 1 (bomb) valid.
        items = vec![Vec::new(), bomb.clone()];
        let glyph = vec![33, 29, 14]; // push -106 (global 1), callgsubr
        let raw = vec![0, 1, 1 + bomb.len()];
        let cff = cff_build(&[glyph], &items, Some(raw), None);
        assert!(cff_expansion_exceeds_cap(&cff, 0));
        // Header size < 4 is treated as 4.
        let mut small = cff_build(&[cff_bomb_ops(70_000)], &[], None, None);
        small[2] = 1;
        assert!(cff_expansion_exceeds_cap(&small, 0));
    }

    #[test]
    fn round18_glyf_without_loca_falls_to_cff_then_cff2() {
        let cff_bomb = cff_build(&[cff_bomb_ops(70_000)], &[], None, None);
        // glyf record present but loca missing/invalid: CFF checked.
        let font = build_sfnt(&[(b"glyf", simple_glyph(0)), (b"CFF ", cff_bomb.clone())]);
        assert!(glyph_expansion_exceeds_cap(&font, 0));
        let (exceeds, work) = glyph_expansion_exceeds_cap_charged(&font, 0);
        assert!(exceeds && work > 0, "{exceeds} {work}");
        // No glyf at all: CFF2 tag is tried after CFF.
        let font = build_sfnt(&[(b"CFF2", cff_bomb)]);
        assert!(glyph_expansion_exceeds_cap(&font, 0));
        // Benign CFF under a glyf-less face does not refuse.
        let font = build_sfnt(&[(
            b"CFF ",
            cff_build(&[vec![139, 139, 21, 14]], &[], None, None),
        )]);
        assert!(!glyph_expansion_exceeds_cap(&font, 0));
    }

    /// CFF2 INDEX encode (u32 count) for the round-19 builder below.
    fn cff2_index_encode(items: &[Vec<u8>]) -> Vec<u8> {
        if items.is_empty() {
            return vec![0, 0, 0, 0];
        }
        let mut offsets = vec![1usize];
        let mut cur = 1usize;
        for it in items {
            cur += it.len();
            offsets.push(cur);
        }
        let max_off = *offsets.iter().max().unwrap();
        let off_size = if max_off < 256 {
            1
        } else if max_off < 65536 {
            2
        } else {
            3
        };
        let mut out = Vec::new();
        out.extend((items.len() as u32).to_be_bytes());
        out.push(off_size as u8);
        for off in &offsets {
            let bytes = off.to_be_bytes();
            out.extend(&bytes[8 - off_size..]);
        }
        for it in items {
            out.extend(it.iter().copied());
        }
        out
    }

    /// Minimal CFF2 container (ttf-parser `cff2::Table::parse` shape):
    /// 5-byte header, raw Top DICT (CharStrings + optional FDArray),
    /// Global Subr INDEX, CharStrings INDEX, then the FD Private DICT
    /// and its local Subrs INDEX when `locals` is given.
    fn cff2_build(glyphs: &[Vec<u8>], globals: &[Vec<u8>], locals: Option<&[Vec<u8>]>) -> Vec<u8> {
        let cs_idx = cff2_index_encode(glyphs);
        let global_idx = cff2_index_encode(globals);
        let top_len = if locals.is_some() { 13 } else { 6 };
        let mut pos = 5 + top_len + global_idx.len();
        let fd_off = pos;
        if locals.is_some() {
            // FDArray index: one Font DICT of 11 fixed bytes.
            pos += 4 + 1 + 2 + 11;
        }
        let cs_off = pos;
        let priv_off = cs_off + cs_idx.len();
        let mut topdict = Vec::new();
        topdict.extend(cff_enc29(cs_off as i32));
        topdict.push(17);
        if locals.is_some() {
            topdict.extend(cff_enc29(fd_off as i32));
            topdict.extend([12, 36]);
        }
        assert_eq!(topdict.len(), top_len);
        let mut out = vec![2u8, 0, 5];
        out.extend((top_len as u16).to_be_bytes());
        out.extend(topdict);
        out.extend(global_idx);
        if let Some(subrs) = locals {
            let mut fontdict = Vec::new();
            fontdict.extend(cff_enc29(4)); // Private size
            fontdict.extend(cff_enc29(priv_off as i32));
            fontdict.push(18);
            assert_eq!(fontdict.len(), 11);
            out.extend(cff2_index_encode(&[fontdict]));
            out.extend(cs_idx);
            out.extend([28, 0, 4, 19]); // Private: Subrs at +4
            out.extend(cff2_index_encode(subrs));
        } else {
            out.extend(cs_idx);
        }
        out
    }

    #[test]
    fn round20_dict_operands_capped_offsets_i32_and_blend_underflow_closed() {
        // 100 bare operands before an operator: the scan fails closed
        // at the parser cap (48) instead of allocating per dict byte.
        let mut dict = vec![200u8; 100];
        dict.push(17);
        assert!(cff_top_dict(&dict).is_none());
        let mut dict2 = vec![200u8; 600];
        dict2.push(17);
        dict2.push(0);
        assert!(cff2_top_dict(&dict2).is_none(), "CFF2 cap is 513");
        // Offset conversion rejects out-of-i32/non-finite instead of
        // saturating (1E999-style) into a huge usize.
        assert_eq!(cff_offset_usize(55.0), Some(55));
        assert_eq!(cff_offset_usize(1e30), None);
        assert_eq!(cff_offset_usize(f64::INFINITY), None);
        assert_eq!(cff_offset_usize(f64::NAN), None);
        assert_eq!(cff_offset_usize(-1.0), None);
        // `as i32` truncates toward zero: (-1, 0) fractional offsets
        // become 0 like the parser (Private at table offset 0), while
        // out-of-i32 magnitudes still reject.
        assert_eq!(cff_offset_usize(-0.5), Some(0));
        assert_eq!(cff_offset_usize(-0.999), Some(0));
        assert_eq!(cff_offset_usize(-1.5), None);
        assert_eq!(cff_offset_usize(55.9), Some(55));
        // Empty-stack blend sets exceeded (fail-closed): ttf-parser's
        // outline() pops an empty ArgumentsStack here and panics.
        let empty = CffIndex {
            count: 0,
            data_start: 0,
            offsets: CffOffsets::Materialized(Vec::new()),
            after: Some(0),
            scan_work: 0,
        };
        let mut exec = CffExec {
            cff: &[],
            charstrings: &empty,
            local: None,
            global: &empty,
            cid: true,
            charset: CffCharset::Unresolved,
            ops: 0,
            visits: 0,
            exceeded: false,
            cff2: true,
            max_stack: 513,
            blend_scalars: Some(vec![1.0, 1.0]),
            coords_len: 0,
            had_vsindex: false,
            had_blend: false,
            varstore: None,
            scalar_work: 0,
        };
        let mut st = CffExecState {
            stack: Vec::new(),
            stems: 0,
            width_seen: false,
            ended: false,
            has_seac: false,
            failed: false,
        };
        cff_exec_charstring(&mut exec, &[16], 0, &mut st);
        assert!(exec.exceeded, "empty blend must fail closed");
    }

    #[test]
    fn round19_cff2_container_bounds_global_and_local_bombs() {
        // Benign glyph through the CFF2 container parses bounded.
        let cff = cff2_build(&[vec![139, 139, 21]], &[], None);
        assert!(!cff_expansion_exceeds_cap(&cff, 0), "benign CFF2 glyph");
        // Global-subr bomb: push global 1 (bias 107 for 2 globals),
        // callgsubr into a 70k-op subroutine.
        let glyph = vec![33u8, 29];
        let cff = cff2_build(&[glyph], &[vec![11], cff_bomb_ops(70_000)], None);
        assert!(cff_expansion_exceeds_cap(&cff, 0), "CFF2 global bomb");
        // Local-subr bomb via FDArray/Private.
        let glyph = vec![32u8, 10]; // push -107 (local 0), callsubr
        let cff = cff2_build(&[glyph], &[], Some(&[cff_bomb_ops(70_000)]));
        assert!(cff_expansion_exceeds_cap(&cff, 0), "CFF2 local bomb");
        // Benign local call stays allowed.
        let cff = cff2_build(&[vec![32u8, 10]], &[], Some(&[vec![11]]));
        assert!(!cff_expansion_exceeds_cap(&cff, 0), "benign CFF2 local");
        // Malformed CFF2 (Top DICT length past the buffer) fails closed
        // instead of failing open unbounded.
        assert!(cff_expansion_exceeds_cap(&[2u8, 0, 5, 0xFF, 0xFF], 0));
        // A glyph id the CharStrings INDEX cannot produce fails closed.
        let cff = cff2_build(&[vec![139, 139, 21]], &[], None);
        assert!(cff_expansion_exceeds_cap(&cff, 5));
    }

    #[test]
    fn round19_index_parse_work_is_charged_and_oversized_loca_falls_to_cff() {
        // A 65535-entry Global INDEX (all offsets pointing at the same
        // empty data) charges its scan work even though the glyph is
        // benign — distinct glyph ids used to re-pay the parse free.
        let raw = vec![1usize; 65_536];
        let cff = cff_build(&[vec![139, 139, 21, 14]], &[], Some(raw), None);
        let (exceeds, work) = cff_expansion_exceeds_cap_charged(&cff, 0);
        assert!(!exceeds, "benign glyph behind a huge index");
        assert!(work > 200_000, "index scan charge missing: {work}");
        // numGlyphs = u16::MAX needs 65536 loca entries — past the
        // parser's cap, so the face falls back to CFF and the CFF bomb
        // behind a benign glyf is caught.
        let cff_bomb = cff_build(&[cff_bomb_ops(70_000)], &[], None, None);
        let head = {
            let mut head = vec![0u8; 54];
            head[50..52].copy_from_slice(&0i16.to_be_bytes());
            head
        };
        let mut maxp = vec![0u8; 6];
        maxp[4..6].copy_from_slice(&u16::MAX.to_be_bytes());
        let mut loca = Vec::new();
        for _ in 0..65_536 {
            loca.extend(0u16.to_be_bytes());
        }
        let font = build_sfnt(&[
            (b"glyf", simple_glyph(0)),
            (b"loca", loca),
            (b"head", head),
            (b"maxp", maxp),
            (b"CFF ", cff_bomb),
        ]);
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
        let first = cached_outline_glyph(&font, glyph.clone(), &mut cache, &mut budget, 0);
        assert!(first.is_none());
        let after_first = budget;
        assert!(after_first < 1_000_000, "rejection must drain the budget");
        // Negative-cache hit: no second parse charge.
        let second = cached_outline_glyph(&font, glyph, &mut cache, &mut budget, 0);
        assert!(second.is_none());
        assert_eq!(budget, after_first);
    }

    #[test]
    fn round21_cff_dict_truncated_invalid_and_overcap_numbers_mirror_parser() {
        let enc28 = |v: i16| vec![28u8, (v >> 8) as u8, (v & 0xff) as u8];
        // (2) Truncated longint whose payload byte is a phantom op 17:
        // the scan ends retaining the first CharStrings offset instead
        // of overwriting it with None from the reinterpreted byte.
        let mut dict = enc28(55);
        dict.push(17);
        dict.extend([29, 0x11]);
        assert_eq!(cff_top_dict(&dict), Some((Some(55), None, false, None)));
        // Truncated real (no terminating `f` nibble) ending in a phantom
        // op 17 byte likewise retains.
        let mut dict = enc28(56);
        dict.push(17);
        dict.extend([30, 0x11]);
        assert_eq!(cff_top_dict(&dict), Some((Some(56), None, false, None)));
        // Private Subrs: truncated longint with a phantom op 19 payload
        // must not overwrite the parsed Subrs offset with None.
        let mut priv_dict = enc28(33);
        priv_dict.push(19);
        priv_dict.extend([29, 0x13]);
        assert_eq!(cff_private_subrs(&priv_dict), Some(33));
        // (3) CFF2: a complete-but-invalid real (nibble 13) is consumed
        // whole like the parser's `skip_number`; a later clean op 17
        // after a dummy operator takes effect.
        let mut dict = vec![30u8, 0x1d, 0xf0, 0];
        dict.extend(enc28(77));
        dict.push(17);
        assert_eq!(cff2_top_dict(&dict), Some((77, None, None)));
        // Over-long real (>64 nibbles) likewise.
        let mut dict = vec![30u8];
        dict.extend(vec![0x11u8; 50]);
        dict.extend([0xf0, 0]);
        dict.extend(enc28(78));
        dict.push(17);
        assert_eq!(cff2_top_dict(&dict), Some((78, None, None)));
        // Invalid real in a CFF2 Font DICT / Private DICT scan: consumed,
        // dummy clears the run, the clean op 18 / op 19 is honored.
        let mut font_dict = vec![30u8, 0x1d, 0xf0, 0];
        font_dict.extend(enc28(4));
        font_dict.extend(enc28(200));
        font_dict.push(18);
        assert_eq!(cff2_font_dict_private(&font_dict), Some((4, 200)));
        let mut priv2 = vec![30u8, 0x1d, 0xf0, 0];
        priv2.extend(enc28(12));
        priv2.push(19);
        assert_eq!(cff2_private_subrs(&priv2), Some(12));
        // (4) Over-cap bare-operand runs truncate per operator instead
        // of aborting the scan: dummy op clears the run, the following
        // clean op 17 / op 19 / op 18 is honored.
        let mut dict = vec![200u8; 100];
        dict.push(0);
        dict.extend(enc28(66));
        dict.push(17);
        assert_eq!(cff_top_dict(&dict), Some((Some(66), None, false, None)));
        let mut priv3 = vec![200u8; 100];
        priv3.push(0);
        priv3.extend(enc28(12));
        priv3.push(19);
        assert_eq!(cff_private_subrs(&priv3), Some(12));
        let mut dict2 = vec![200u8; 600];
        dict2.push(0);
        dict2.extend(enc28(99));
        dict2.push(17);
        assert_eq!(cff2_top_dict(&dict2), Some((99, None, None)));
        let mut font2 = vec![200u8; 600];
        font2.push(0);
        font2.extend(enc28(4));
        font2.extend(enc28(200));
        font2.push(18);
        assert_eq!(cff2_font_dict_private(&font2), Some((4, 200)));
    }

    #[test]
    fn round21_gvar_tuple_point_work_is_bounded_before_outline() {
        // Variable font: 1 axis (fvar matching), short gvar offsets,
        // one shared peak-0 tuple record (scalar 1 at the default
        // coordinates), a shared packed-points blob, and `tuples`
        // near-identical tuple headers. A ~1000-point simple glyph.
        // `num_glyphs` is the maxp count; the loca below always carries
        // only glyph 0's two entries.
        let build = |tuples: u16, num_glyphs: u16| -> Vec<u8> {
            let mut var = Vec::new();
            var.extend((0x8000u16 | tuples).to_be_bytes());
            var.extend(((4 + 4 * tuples as usize) as u16).to_be_bytes());
            for _ in 0..tuples {
                var.extend(2u16.to_be_bytes()); // serialized len
                var.extend(0u16.to_be_bytes()); // shared tuple 0, peak 0
            }
            var.extend([1u8, 0x00, 0x00]); // shared packed points: 1 point
            var.extend(vec![0u8; 2 * tuples as usize]);
            if var.len() % 2 == 1 {
                var.push(0);
            }
            let mut gvar = Vec::new();
            gvar.extend(0x0001_0000u32.to_be_bytes());
            gvar.extend(1u16.to_be_bytes()); // axisCount
            gvar.extend(1u16.to_be_bytes()); // sharedTupleCount
            gvar.extend(24u32.to_be_bytes()); // sharedTuples offset (20 + 2*2)
            gvar.extend(1u16.to_be_bytes()); // glyphCount
            gvar.extend(0u16.to_be_bytes()); // flags: short offsets
            let data_off = 26u32;
            gvar.extend(data_off.to_be_bytes());
            gvar.extend(0u16.to_be_bytes());
            gvar.extend(((var.len() / 2) as u16).to_be_bytes());
            gvar.extend(0i16.to_be_bytes()); // shared peak tuple: (0)
            assert_eq!(gvar.len(), data_off as usize);
            gvar.extend(&var);
            let mut fvar = Vec::new();
            fvar.extend(0x0001_0000u32.to_be_bytes());
            fvar.extend(16u16.to_be_bytes()); // axesArrayOffset
            fvar.extend(0u16.to_be_bytes());
            fvar.extend(1u16.to_be_bytes()); // axisCount
            fvar.extend(20u16.to_be_bytes()); // axisSize
            fvar.extend(0u16.to_be_bytes());
            fvar.extend(0u16.to_be_bytes());
            fvar.extend([0u8; 20]); // one axis record
            let mut head = vec![0u8; 54];
            head[50..52].copy_from_slice(&0i16.to_be_bytes());
            let mut maxp = vec![0u8; 6];
            maxp[4..6].copy_from_slice(&num_glyphs.to_be_bytes());
            let glyf = simple_glyph(999);
            let mut loca = Vec::new();
            loca.extend(0u16.to_be_bytes());
            loca.extend(((glyf.len() / 2) as u16).to_be_bytes());
            build_sfnt(&[
                (b"glyf", glyf),
                (b"loca", loca),
                (b"head", head),
                (b"maxp", maxp),
                (b"gvar", gvar),
                (b"fvar", fvar),
            ])
        };
        // 100 active peak-0 tuples × 1004 points² (shared points)
        // blows the work bound before any outline parse.
        let bomb = build(100, 1);
        assert!(glyph_expansion_exceeds_cap(&bomb, 0));
        let (_, work) = glyph_expansion_exceeds_cap_charged(&bomb, 0);
        assert!(work > MAX_GVAR_WORK, "gvar work must be charged: {work}");
        // A single active tuple over the same glyph stays bounded.
        assert!(!glyph_expansion_exceeds_cap(&build(1, 1), 0));
        // Truncated loca (100 glyphs declared, only glyph 0's entries
        // present): ttf-parser tolerates it and outlines glyph 0 via
        // gvar, so the tuple×points² work must be charged here too.
        let truncated_bomb = build(100, 100);
        assert!(
            glyph_expansion_exceeds_cap(&truncated_bomb, 0),
            "truncated-loca gvar bomb must be charged"
        );
        let (_, work) = glyph_expansion_exceeds_cap_charged(&truncated_bomb, 0);
        assert!(
            work > MAX_GVAR_WORK,
            "truncated-loca gvar work must be charged: {work}"
        );
        assert!(!glyph_expansion_exceeds_cap(&build(1, 100), 0));
    }

    #[test]
    fn round28_advance_prechecks_gvar_work_before_h_advance() {
        // Same crafted shape as the round21 outline bomb (100 active
        // peak-0 tuples over a ~1000-point glyph, no hvar): a fresh
        // `FontMetrics` must fail soft to the nominal one-em advance
        // instead of paying the phantom-point `gvar` work in
        // `h_advance` on every instance, while the bounded 1-tuple
        // face still takes the real `h_advance` path.
        let build = |tuples: u16| -> Vec<u8> {
            let mut var = Vec::new();
            var.extend((0x8000u16 | tuples).to_be_bytes());
            var.extend(((4 + 4 * tuples as usize) as u16).to_be_bytes());
            for _ in 0..tuples {
                var.extend(2u16.to_be_bytes());
                var.extend(0u16.to_be_bytes());
            }
            var.extend([1u8, 0x00, 0x00]);
            var.extend(vec![0u8; 2 * tuples as usize]);
            if var.len() % 2 == 1 {
                var.push(0);
            }
            let mut gvar = Vec::new();
            gvar.extend(0x0001_0000u32.to_be_bytes());
            gvar.extend(1u16.to_be_bytes());
            gvar.extend(1u16.to_be_bytes());
            gvar.extend(24u32.to_be_bytes());
            gvar.extend(1u16.to_be_bytes());
            gvar.extend(0u16.to_be_bytes());
            let data_off = 26u32;
            gvar.extend(data_off.to_be_bytes());
            gvar.extend(0u16.to_be_bytes());
            gvar.extend(((var.len() / 2) as u16).to_be_bytes());
            gvar.extend(0i16.to_be_bytes());
            assert_eq!(gvar.len(), data_off as usize);
            gvar.extend(&var);
            let mut fvar = Vec::new();
            fvar.extend(0x0001_0000u32.to_be_bytes());
            fvar.extend(16u16.to_be_bytes());
            fvar.extend(0u16.to_be_bytes());
            fvar.extend(1u16.to_be_bytes());
            fvar.extend(20u16.to_be_bytes());
            fvar.extend(0u16.to_be_bytes());
            fvar.extend(0u16.to_be_bytes());
            fvar.extend([0u8; 20]);
            let mut head = vec![0u8; 54];
            head[0..4].copy_from_slice(&0x0001_0000u32.to_be_bytes());
            head[12..16].copy_from_slice(&0x5F0F_3CF5u32.to_be_bytes());
            head[18..20].copy_from_slice(&2048u16.to_be_bytes()); // unitsPerEm
            head[50..52].copy_from_slice(&0i16.to_be_bytes());
            let mut maxp = vec![0u8; 32];
            maxp[0..4].copy_from_slice(&0x0001_0000u32.to_be_bytes());
            maxp[4..6].copy_from_slice(&1u16.to_be_bytes());
            let mut hhea = vec![0u8; 36];
            hhea[0..4].copy_from_slice(&0x0001_0000u32.to_be_bytes());
            hhea[4..6].copy_from_slice(&800i16.to_be_bytes());
            hhea[6..8].copy_from_slice(&(-200i16).to_be_bytes());
            hhea[34..36].copy_from_slice(&1u16.to_be_bytes()); // numberOfHMetrics
            let mut hmtx = Vec::new();
            hmtx.extend(500u16.to_be_bytes());
            hmtx.extend(0i16.to_be_bytes());
            // cmap format 4: 'A' (65) -> glyph 0 (delta -65), sentinel seg.
            let mut cmap = Vec::new();
            cmap.extend(0u16.to_be_bytes()); // version
            cmap.extend(1u16.to_be_bytes()); // numTables
            cmap.extend(3u16.to_be_bytes()); // platformID
            cmap.extend(1u16.to_be_bytes()); // encodingID
            cmap.extend(12u32.to_be_bytes()); // offset to subtable
            cmap.extend(4u16.to_be_bytes()); // format
            cmap.extend(32u16.to_be_bytes()); // length
            cmap.extend(0u16.to_be_bytes()); // language
            cmap.extend(4u16.to_be_bytes()); // segCountX2
            cmap.extend(4u16.to_be_bytes()); // searchRange
            cmap.extend(1u16.to_be_bytes()); // entrySelector
            cmap.extend(0u16.to_be_bytes()); // rangeShift
            cmap.extend(65u16.to_be_bytes());
            cmap.extend(0xFFFFu16.to_be_bytes()); // endCodes
            cmap.extend(0u16.to_be_bytes()); // reservedPad
            cmap.extend(65u16.to_be_bytes());
            cmap.extend(0xFFFFu16.to_be_bytes()); // startCodes
            cmap.extend((-65i16).to_be_bytes());
            cmap.extend(1i16.to_be_bytes()); // idDeltas
            cmap.extend(0u16.to_be_bytes());
            cmap.extend(0u16.to_be_bytes()); // idRangeOffsets
            let glyf = simple_glyph(999);
            let mut loca = Vec::new();
            loca.extend(0u16.to_be_bytes());
            loca.extend(((glyf.len() / 2) as u16).to_be_bytes());
            build_sfnt(&[
                (b"glyf", glyf),
                (b"loca", loca),
                (b"head", head),
                (b"maxp", maxp),
                (b"hhea", hhea),
                (b"hmtx", hmtx),
                (b"cmap", cmap),
                (b"gvar", gvar),
                (b"fvar", fvar),
            ])
        };
        let bomb = FontVec::try_from_vec(build(100)).expect("bomb face parses");
        assert!(glyph_gvar_work_over_budget(&bomb, 0));
        let metrics = FontMetrics::new(&bomb, 20.0);
        let adv = metrics.advance('A');
        assert!(adv.is_finite() && adv > 0.0, "fail-soft advance: {adv}");
        assert_eq!(adv, metrics.scale.x);
        let calm = FontVec::try_from_vec(build(1)).expect("calm face parses");
        assert!(!glyph_gvar_work_over_budget(&calm, 0));
        let metrics = FontMetrics::new(&calm, 20.0);
        let calm_adv = metrics.advance('A');
        assert!(
            calm_adv > 0.0 && calm_adv != metrics.scale.x,
            "calm advance: {calm_adv}"
        );
    }

    #[test]
    fn round31_gvar_charge_survives_outline_early_returns() {
        // Face builder mirroring round21: 1-axis fvar, short gvar
        // offsets, one shared peak-0 tuple record with a shared
        // packed-points blob (points-carrying tuples), `tuples`
        // near-identical headers for glyph 0; glyph 1 (when present)
        // has empty variation data.
        let build = |tuples: u16, glyph_count: u16, glyf: Vec<u8>, loca: Vec<u8>| -> Vec<u8> {
            let mut var = Vec::new();
            var.extend((0x8000u16 | tuples).to_be_bytes());
            var.extend(((4 + 4 * tuples as usize) as u16).to_be_bytes());
            for _ in 0..tuples {
                var.extend(2u16.to_be_bytes());
                var.extend(0u16.to_be_bytes());
            }
            var.extend([1u8, 0x00, 0x00]);
            var.extend(vec![0u8; 2 * tuples as usize]);
            if var.len() % 2 == 1 {
                var.push(0);
            }
            let mut gvar = Vec::new();
            gvar.extend(0x0001_0000u32.to_be_bytes());
            gvar.extend(1u16.to_be_bytes());
            gvar.extend(1u16.to_be_bytes());
            // Shared tuples sit right after the offsets array.
            let shared_off = 20u32 + 2 * (glyph_count as u32 + 1);
            gvar.extend(shared_off.to_be_bytes());
            gvar.extend(glyph_count.to_be_bytes());
            gvar.extend(0u16.to_be_bytes());
            // Short offsets: glyph0 at 0, glyph1 (if any) at var.len()/2.
            let data_off = shared_off + 2;
            gvar.extend(data_off.to_be_bytes());
            gvar.extend(0u16.to_be_bytes());
            gvar.extend(((var.len() / 2) as u16).to_be_bytes());
            if glyph_count > 1 {
                gvar.extend(((var.len() / 2) as u16).to_be_bytes());
            }
            gvar.extend(0i16.to_be_bytes());
            assert_eq!(gvar.len(), data_off as usize);
            gvar.extend(&var);
            let mut fvar = Vec::new();
            fvar.extend(0x0001_0000u32.to_be_bytes());
            fvar.extend(16u16.to_be_bytes());
            fvar.extend(0u16.to_be_bytes());
            fvar.extend(1u16.to_be_bytes());
            fvar.extend(20u16.to_be_bytes());
            fvar.extend(0u16.to_be_bytes());
            fvar.extend(0u16.to_be_bytes());
            fvar.extend([0u8; 20]);
            let mut head = vec![0u8; 54];
            head[50..52].copy_from_slice(&0i16.to_be_bytes());
            let mut maxp = vec![0u8; 6];
            maxp[4..6].copy_from_slice(&glyph_count.to_be_bytes());
            build_sfnt(&[
                (b"glyf", glyf),
                (b"loca", loca),
                (b"head", head),
                (b"maxp", maxp),
                (b"gvar", gvar),
                (b"fvar", fvar),
            ])
        };
        // (18a) Simple glyph past the 16384-point cap: one shared-points
        // tuple over 20001 points charges points² even though the
        // points-cap return fires first in the outline walk.
        let glyf = simple_glyph(20_000);
        let mut loca = Vec::new();
        loca.extend(0u16.to_be_bytes());
        loca.extend(((glyf.len() / 2) as u16).to_be_bytes());
        let bomb = build(1, 1, glyf, loca);
        let (exceeds, work) = glyph_expansion_exceeds_cap_charged(&bomb, 0);
        assert!(exceeds, "points-cap glyph must exceed");
        assert!(
            work > MAX_GVAR_WORK,
            "points-cap early return skipped the gvar charge: {work}"
        );
        // (18b) Composite glyph past the 1024-component cap: the root
        // charge uses the FULL direct component count (2000), the
        // parser's composite `points_len`, not the partial count at
        // the overflow return.
        let mut composite = Vec::new();
        composite.extend((-1i16).to_be_bytes());
        composite.extend([0u8; 8]);
        for i in 0..2000u16 {
            let flags: u16 = if i + 1 < 2000 { 0x0020 } else { 0 };
            composite.extend(flags.to_be_bytes());
            composite.extend(1u16.to_be_bytes());
        }
        let simple = simple_glyph(0);
        let composite_len = composite.len();
        composite.extend(&simple);
        let mut loca = Vec::new();
        loca.extend(0u16.to_be_bytes());
        loca.extend(((composite_len / 2) as u16).to_be_bytes());
        loca.extend(((composite.len() / 2) as u16).to_be_bytes());
        let bomb = build(10, 2, composite, loca);
        let (exceeds, work) = glyph_expansion_exceeds_cap_charged(&bomb, 0);
        assert!(exceeds, "component-cap glyph must exceed");
        assert!(
            work > MAX_GVAR_WORK,
            "component-cap early return skipped the gvar charge: {work}"
        );
    }

    #[test]
    fn round21_sfnt_memo_caps_total_retained_records() {
        let build = |seed: u32| -> Vec<u8> {
            let mut data = Vec::with_capacity(12 + 16 * 65535);
            data.extend(0x0001_0000u32.to_be_bytes());
            data.extend(65535u16.to_be_bytes());
            data.extend([0u8; 6]);
            for i in 0..65535u32 {
                data.extend((seed.wrapping_add(i)).to_be_bytes());
                data.extend([0u8; 12]);
            }
            data
        };
        let a = build(0);
        let b = build(1_000_000);
        let mut memo = CffIndexMemo::default();
        memo.sfnt_directory(&a, 0);
        assert_eq!(memo.sfnt_dir_records, 65535);
        assert_eq!(memo.sfnt_dirs.len(), 1);
        // Inserting a second maximal directory evicts the oldest: the
        // aggregate retained records never exceed the cap.
        memo.sfnt_directory(&b, 0);
        assert_eq!(memo.sfnt_dir_records, 65535);
        assert_eq!(memo.sfnt_dirs.len(), 1);
        assert!(memo.sfnt_dirs.contains_key(&(b.as_ptr() as usize, 0)));
        assert!(!memo.sfnt_dirs.contains_key(&(a.as_ptr() as usize, 0)));
    }

    #[test]
    fn round21_metrics_and_expansion_caches_charge_and_hit() {
        let vfs = WeVirtualFileSystem::mount(
            std::env::temp_dir(),
            std::env::temp_dir().join("truongpaper-test-core"),
        );
        let Ok(font) = load_font(&vfs, None) else {
            return;
        };
        // Prefilled advance/kern caches are served without a cmap walk.
        let metrics = FontMetrics::new(&font, 20.0);
        metrics.advance_cache.borrow_mut().insert('A', 42.0);
        metrics.kern_cache.borrow_mut().insert(('a', 'b'), 7.0);
        assert_eq!(metrics.advance('A'), 42.0);
        assert_eq!(metrics.kern('a', 'b'), 7.0);
        assert_eq!(metrics.advance('A'), 42.0);
        // Expansion-cache hit (advancing pen position = outline-cache
        // miss, so `outline()` re-executes) still drains the stored
        // work estimate; an outline-cache hit drains nothing.
        let scale = PxScale::from(20.0);
        let glyph = font
            .as_scaled(scale)
            .glyph_id('A')
            .with_scale_and_position(scale, point(10.0, 0.0));
        let mut cache = OutlineCache::default();
        cache.expansion_cache.insert(
            (&font as *const FontVec as usize, glyph.id.0 as u32),
            (false, 12_345),
        );
        let mut budget: u64 = 1_000_000;
        assert!(cached_outline_glyph(&font, glyph.clone(), &mut cache, &mut budget, 0).is_some());
        assert!(
            budget <= 1_000_000 - 12_345,
            "expansion work not charged: {budget}"
        );
        let after_first = budget;
        assert!(cached_outline_glyph(&font, glyph, &mut cache, &mut budget, 0).is_some());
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
    fn round24_blend_modifies_bases_fixed_f32_and_cache_eviction() {
        // (2) Fixed16.16 converts through f32 like the parser: the
        // largest 16.16 below 4096 rounds *up* to 4096.0 in f32
        // (exact in f64), which is the value truncating operands
        // (subr/blend indexes) must see.
        let raw = (4096i32 * 65536 - 1).to_be_bytes();
        let mut data = vec![255u8];
        data.extend(raw);
        let mut i = 0usize;
        assert_eq!(cff_number(&data, &mut i), Some(4096.0));
        assert_eq!(i, 5);
        // (1) Varstore region scalars evaluate at the default
        // coordinates: region 0 (peak 0) is 1, region 1 (peak at the
        // positive extreme, coord 0 out of band) is 0 with one axis,
        // and both are 1 with zero coordinates (no fvar).
        let mut vs: Vec<u8> = Vec::new();
        vs.extend(0u16.to_be_bytes()); // skipped length word
        let data_start = vs.len();
        vs.extend(1u16.to_be_bytes()); // format
        vs.extend(0u32.to_be_bytes()); // regionListOffset (patched)
        vs.extend(1u16.to_be_bytes()); // item variation count
        vs.extend(12u32.to_be_bytes()); // subtable offset from data_start
                                        // Subtable: itemCount, wordDeltaCount, regionIndexCount=2, [0, 1].
        vs.extend(1u16.to_be_bytes());
        vs.extend(0u16.to_be_bytes());
        vs.extend(2u16.to_be_bytes());
        vs.extend(0u16.to_be_bytes());
        vs.extend(1u16.to_be_bytes());
        let region_list_offset = (vs.len() - data_start) as u32;
        vs[data_start + 2..data_start + 6].copy_from_slice(&region_list_offset.to_be_bytes());
        vs.extend(1u16.to_be_bytes()); // axisCount
        vs.extend(2u16.to_be_bytes()); // regionCount
        vs.extend(0i16.to_be_bytes()); // region 0: start/peak/end all 0
        vs.extend(0i16.to_be_bytes());
        vs.extend(0i16.to_be_bytes());
        vs.extend(0i16.to_be_bytes()); // region 1: peak at +max
        vs.extend(i16::MAX.to_be_bytes());
        vs.extend(i16::MAX.to_be_bytes());
        let varstore = cff2_varstore(&vs, 0);
        assert!(varstore.is_some());
        assert_eq!(
            cff2_varstore_scalars(&vs, varstore, 0, 1),
            Some(vec![1.0, 0.0])
        );
        assert_eq!(
            cff2_varstore_scalars(&vs, varstore, 0, 0),
            Some(vec![1.0, 1.0])
        );
        // (1) Blend modifies the base operand in f32 before a
        // following callsubr pops it: base -107 (local 0, benign)
        // plus delta 1 * scalar 1 selects local 1 (the bomb), so
        // the estimator must now fail closed; scalar 0 leaves the
        // benign subroutine selected.
        let locals = cff2_index_encode(&[vec![11], cff_bomb_ops(70_000)]);
        let parsed = cff_index_u32(&locals, 0).expect("locals index");
        let empty = CffIndex {
            count: 0,
            data_start: 0,
            offsets: CffOffsets::Materialized(Vec::new()),
            after: Some(0),
            scan_work: 0,
        };
        let run = |scalar: f32| {
            let mut exec = CffExec {
                cff: &locals,
                charstrings: &empty,
                local: Some(&parsed),
                global: &empty,
                cid: false,
                charset: CffCharset::Unresolved,
                ops: 0,
                visits: 0,
                exceeded: false,
                cff2: true,
                max_stack: 513,
                blend_scalars: Some(vec![scalar]),
                coords_len: 0,
                had_vsindex: false,
                had_blend: false,
                varstore: None,
                scalar_work: 0,
            };
            let mut st = CffExecState {
                stack: Vec::new(),
                stems: 0,
                width_seen: false,
                ended: false,
                has_seac: false,
                failed: false,
            };
            // push -107, push 1 (delta), push 1 (n), blend, callsubr, return
            cff_exec_charstring(&mut exec, &[32, 140, 140, 16, 10, 11], 0, &mut st);
            exec.exceeded
        };
        assert!(run(1.0), "blend-modified index must reach the bomb subr");
        assert!(!run(0.0), "zero scalar must keep the benign subr");
        // (3) Saturated caches evict (bulk half-purge) instead of
        // refusing inserts: the newest key is present, and the map
        // stays bounded (at or under the cap, above half of it after
        // the single purge these inserts trigger).
        let mut cache: HashMap<u32, u32> = HashMap::new();
        for n in 0..(MAX_METRICS_GLYPH_CACHE as u32 + 100) {
            cache_insert_bounded(&mut cache, n, n);
        }
        assert!(cache.len() <= MAX_METRICS_GLYPH_CACHE, "{}", cache.len());
        assert!(cache.len() > MAX_METRICS_GLYPH_CACHE / 2, "{}", cache.len());
        assert_eq!(
            cache.get(&(MAX_METRICS_GLYPH_CACHE as u32 + 99)),
            Some(&(MAX_METRICS_GLYPH_CACHE as u32 + 99))
        );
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

    #[test]
    fn round30_gvar_cache_identity_hashes_contents_and_directory() {
        // (18) The thread-local gvar caches key on contents/directory
        // hashes, so a different same-length font at a reused address
        // cannot inherit stale verdicts/ranges by pointer+length.
        let a = vec![7u8; 1024];
        let mut b = a.clone();
        b[512] = 9;
        assert_ne!(font_contents_hash(&a), font_contents_hash(&b));
        assert_eq!(font_contents_hash(&a), font_contents_hash(&a.clone()));
        // Directory hash covers the sfnt records the range scan reads.
        let mut dir = vec![0u8; 64];
        dir[4..6].copy_from_slice(&1u16.to_be_bytes()); // numTables = 1
        dir[12..16].copy_from_slice(b"gvar");
        dir[20..24].copy_from_slice(&32u32.to_be_bytes()); // record offset
        let mut dir2 = dir.clone();
        dir2[23] = 48; // different gvar offset -> different ranges
        assert_ne!(font_dir_hash(&dir), font_dir_hash(&dir2));
        assert_eq!(font_dir_hash(&dir), font_dir_hash(&dir.clone()));
    }

    #[test]
    fn round32_gvar_charge_for_missing_and_empty_glyphs() {
        // (19) Phantom-point work is charged even when the glyph has
        // no outline to charge points from: contours==0 and
        // missing/truncated-loca glyphs still walk their gvar tuples
        // (headers + shared point counts) in `h_advance`.
        let build =
            |tuples: u16, num_glyphs: u16, contours: i16, truncated_loca: bool| -> Vec<u8> {
                let mut var = Vec::new();
                var.extend((0x8000u16 | tuples).to_be_bytes());
                var.extend(((4 + 4 * tuples as usize) as u16).to_be_bytes());
                for _ in 0..tuples {
                    var.extend(2u16.to_be_bytes()); // serialized len
                    var.extend(0u16.to_be_bytes()); // shared tuple 0, peak 0
                }
                // Shared packed points: long-form count 32767, one point
                // per run (control 0x00 + 1 delta byte).
                var.extend([0xffu8, 0xff]);
                var.extend(vec![0u8; 2 * 32767]);
                var.extend(vec![0u8; 2 * tuples as usize]);
                if var.len() % 2 == 1 {
                    var.push(0);
                }
                let mut gvar = Vec::new();
                gvar.extend(0x0001_0000u32.to_be_bytes());
                gvar.extend(1u16.to_be_bytes()); // axisCount
                gvar.extend(1u16.to_be_bytes()); // sharedTupleCount
                gvar.extend(24u32.to_be_bytes()); // sharedTuples offset
                gvar.extend(1u16.to_be_bytes()); // glyphCount
                gvar.extend(0u16.to_be_bytes()); // flags: short offsets
                let data_off = 26u32;
                gvar.extend(data_off.to_be_bytes());
                gvar.extend(0u16.to_be_bytes());
                gvar.extend(((var.len() / 2) as u16).to_be_bytes());
                gvar.extend(0i16.to_be_bytes()); // shared peak tuple: (0)
                assert_eq!(gvar.len(), data_off as usize);
                gvar.extend(&var);
                let mut fvar = Vec::new();
                fvar.extend(0x0001_0000u32.to_be_bytes());
                fvar.extend(16u16.to_be_bytes()); // axesArrayOffset
                fvar.extend(0u16.to_be_bytes());
                fvar.extend(1u16.to_be_bytes()); // axisCount
                fvar.extend(20u16.to_be_bytes()); // axisSize
                fvar.extend(0u16.to_be_bytes());
                fvar.extend(0u16.to_be_bytes());
                fvar.extend([0u8; 20]); // one axis record
                let mut head = vec![0u8; 54];
                head[50..52].copy_from_slice(&0i16.to_be_bytes());
                let mut maxp = vec![0u8; 6];
                maxp[4..6].copy_from_slice(&num_glyphs.to_be_bytes());
                // 12-byte glyph record: contours + bbox + instructionLength.
                let mut glyf = Vec::new();
                glyf.extend(contours.to_be_bytes());
                glyf.extend([0u8; 8]); // bbox
                glyf.extend(0u16.to_be_bytes()); // instructionLength
                let mut loca = Vec::new();
                loca.extend(0u16.to_be_bytes());
                if !truncated_loca {
                    loca.extend(((glyf.len() / 2) as u16).to_be_bytes());
                }
                build_sfnt(&[
                    (b"glyf", glyf),
                    (b"loca", loca),
                    (b"head", head),
                    (b"maxp", maxp),
                    (b"gvar", gvar),
                    (b"fvar", fvar),
                ])
            };
        // contours == 0: 300 active tuples × 32767 shared points of
        // phantom work must be charged (and gate) with 0 outline points.
        let empty_bomb = build(300, 1, 0, false);
        assert!(glyph_expansion_exceeds_cap(&empty_bomb, 0));
        let (_, work) = glyph_expansion_exceeds_cap_charged(&empty_bomb, 0);
        assert!(work > MAX_GVAR_WORK, "empty-glyph gvar work: {work}");
        // Missing glyph (loca truncated to a single entry, 100
        // declared): glyph 0 has no complete loca pair — no range at
        // all — still charged.
        let missing_bomb = build(300, 100, 0, true);
        assert!(glyph_expansion_exceeds_cap(&missing_bomb, 0));
        let (_, work) = glyph_expansion_exceeds_cap_charged(&missing_bomb, 0);
        assert!(work > MAX_GVAR_WORK, "missing-glyph gvar work: {work}");
        // One tuple stays bounded in both shapes.
        assert!(!glyph_expansion_exceeds_cap(&build(1, 1, 0, false), 0));
        assert!(!glyph_expansion_exceeds_cap(&build(1, 100, 0, true), 0));
    }

    #[test]
    fn round33_gvar_charge_when_glyph_past_maxp_count() {
        // (39) A glyph at/past the maxp glyph count but inside the
        // gvar glyph range still pays phantom tuple work: the charge
        // keys off the gvar count, not maxp. Same face shape as the
        // round32 empty-glyph bomb, with maxp numGlyphs patched to 0
        // (and a calm 1-tuple control).
        let build = |tuples: u16, num_glyphs: u16| -> Vec<u8> {
            let mut var = Vec::new();
            var.extend((0x8000u16 | tuples).to_be_bytes());
            var.extend(((4 + 4 * tuples as usize) as u16).to_be_bytes());
            for _ in 0..tuples {
                var.extend(2u16.to_be_bytes());
                var.extend(0u16.to_be_bytes());
            }
            var.extend([0xffu8, 0xff]);
            var.extend(vec![0u8; 2 * 32767]);
            var.extend(vec![0u8; 2 * tuples as usize]);
            if var.len() % 2 == 1 {
                var.push(0);
            }
            let mut gvar = Vec::new();
            gvar.extend(0x0001_0000u32.to_be_bytes());
            gvar.extend(1u16.to_be_bytes());
            gvar.extend(1u16.to_be_bytes());
            gvar.extend(24u32.to_be_bytes());
            gvar.extend(1u16.to_be_bytes()); // gvar glyphCount = 1
            gvar.extend(0u16.to_be_bytes());
            gvar.extend(26u32.to_be_bytes());
            gvar.extend(0u16.to_be_bytes());
            gvar.extend(((var.len() / 2) as u16).to_be_bytes());
            gvar.extend(0i16.to_be_bytes());
            gvar.extend(&var);
            let mut fvar = Vec::new();
            fvar.extend(0x0001_0000u32.to_be_bytes());
            fvar.extend(16u16.to_be_bytes());
            fvar.extend(0u16.to_be_bytes());
            fvar.extend(1u16.to_be_bytes());
            fvar.extend(20u16.to_be_bytes());
            fvar.extend(0u16.to_be_bytes());
            fvar.extend(0u16.to_be_bytes());
            fvar.extend([0u8; 20]);
            let mut head = vec![0u8; 54];
            head[50..52].copy_from_slice(&0i16.to_be_bytes());
            let mut maxp = vec![0u8; 6];
            maxp[4..6].copy_from_slice(&num_glyphs.to_be_bytes());
            let mut glyf = Vec::new();
            glyf.extend(0i16.to_be_bytes()); // contours == 0
            glyf.extend([0u8; 8]);
            glyf.extend(0u16.to_be_bytes());
            let mut loca = Vec::new();
            loca.extend(0u16.to_be_bytes());
            loca.extend(((glyf.len() / 2) as u16).to_be_bytes());
            build_sfnt(&[
                (b"glyf", glyf),
                (b"loca", loca),
                (b"head", head),
                (b"maxp", maxp),
                (b"gvar", gvar),
                (b"fvar", fvar),
            ])
        };
        // maxp says 0 glyphs; gvar says glyph 0 carries 300 tuples
        // over 32767 shared points. The early return must charge it.
        let bomb = build(300, 0);
        assert!(glyph_expansion_exceeds_cap(&bomb, 0));
        let (_, work) = glyph_expansion_exceeds_cap_charged(&bomb, 0);
        assert!(work > MAX_GVAR_WORK, "past-maxp gvar work: {work}");
        // One tuple stays bounded even past maxp.
        assert!(!glyph_expansion_exceeds_cap(&build(1, 0), 0));
        // A glyph past BOTH counts charges nothing.
        assert!(!glyph_expansion_exceeds_cap(&bomb, 7));
    }

    #[test]
    fn round32_contents_memo_keys_gvar_bytes_and_dir_hash_is_memoized() {
        // (20/21) Same directory records, different `gvar` contents:
        // the gvar-bytes hash component separates them where the
        // directory hash alone collided.
        let mut dir = vec![0u8; 128];
        dir[4..6].copy_from_slice(&1u16.to_be_bytes()); // numTables = 1
        dir[12..16].copy_from_slice(b"gvar");
        dir[20..24].copy_from_slice(&32u32.to_be_bytes()); // gvar offset
        dir[24..28].copy_from_slice(&16u32.to_be_bytes()); // gvar length
        let mut a = dir.clone();
        a[32] = 1;
        let mut b = dir.clone();
        b[32] = 2;
        assert_eq!(font_dir_hash(&a), font_dir_hash(&b), "same directory");
        assert_ne!(
            font_gvar_bytes_hash(&a).0,
            font_gvar_bytes_hash(&b).0,
            "different gvar bytes must separate the contents memo key"
        );
        // Memoized directory hash agrees with the direct scan and is
        // stable across calls.
        assert_eq!(font_dir_hash_memoized(&a), font_dir_hash(&a));
        assert_eq!(
            font_dir_hash_memoized(&a),
            font_dir_hash_memoized(&a.clone())
        );
        assert_ne!(
            font_contents_hash_memoized(&a),
            font_contents_hash_memoized(&b)
        );
    }

    #[test]
    fn round35_cmap_cost_uses_last_record_and_key_hash_covers_cff_middle() {
        // (17) Two `cmap` records: cost tracks the last (ttf-parser's pick).
        let mut data = vec![0u8; 512];
        data[4..6].copy_from_slice(&2u16.to_be_bytes()); // numTables
                                                         // record 0 at 12: cmap -> offset 100 (3 subtables)
        data[12..16].copy_from_slice(b"cmap");
        data[20..24].copy_from_slice(&100u32.to_be_bytes());
        data[102..104].copy_from_slice(&3u16.to_be_bytes());
        // record 1 at 28: cmap -> offset 200 (7 subtables)
        data[28..32].copy_from_slice(b"cmap");
        data[36..40].copy_from_slice(&200u32.to_be_bytes());
        data[202..204].copy_from_slice(&7u16.to_be_bytes());
        assert_eq!(cmap_scan_cost(&data), 64 + 7 * 16);
        // (19) CFF contents and mid-table bytes participate in the hash.
        let cff_a = build_sfnt(&[(b"CFF ", vec![0u8; 100_000])]);
        let mut cff_b_table = vec![0u8; 100_000];
        cff_b_table[50_000] = 1;
        let cff_b = build_sfnt(&[(b"CFF ", cff_b_table)]);
        assert_ne!(
            font_key_tables_hash(&cff_a),
            font_key_tables_hash(&cff_b),
            "CFF middle bytes must hash"
        );
        let mut glyf_b = vec![0u8; 20_000];
        glyf_b[10_000] = 1;
        assert_ne!(
            font_key_tables_hash(&build_sfnt(&[(b"glyf", vec![0u8; 20_000])])),
            font_key_tables_hash(&build_sfnt(&[(b"glyf", glyf_b)])),
            "mid-table bytes past the old 4096-byte head must hash"
        );
    }

    #[test]
    fn round40_text_fingerprint_and_dir_sample_budgets() {
        // (21) The gvar fingerprint reads are bounded in total across
        // ranges, however many distinct `gvar` records the directory
        // declares (2000 here — the old per-range head+tail read 16 MiB).
        let mut data = vec![0u8; 1 << 20];
        data[4..6].copy_from_slice(&2000u16.to_be_bytes());
        for rec in 0..2000usize {
            let at = 12 + rec * 16;
            data[at..at + 4].copy_from_slice(b"gvar");
            data[at + 8..at + 12].copy_from_slice(&(rec as u32 * 512).to_be_bytes());
            data[at + 12..at + 16].copy_from_slice(&512u32.to_be_bytes());
        }
        let (_, fingerprint_bytes, _) = font_gvar_bytes_hash(&data);
        assert!(
            fingerprint_bytes <= (1 << 20),
            "fingerprint bytes {fingerprint_bytes} exceed the 1 MiB budget"
        );
        assert!(fingerprint_bytes > 0);
        // (22) TTC dir sample: a difference in the SECOND face's
        // directory records must change the sample even when the first
        // face's directory is large enough to exhaust a shared budget.
        let make_ttc = |second_tag: &[u8; 4]| -> Vec<u8> {
            let mut d = vec![0u8; 40_000];
            d[0..4].copy_from_slice(b"ttcf");
            d[8..12].copy_from_slice(&2u32.to_be_bytes());
            let face0 = 100usize;
            let face1 = face0 + 12 + 200 * 16 + 100;
            d[12..16].copy_from_slice(&(face0 as u32).to_be_bytes());
            d[16..20].copy_from_slice(&(face1 as u32).to_be_bytes());
            for (base, tag) in [(face0, b"AAAA".as_slice()), (face1, second_tag.as_slice())] {
                d[base + 4..base + 6].copy_from_slice(&200u16.to_be_bytes());
                d[base + 12..base + 16].copy_from_slice(tag);
            }
            d
        };
        assert_ne!(
            font_dir_sample_hash(&make_ttc(b"XXXX")),
            font_dir_sample_hash(&make_ttc(b"YYYY")),
            "later TTC face records must be sampled"
        );
    }

    #[test]
    fn round54_key_tables_hash_memoized_per_font_bytes() {
        // Second hash of the same buffer hits the memo: same value,
        // strictly less table bytes read than the full first pass.
        let a = build_sfnt(&[(b"glyf", vec![7u8; 300_000]), (b"head", vec![1u8; 64])]);
        let (h1, w1) = font_key_tables_hash_with_work(&a);
        let (h2, w2) = font_key_tables_hash_with_work(&a);
        assert_eq!(h1, h2);
        assert!(
            w2 < w1,
            "memo hit must read fewer table bytes than the full hash: {w1} -> {w2}"
        );
        // Different table contents hash differently.
        let b = build_sfnt(&[(b"glyf", vec![9u8; 300_000]), (b"head", vec![1u8; 64])]);
        assert_ne!(font_key_tables_hash(&b), h1);
        assert_eq!(font_key_tables_hash(&a), h1);
    }

    #[test]
    fn round56_key_tables_fingerprint_reserves_tail() {
        // 2000 key-table ranges share the 1 MiB fingerprint budget
        // (~524 bytes each): the head must not consume the whole
        // share. Mutating the LAST byte of the last range in the
        // SAME buffer (same pointer/length/directory) must miss the
        // memo — with no tail reserve the fingerprint collided and
        // the stale memo hash was returned.
        let base = 40_000usize;
        let mut data = vec![0u8; base + 1999 * 1000 + 2000];
        data[4..6].copy_from_slice(&2000u16.to_be_bytes());
        for rec in 0..2000usize {
            let at = 12 + rec * 16;
            data[at..at + 4].copy_from_slice(b"glyf");
            data[at + 8..at + 12].copy_from_slice(&((base + rec * 1000) as u32).to_be_bytes());
            data[at + 12..at + 16].copy_from_slice(&2000u32.to_be_bytes());
        }
        let h1 = font_key_tables_hash(&data);
        let last = base + 1999 * 1000 + 1999;
        data[last] = 0xff;
        let h2 = font_key_tables_hash(&data);
        assert_ne!(h1, h2, "tail-only difference must change the fingerprint");
        // And a middle-block byte likewise (middle reserve intact):
        // offset 300 lies in the first strided middle block of the
        // first range (head 174 + middle spend).
        data[last] = 0;
        data[base + 300] = 0xff;
        assert_ne!(font_key_tables_hash(&data), h1);
    }
}
