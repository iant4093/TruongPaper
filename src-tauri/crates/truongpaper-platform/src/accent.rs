//! Wallpaper Engine's "Adjust Windows color": the wallpaper's `schemecolor` property becomes
//! the Windows accent color (Start, taskbar, title bars, selection highlights).
//!
//! This module is the OS-independent part: parsing the property and building the palette
//! Windows stores next to the accent. `win_accent` writes it.

/// Parses a Wallpaper Engine color (`"0.14902 0.45098 0.85098"`, floats
/// `0..=1` — the WE `schemecolor` format every caller supplies) into RGB
/// bytes. Components outside `0..=1` are malformed, not clamped: a
/// negative or huge component must not broadcast a black/bright accent,
/// so it yields `None` like any other unparsable value. Every component
/// is validated, including any trailing ones beyond the first three
/// (which carry no color information but must still be well-formed).
pub fn parse_we_color(raw: &str) -> Option<[u8; 3]> {
    let parts: Vec<f32> = raw
        .split(|c: char| c.is_whitespace() || c == ',')
        .filter(|p| !p.is_empty())
        .map(str::parse::<f32>)
        .collect::<Result<_, _>>()
        .ok()?;
    if parts.len() < 3 || parts.iter().any(|v| !v.is_finite() || *v < 0.0 || *v > 1.0) {
        return None;
    }
    let byte = |v: f32| (v * 255.0).round().clamp(0.0, 255.0) as u8;
    Some([byte(parts[0]), byte(parts[1]), byte(parts[2])])
}

fn rgb_to_hsl([r, g, b]: [u8; 3]) -> (f32, f32, f32) {
    let (r, g, b) = (
        f32::from(r) / 255.0,
        f32::from(g) / 255.0,
        f32::from(b) / 255.0,
    );
    let max = r.max(g).max(b);
    let min = r.min(g).min(b);
    let l = (max + min) / 2.0;
    let d = max - min;
    if d == 0.0 {
        return (0.0, 0.0, l);
    }
    let s = d / (1.0 - (2.0 * l - 1.0).abs());
    let h = if max == r {
        ((g - b) / d).rem_euclid(6.0)
    } else if max == g {
        (b - r) / d + 2.0
    } else {
        (r - g) / d + 4.0
    } * 60.0;
    (h, s, l)
}

fn hsl_to_rgb(h: f32, s: f32, l: f32) -> [u8; 3] {
    let c = (1.0 - (2.0 * l - 1.0).abs()) * s;
    let x = c * (1.0 - ((h / 60.0).rem_euclid(2.0) - 1.0).abs());
    let m = l - c / 2.0;
    let (r, g, b) = match (h / 60.0) as u32 {
        0 => (c, x, 0.0),
        1 => (x, c, 0.0),
        2 => (0.0, c, x),
        3 => (0.0, x, c),
        4 => (x, 0.0, c),
        _ => (c, 0.0, x),
    };
    let byte = |v: f32| ((v + m) * 255.0).round().clamp(0.0, 255.0) as u8;
    [byte(r), byte(g), byte(b)]
}

/// The eight shades Windows keeps in `Explorer\Accent\AccentPalette`, lightest first; index 3
/// is the accent itself.
pub fn accent_palette(accent: [u8; 3]) -> [[u8; 3]; 8] {
    let (h, s, l) = rgb_to_hsl(accent);
    let shade = |dl: f32| hsl_to_rgb(h, s, (l + dl).clamp(0.0, 1.0));
    [
        shade(0.30),
        shade(0.20),
        shade(0.10),
        accent,
        shade(-0.10),
        shade(-0.20),
        shade(-0.30),
        shade(-0.40),
    ]
}

/// `AccentPalette` as stored in the registry: RGBA bytes, alpha 0.
pub fn accent_palette_bytes(accent: [u8; 3]) -> [u8; 32] {
    let mut out = [0u8; 32];
    for (i, [r, g, b]) in accent_palette(accent).into_iter().enumerate() {
        out[i * 4..i * 4 + 3].copy_from_slice(&[r, g, b]);
    }
    out
}

/// `0xAABBGGRR` (the byte order of `AccentColorMenu`, `StartColorMenu`, DWM `AccentColor`).
pub fn abgr([r, g, b]: [u8; 3]) -> u32 {
    0xFF00_0000 | (u32::from(b) << 16) | (u32::from(g) << 8) | u32::from(r)
}

/// `0xAARRGGBB` (DWM `ColorizationColor` / `ColorizationAfterglow`).
pub fn argb([r, g, b]: [u8; 3], alpha: u8) -> u32 {
    (u32::from(alpha) << 24) | (u32::from(r) << 16) | (u32::from(g) << 8) | u32::from(b)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn we_colors_parse_as_fractions_or_bytes() {
        assert_eq!(
            parse_we_color("0.14902 0.45098 0.85098"),
            Some([38, 115, 217])
        );
        assert_eq!(parse_we_color("1 1 1"), Some([255, 255, 255]));
        assert_eq!(parse_we_color("0 0 0"), Some([0, 0, 0]));
        assert_eq!(parse_we_color(" 0.5, 0.5, 0.5 "), Some([128, 128, 128]));
        assert_eq!(parse_we_color("0.5 0.5"), None);
        assert_eq!(parse_we_color("red"), None);
        assert_eq!(parse_we_color("NaN 0 0"), None);
        // Out of the WE 0..=1 range is malformed, never clamped to a
        // black/bright accent: negatives, fractions above 1, byte-scale
        // values and huge values all reject.
        assert_eq!(parse_we_color("-0.5 0.5 0.5"), None);
        assert_eq!(parse_we_color("0.5 -1 0.5"), None);
        assert_eq!(parse_we_color("1.5 0 0"), None);
        assert_eq!(parse_we_color("255 128 0"), None);
        assert_eq!(parse_we_color("999 999 999"), None);
        assert_eq!(parse_we_color("inf 0 0"), None);
        // Trailing components past the first three are validated too:
        // out-of-range or non-finite values there reject the whole
        // color instead of being silently ignored (and broadcast).
        assert_eq!(parse_we_color("0.5 0.5 0.5 2"), None);
        assert_eq!(parse_we_color("0.5 0.5 0.5 -0.1"), None);
        assert_eq!(parse_we_color("0.5 0.5 0.5 NaN"), None);
        assert_eq!(parse_we_color("0.5 0.5 0.5 inf"), None);
        assert_eq!(parse_we_color("0.5 0.5 0.5 999"), None);
        // Well-formed trailing components do not affect the color.
        assert_eq!(parse_we_color("0.5 0.5 0.5 0.9"), Some([128, 128, 128]));
    }

    #[test]
    fn palette_runs_light_to_dark_around_the_accent() {
        let accent = [38, 115, 217];
        let p = accent_palette(accent);
        assert_eq!(p[3], accent);
        let lum = |[r, g, b]: [u8; 3]| u32::from(r) + u32::from(g) + u32::from(b);
        for pair in p.windows(2) {
            assert!(lum(pair[0]) >= lum(pair[1]), "{p:?}");
        }
        let bytes = accent_palette_bytes(accent);
        assert_eq!(&bytes[12..16], &[38, 115, 217, 0]);
        // Grays stay gray.
        assert!(accent_palette([128, 128, 128])
            .iter()
            .all(|[r, g, b]| r == g && g == b));
    }

    #[test]
    fn palette_covers_every_hue_branch() {
        // Slice-97.7: exact pure-hue palettes, one per `rgb_to_hsl` hue
        // branch × `hsl_to_rgb` sector. Pure hues are HSL (h, s=1,
        // l=0.5), so every shade is a lightness offset of the same hue:
        // l .8/.7/.6/.5/.4/.3/.2/.1 give channel pairs (255,153),
        // (255,102), (255,51), accent, (204,0), (153,0), (102,0), (51,0)
        // arranged by sector.
        // Red: hue 0 (`max == r`, rem-euclid of 0), sector 0.
        assert_eq!(
            accent_palette([255, 0, 0]),
            [
                [255, 153, 153],
                [255, 102, 102],
                [255, 51, 51],
                [255, 0, 0],
                [204, 0, 0],
                [153, 0, 0],
                [102, 0, 0],
                [51, 0, 0],
            ]
        );
        // Yellow: hue 60 (`max == r` wins the r=g tie), sector 1.
        assert_eq!(
            accent_palette([255, 255, 0]),
            [
                [255, 255, 153],
                [255, 255, 102],
                [255, 255, 51],
                [255, 255, 0],
                [204, 204, 0],
                [153, 153, 0],
                [102, 102, 0],
                [51, 51, 0],
            ]
        );
        // Green: hue 120 (`max == g`), sector 2.
        assert_eq!(
            accent_palette([0, 255, 0]),
            [
                [153, 255, 153],
                [102, 255, 102],
                [51, 255, 51],
                [0, 255, 0],
                [0, 204, 0],
                [0, 153, 0],
                [0, 102, 0],
                [0, 51, 0],
            ]
        );
        // Cyan: hue 180 (`max == g` wins the g=b tie), sector 3.
        assert_eq!(
            accent_palette([0, 255, 255]),
            [
                [153, 255, 255],
                [102, 255, 255],
                [51, 255, 255],
                [0, 255, 255],
                [0, 204, 204],
                [0, 153, 153],
                [0, 102, 102],
                [0, 51, 51],
            ]
        );
        // Blue: hue 240 (`max == b`), sector 4.
        assert_eq!(
            accent_palette([0, 0, 255]),
            [
                [153, 153, 255],
                [102, 102, 255],
                [51, 51, 255],
                [0, 0, 255],
                [0, 0, 204],
                [0, 0, 153],
                [0, 0, 102],
                [0, 0, 51],
            ]
        );
        // Magenta: hue 300 (`max == r` with a negative (g-b)/d wrapped
        // by rem-euclid to 5), sector 5 (the fallback arm).
        assert_eq!(
            accent_palette([255, 0, 255]),
            [
                [255, 153, 255],
                [255, 102, 255],
                [255, 51, 255],
                [255, 0, 255],
                [204, 0, 204],
                [153, 0, 153],
                [102, 0, 102],
                [51, 0, 51],
            ]
        );
    }

    #[test]
    fn hue_branches_and_sectors_round_trip() {
        // `rgb_to_hsl` branch values (slice-97.7 overlap with the palette
        // test above, at the conversion level): each max-channel branch
        // and the gray (d == 0) branch.
        let hue_of = |rgb: [u8; 3]| rgb_to_hsl(rgb).0;
        assert_eq!(hue_of([255, 0, 0]), 0.0);
        assert_eq!(hue_of([255, 255, 0]), 60.0);
        assert_eq!(hue_of([0, 255, 0]), 120.0);
        assert_eq!(hue_of([0, 255, 255]), 180.0);
        assert_eq!(hue_of([0, 0, 255]), 240.0);
        assert_eq!(hue_of([255, 0, 255]), 300.0);
        // Non-tie fractional hues in the `max == r` (positive and
        // wrapped-negative) and `max == g` branches.
        let orange_hue = hue_of([255, 128, 0]);
        assert!((orange_hue - 30.117_647).abs() < 0.001, "{orange_hue}");
        let rose_hue = hue_of([255, 0, 128]);
        assert!((rose_hue - 329.882_35).abs() < 0.001, "{rose_hue}");
        let spring_hue = hue_of([0, 255, 128]);
        assert!((spring_hue - 150.117_65).abs() < 0.001, "{spring_hue}");
        // Gray: d == 0 branch returns hue/saturation 0 with l = value.
        let (h, s, l) = rgb_to_hsl([128, 128, 128]);
        assert_eq!((h, s), (0.0, 0.0));
        assert!((l - 128.0 / 255.0).abs() < 1e-6, "{l}");
        // `hsl_to_rgb` sectors 0-5 plus the 360 fallback arm (wraps to
        // red via the `_` arm) and a fractional sector-0 hue (x = c/2).
        assert_eq!(hsl_to_rgb(0.0, 1.0, 0.5), [255, 0, 0]);
        assert_eq!(hsl_to_rgb(60.0, 1.0, 0.5), [255, 255, 0]);
        assert_eq!(hsl_to_rgb(120.0, 1.0, 0.5), [0, 255, 0]);
        assert_eq!(hsl_to_rgb(180.0, 1.0, 0.5), [0, 255, 255]);
        assert_eq!(hsl_to_rgb(240.0, 1.0, 0.5), [0, 0, 255]);
        assert_eq!(hsl_to_rgb(300.0, 1.0, 0.5), [255, 0, 255]);
        assert_eq!(hsl_to_rgb(360.0, 1.0, 0.5), [255, 0, 0]);
        assert_eq!(hsl_to_rgb(30.0, 1.0, 0.5), [255, 128, 0]);
        // Zero saturation collapses every sector to the same gray.
        assert_eq!(hsl_to_rgb(200.0, 0.0, 0.5), [128, 128, 128]);
    }

    #[test]
    fn registry_byte_orders() {
        assert_eq!(abgr([0x11, 0x22, 0x33]), 0xFF33_2211);
        assert_eq!(argb([0x11, 0x22, 0x33], 0xC4), 0xC411_2233);
    }
}
