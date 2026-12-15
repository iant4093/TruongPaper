//! 4-layer Virtual File System (`WeVirtualFileSystem`, spec section 2.1).
//!
//! Resolution order: (1) loose `<wallpaper_dir>/<path>`, (2) `scene.pkg`, (3) `gifscene.pkg`,
//! (4) `<core_assets_dir>/<path>` (`we_core_assets/assets/`), then the app's own bundled
//! clean-room core assets (`resources/core-assets/assets/`, see [`set_bundled_assets_dir`]),
//! then built-in virtual files.

use crate::binary::{normalize_pkg_key, parse_pkg_index, PkgArchive};
use memmap2::Mmap;
use std::collections::HashMap;
use std::fs::File;
use std::io::{Cursor, Error, ErrorKind, Read, Result as IoResult, Seek, SeekFrom};
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

static BUNDLED_ASSETS_DIR: OnceLock<PathBuf> = OnceLock::new();

/// Reserved root name of the built-in video player page: a wallpaper shipping a file of
/// this name must never shadow the host page, so [`WeVirtualFileSystem::open_asset`]
/// consults the built-in layer FIRST for exactly this (collapsed, case-insensitive)
/// root segment. Mirrors the renderer's `VIDEO_HOST_PAGE` predicate (the renderer
/// crate owns the URL form; this crate cannot depend on it).
pub const RESERVED_VIDEO_HOST_PAGE: &str = "__video_host__.html";

/// Registers the app's bundled core-assets tree (our own implementations of the stock effects and
/// shader headers). Every [`WeVirtualFileSystem`] mounted afterwards falls back to it when a file is
/// in neither the wallpaper nor the real Wallpaper Engine core assets. First call wins.
pub fn set_bundled_assets_dir(dir: PathBuf) {
    let _ = BUNDLED_ASSETS_DIR.set(dir);
}

/// The directory registered with [`set_bundled_assets_dir`], if any.
pub fn bundled_assets_dir() -> Option<&'static Path> {
    BUNDLED_ASSETS_DIR.get().map(PathBuf::as_path)
}

/// Packages up to this size are copied into owned memory at mount: an externally truncated
/// mmap-backed file would SIGBUS on access, while an owned buffer cannot fault that way.
/// Larger packages keep the zero-copy mmap (their size essentially excludes casual truncation
/// mid-session, and copying a multi-gigabyte archive into RAM would be worse).
const OWNED_PKG_MAX_BYTES: u64 = 256 * 1024 * 1024;

enum PkgBacking {
    Mmap(Mmap),
    Owned(Vec<u8>),
}

impl PkgBacking {
    fn as_slice(&self) -> &[u8] {
        match self {
            PkgBacking::Mmap(mmap) => &mmap[..],
            PkgBacking::Owned(bytes) => bytes,
        }
    }
}

/// A `.pkg` plus its parsed index. Small packages are owned in memory; large ones are mapped.
/// Entry reads are zero-copy slices of the backing.
pub struct MappedPkg {
    backing: PkgBacking,
    pub index: PkgArchive,
}

impl MappedPkg {
    pub fn open(path: &Path) -> IoResult<Self> {
        let file = open_regular_file(path)?;
        Self::from_file(file)
    }

    /// Builds from an already-open regular file (e.g. obtained through the contained open).
    fn from_file(mut file: File) -> IoResult<Self> {
        let len = file.metadata()?.len();
        // Bounded owned read: the metadata length only picks the branch,
        // so a file GROWING past the cap during `read_to_end` would
        // allocate past 256 MiB (OOM) instead of taking the mmap path.
        // `take(cap + 1)` bounds the copy by bytes actually read; if the
        // take saturates (file grew beyond the cap mid-read) fall back
        // to mmap, and if the length changed under the read at all
        // (grew but stayed under the cap, or shrank) fail closed rather
        // than trust a torn snapshot.
        let owned = if len <= OWNED_PKG_MAX_BYTES {
            let mut bytes = Vec::with_capacity(len as usize);
            file.by_ref()
                .take(OWNED_PKG_MAX_BYTES + 1)
                .read_to_end(&mut bytes)?;
            if bytes.len() as u64 > OWNED_PKG_MAX_BYTES {
                None
            } else if file.metadata()?.len() != len || bytes.len() as u64 != len {
                return Err(Error::new(
                    ErrorKind::InvalidData,
                    "package changed size while reading",
                ));
            } else {
                Some(bytes)
            }
        } else {
            None
        };
        let backing = if let Some(bytes) = owned {
            PkgBacking::Owned(bytes)
        } else {
            // SAFETY: the mapping is read-only; the file handle is consumed by the mapping
            // wrapper on Windows and may be dropped on Unix without unmapping.
            PkgBacking::Mmap(unsafe { Mmap::map(&file)? })
        };
        // Fail closed when the file changed size since the initial
        // metadata (grow/shrink-stabilize torn snapshot): the backing
        // may mix bytes from before and after the change even when its
        // own length looks self-consistent.
        if file.metadata()?.len() != len {
            return Err(Error::new(
                ErrorKind::InvalidData,
                "package changed size while reading",
            ));
        }
        let mut cursor = Cursor::new(backing.as_slice());
        let index = parse_pkg_index(&mut cursor)?;
        Ok(Self { backing, index })
    }

    /// Zero-copy slice of the entry body. `virtual_path` must already be `/`-separated; lookup is
    /// case-insensitive.
    pub fn read_entry(&self, virtual_path: &str) -> Option<&[u8]> {
        // Same normalization the index was built with: lower-case plus `./`/empty
        // segment collapse (and backslash separators), not lowercasing alone.
        let entry = self.index.entries.get(&normalize_pkg_key(virtual_path))?;
        let end = entry.offset.checked_add(entry.length)?;
        self.backing.as_slice().get(entry.offset..end)
    }
}

/// Unicode case-fold for reserved-name matching: full lowercase mapping plus the
/// folds `to_lowercase` alone misses for ASCII text — `ſ` (U+017F, folds to `s`
/// only via uppercase), the Kelvin sign `K` (U+212A → `k`), dotless `ı`
/// (U+0131 → `i`; lowercase leaves it unchanged, so `__vıdeo…` spellings must be
/// mapped explicitly), and dotted `İ` (U+0130, whose lowercase is `i` + combining
/// dot and would never equal plain `i`). ASCII-only `eq_ignore_ascii_case`
/// rejects none of these spellings, so a wallpaper file named with one could
/// shadow the reserved builtin.
/// Compatibility fold for a single char whose compatibility decomposition
/// is exactly one ASCII letter/digit: circled alphanumerics
/// (`ⓥ`→`v`, `①`→`1`), modifier/superscript/subscript small letters
/// (`ᵥ`→`v`, `ₕ`→`h`, `ᴬ`→`a`), and the like. Layers that NFKC-fold a
/// name (or render it through a compatibility-normalizing filesystem/zip
/// layer) see the ASCII letter; a DOS/reserved check that only folds case
/// misses the spelling entirely (`COM①`, `__ᵥideo…`).
/// Mathematical alphanumeric folds (U+1D400–1D7FF): thirteen styles, each
/// a capital run (26) followed by a small run (26) at the starts below,
/// minus the unassigned holes (where a pre-existing letterlike char
/// carries the letter instead — those are folded explicitly in
/// `compat_fold`'s letterlike singles). Digits are five contiguous runs
/// of ten starting at U+1D7CE.
fn math_alnum_fold(cp: u32) -> Option<char> {
    const CAP_STARTS: [u32; 13] = [
        0x1D400, 0x1D434, 0x1D468, 0x1D49C, 0x1D4D0, 0x1D504, 0x1D538, 0x1D56C, 0x1D5A0, 0x1D5D4,
        0x1D608, 0x1D63C, 0x1D670,
    ];
    const HOLES: [u32; 24] = [
        0x1D455, 0x1D49D, 0x1D4A0, 0x1D4A1, 0x1D4A3, 0x1D4A4, 0x1D4A7, 0x1D4A8, 0x1D4AD, 0x1D4BA,
        0x1D4BC, 0x1D4C4, 0x1D506, 0x1D50B, 0x1D50C, 0x1D515, 0x1D51D, 0x1D53A, 0x1D53F, 0x1D545,
        0x1D547, 0x1D548, 0x1D549, 0x1D551,
    ];
    if HOLES.contains(&cp) {
        return None;
    }
    for &start in &CAP_STARTS {
        if (start..start + 26).contains(&cp) {
            return char::from_u32(cp - start + 'a' as u32);
        }
        if (start + 26..start + 52).contains(&cp) {
            return char::from_u32(cp - (start + 26) + 'a' as u32);
        }
    }
    None
}

fn compat_fold(c: char) -> Option<char> {
    let cp = c as u32;
    let folded = match cp {
        0x24B6..=0x24CF => char::from_u32(cp - 0x24B6 + 'a' as u32)?,
        0x24D0..=0x24E9 => char::from_u32(cp - 0x24D0 + 'a' as u32)?,
        0x2460..=0x2468 => char::from_digit(cp - 0x2460 + 1, 10)?,
        // Parenthesized digits (⑴-⑼) and digit full stops (⒈-⒐).
        0x2474..=0x247C => char::from_digit(cp - 0x2474 + 1, 10)?,
        0x2488..=0x2490 => char::from_digit(cp - 0x2488 + 1, 10)?,
        // Parenthesized latin small letters (⒜-⒵).
        0x249C..=0x24B5 => char::from_u32(cp - 0x249C + 'a' as u32)?,
        0x24EA | 0x24FF => '0',
        // Double-circled digits 1-9 and the dingbat circled / negative
        // circled / circled-sans digit runs 1-9 (their tens are multi-char,
        // in `compat_fold_str`): styles with no NFKC decomposition still
        // fold to the digit by position.
        0x24F5..=0x24FD => char::from_digit(cp - 0x24F5 + 1, 10)?,
        0x2776..=0x277E => char::from_digit(cp - 0x2776 + 1, 10)?,
        0x2780..=0x2788 => char::from_digit(cp - 0x2780 + 1, 10)?,
        0x278A..=0x2792 => char::from_digit(cp - 0x278A + 1, 10)?,
        // Fractions and over-slashes fold to '/': a folded segment then
        // carries a hidden separator (`a½b` is `a/b` to folding layers
        // and is rejected as such by the sanitizer). Includes the
        // fraction/division slashes themselves and the square units
        // whose expansion contains an over-slash (m∕s, rad∕s, C∕kg, …).
        0x00BC..=0x00BE
        | 0x2150..=0x215F
        | 0x2044
        | 0x2215
        | 0x2189
        | 0x33A7
        | 0x33A8
        | 0x33AE
        | 0x33AF
        | 0x33C6
        | 0x33DE
        | 0x33DF
        // Remaining solidus skeletons (UTS #39 single-codepoint '/'
        // skeletons): Philippine punctuation, caret insertion point, box
        // diagonal, mathematical rising diagonal, big solidus, musical
        // notation symbol, vertical kana repeat upper half, fullwidth and
        // halfwidth solidus, plus the remaining confusables.txt entries
        // whose skeleton is exactly '/' (2CC6/2CC7, 2F03, 30CE, 31D2/31D3,
        // 4E3F) and 29F6, whose skeleton is '/' + combining macron (the
        // folded segment still carries the hidden separator).
        | 0x1735
        | 0x2041
        | 0x2571
        | 0x27CB
        | 0x29F6
        | 0x29F8
        | 0x1D23A
        | 0x3033
        | 0x2CC6
        | 0x2CC7
        | 0x2F03
        | 0x30CE
        | 0x31D2
        | 0x31D3
        | 0x4E3F
        | 0xFF0F
        | 0xFF89 => '/',
        // Reverse-solidus skeletons (UTS #39 single-codepoint '\\'
        // skeletons): set minus, box back-diagonal, mathematical falling
        // diagonal, reverse solidus operator, big reverse solidus,
        // musical notation symbols, small/fullwidth reverse solidus, plus
        // the remaining confusables.txt entries whose skeleton is exactly
        // '\\' (2F02, 31D4, 4E36), and 29F7 (reverse solidus with
        // horizontal stroke, skeleton '\\' + combining stroke overlay —
        // the folded segment still carries the hidden separator).
        0x2216 | 0x2572 | 0x27CD | 0x29F5 | 0x29F7 | 0x29F9 | 0x2F02 | 0x31D4 | 0x4E36 | 0xFE68
        | 0xFF3C | 0x1D20F | 0x1D23B => '\\',
        // Tilde skeletons (UTS #39 single-codepoint '~' skeletons):
        // swung dash, wave dash, small tilde, Greek perispomeni, fullwidth
        // tilde, tilde operator.
        0x2053 | 0x301C | 0x02DC | 0x1FC0 | 0xFF5E | 0x223C => '~',
        // Script capital P / estimated symbol: NFKC single letters.
        0x2118 => 'p',
        0x212E => 'e',
        // Negative-circled (🅐-🅩) and negative-squared (🅰-🆉) capitals.
        0x1F150..=0x1F169 => char::from_u32(cp - 0x1F150 + 'a' as u32)?,
        0x1F170..=0x1F189 => char::from_u32(cp - 0x1F170 + 'a' as u32)?,
        // Mathematical alphanumerics (letters per style above; digits
        // U+1D7CE–U+1D7FF repeat 0-9 every ten).
        0x1D400..=0x1D6A3 => math_alnum_fold(cp)?,
        0x1D7CE..=0x1D7FF => char::from_digit((cp - 0x1D7CE) % 10, 10)?,
        // Squared latin capitals (🄰-🅉).
        0x1F130..=0x1F149 => char::from_u32(cp - 0x1F130 + 'a' as u32)?,
        // Parenthesized latin capitals, enclosed supplement (🄐-🄩):
        // parens dropped exactly like the BMP parenthesized letters.
        0x1F110..=0x1F129 => char::from_u32(cp - 0x1F110 + 'a' as u32)?,
        // Circled italic latin capitals (only C and R exist).
        0x1F12B => 'c',
        0x1F12C => 'r',
        // Tortoise-shell bracketed S (🄪) drops its brackets; the dingbat
        // circled/negative-circled digit zeros (🄋/🄌) and the circled
        // zero with slash (🄍) fold to `0` like the other enclosed digit
        // styles.
        0x1F12A => 's',
        0x1F10B | 0x1F10C | 0x1F10D => '0',
        // Crossed negative-squared P (🆊) and squared small d (🆥): the
        // enclosed-supplement singles with no range-mates above.
        0x1F18A => 'p',
        0x1F1A5 => 'd',
        // Regional indicator symbols A-Z fold to their letters.
        0x1F1E6..=0x1F1FF => char::from_u32(cp - 0x1F1E6 + 'a' as u32)?,
        // Outlined capitals + digits (U+1CCD6–U+1CCF9, contiguous).
        0x1CCD6..=0x1CCEF => char::from_u32(cp - 0x1CCD6 + 'a' as u32)?,
        0x1CCF0..=0x1CCF9 => char::from_digit(cp - 0x1CCF0, 10)?,
        // Segmented digits (🯰-🯹).
        0x1FBF0..=0x1FBF9 => char::from_digit(cp - 0x1FBF0, 10)?,
        // Small low-line forms fold to `_` (ﹳ/ﹴ/﹎/﹏, joining FE4D in
        // the callers' explicit arms), plus the UTS #39 low-line skeletons
        // Arabic tatweel (U+0640), NKO lajanyalan (U+07FA), fullwidth low
        // line (FF3F), the Egyptian hieroglyph skeleton (U+145C1), and
        // the modifier letter low macron (U+02CD) / undertie (U+203F)
        // low-line skeletons, whose spacing forms are underscore-shaped.
        0xFE33 | 0xFE34 | 0xFE4D | 0xFE4E | 0xFE4F | 0x0640 | 0x07FA | 0xFF3F | 0x145C1 | 0x02CD
        | 0x203F => '_',
        // Dollar skeletons (UTS #39): Armenian dram sign (0586) and the
        // small dollar sign (FE69); fullwidth forms ride the FF01–FF5E
        // arms in the callers.
        0x0586 | 0xFE69 => '$',
        // Comma forms fold to ASCII `,`: vertical/small commas and the
        // ideographic commas (FE11/FE51/U+3001/U+FF64) that DOS layers
        // treat as comma junk, plus the remaining UTS #39 comma skeletons
        // (cedilla 00B8, Arabic marks 060D/066B, low-9 quote 201A, 2E12,
        // A4F9, 16F53; fullwidth FF0C rides the callers' FF arms).
        0xFE10 | 0xFE50 | 0xFE11 | 0xFE51 | 0x3001 | 0xFF64 | 0x00B8 | 0x060D | 0x066B | 0x201A
        | 0x2E12 | 0xA4F9 | 0x16F53 | 0xFF0C => ',',
        // Vertical ideographic full stop folds to `.`, plus the
        // remaining UTS #39 single-codepoint '.' skeletons: Syriac
        // supralinear/sublinear full stops, Arabic-indic zero digits,
        // the musical augmentation dot, Meetei lum iyek, Vai full stop,
        // the Lisu tone mya ti, the Kharoshthi punctuation dot and the
        // Indic siyaq fraction half (all `002E` in confusables.txt).
        0xFE12 | 0x0701 | 0x0702 | 0x0660 | 0x06F0 | 0x1D16D | 0xABEC | 0xA60E | 0xA4F8
        | 0x10A50 | 0x1ECAE => '.',
        _ => match c {
            '\u{1D2C}' => 'a',
            '\u{1D2E}' => 'b',
            '\u{1D30}' => 'd',
            '\u{1D31}' => 'e',
            '\u{1D33}' => 'g',
            '\u{1D34}' => 'h',
            '\u{1D35}' => 'i',
            '\u{1D36}' => 'j',
            '\u{1D37}' => 'k',
            '\u{1D38}' => 'l',
            '\u{1D39}' => 'm',
            '\u{1D3A}' => 'n',
            '\u{1D3C}' => 'o',
            '\u{1D3E}' => 'p',
            '\u{1D3F}' => 'r',
            '\u{1D40}' => 't',
            '\u{1D41}' => 'u',
            '\u{1D42}' => 'w',
            '\u{1D43}' => 'a',
            '\u{1D47}' => 'b',
            '\u{1D48}' => 'd',
            '\u{1D49}' => 'e',
            '\u{1D4D}' => 'g',
            '\u{1D4F}' => 'k',
            '\u{1D50}' => 'm',
            '\u{1D52}' => 'o',
            '\u{1D56}' => 'p',
            '\u{1D57}' => 't',
            '\u{1D58}' => 'u',
            '\u{1D5B}' => 'v',
            '\u{1D62}' => 'i',
            '\u{1D63}' => 'r',
            '\u{1D64}' => 'u',
            '\u{1D65}' => 'v',
            '\u{1D9C}' => 'c',
            '\u{1DA0}' => 'f',
            '\u{207F}' => 'n',
            '\u{2090}' => 'a',
            '\u{2091}' => 'e',
            '\u{2092}' => 'o',
            '\u{2093}' => 'x',
            '\u{2095}' => 'h',
            '\u{2096}' => 'k',
            '\u{2097}' => 'l',
            '\u{2098}' => 'm',
            '\u{2099}' => 'n',
            '\u{209A}' => 'p',
            '\u{209B}' => 's',
            '\u{209C}' => 't',
            '\u{02B0}' => 'h',
            '\u{02B2}' => 'j',
            '\u{02B3}' => 'r',
            '\u{02B7}' => 'w',
            '\u{02B8}' => 'y',
            '\u{02E1}' => 'l',
            '\u{02E2}' => 's',
            '\u{02E3}' => 'x',
            '\u{1DBB}' => 'z',
            // Feminine/masculine ordinal indicators (ª/º).
            '\u{00AA}' => 'a',
            '\u{00BA}' => 'o',
            // Single-letter roman numerals (upper + small): the only
            // roman forms with a one-letter compatibility decomposition
            // (multi-letter forms like Ⅻ cannot fold to one char).
            '\u{2160}' | '\u{2170}' => 'i',
            '\u{2164}' | '\u{2174}' => 'v',
            '\u{2169}' | '\u{2179}' => 'x',
            '\u{216C}' | '\u{217C}' => 'l',
            '\u{216D}' | '\u{217D}' => 'c',
            '\u{216E}' | '\u{217E}' => 'd',
            '\u{216F}' | '\u{217F}' => 'm',
            // Letterlike singles whose NFKC is one ASCII letter (the
            // slots the mathematical styles leave hole; incl. ℂℭℍℐℒℳℕ
            // ℙℚℝℤ, ℊℎℓℴ and the double-struck italic ⅅ-ⅉ).
            '\u{2102}' => 'c',
            '\u{210A}' => 'g',
            '\u{210B}' | '\u{210C}' | '\u{210D}' | '\u{210E}' => 'h',
            '\u{2110}' | '\u{2111}' => 'i',
            '\u{2112}' | '\u{2113}' => 'l',
            '\u{2115}' => 'n',
            '\u{2119}' => 'p',
            '\u{211A}' => 'q',
            '\u{211B}' | '\u{211C}' | '\u{211D}' => 'r',
            '\u{2124}' | '\u{2128}' => 'z',
            '\u{212A}' => 'k',
            '\u{212C}' => 'b',
            '\u{212D}' => 'c',
            '\u{212F}' => 'e',
            '\u{2130}' => 'e',
            '\u{2131}' => 'f',
            '\u{2133}' => 'm',
            '\u{2134}' => 'o',
            '\u{2139}' => 'i',
            '\u{2145}' | '\u{2146}' => 'd',
            '\u{2147}' => 'e',
            '\u{2148}' => 'i',
            '\u{2149}' => 'j',
            // Modifier capital letters and superscript i (꟱ꟲꟳꟴ, ꜝ, ⁱ):
            // NFKC to the plain ASCII letter.
            '\u{A7F1}' => 's',
            '\u{A7F2}' => 'c',
            '\u{A7F3}' => 'f',
            '\u{A7F4}' => 'q',
            '\u{2C7D}' => 'v',
            '\u{2C7C}' => 'j',
            '\u{107A5}' => 'q',
            '\u{2071}' => 'i',
            _ => return None,
        },
    };
    Some(folded)
}

/// String-returning compatibility fold: like [`compat_fold`] for
/// one-char results, plus the multi-char NFKC expansions a `char` cannot
/// hold — dot leaders (`‥`→`..`, `…`→`...`), the `st` ligatures
/// (FB05/FB06), multi-letter roman numerals (2161–216C / 2171–217C;
/// the one-letter forms stay in `compat_fold`), circled /
/// parenthesized tens and twenties (2469–2473, 247D–2487 → `10`..`20`,
/// parens dropped), digit full stops (2488–2490 / 2491–249B and the
/// enclosed-supplement 1F100–1F10A, whose dot/comma is KEPT: `⒈`→`1.`),
/// circled 21–50 (3251–325F / 32B1–32BF), `ff`–`ffl` ligatures,
/// IJ/LJ/NJ/DZ digraphs, enclosed CD/WZ/HV/MV/SD/SS/PPV/WC/MC/MD/MR/DJ,
/// and the square-block units range (3371–33FF ASCII expansions).
fn compat_fold_str(c: char) -> Option<String> {
    let cp = c as u32;
    if (0x2469..=0x2473).contains(&cp) {
        return Some((cp - 0x2469 + 10).to_string());
    }
    if (0x247D..=0x2487).contains(&cp) {
        return Some((cp - 0x247D + 10).to_string());
    }
    if (0x2491..=0x249B).contains(&cp) {
        return Some(format!("{}.", cp - 0x2491 + 10));
    }
    if (0x2488..=0x2490).contains(&cp) {
        return Some(format!("{}.", cp - 0x2488 + 1));
    }
    if cp == 0x1F100 {
        return Some("0.".to_string());
    }
    if (0x1F101..=0x1F10A).contains(&cp) {
        return Some(format!("{},", cp - 0x1F101));
    }
    if (0x3251..=0x325F).contains(&cp) {
        return Some((cp - 0x3251 + 21).to_string());
    }
    if (0x32B1..=0x32BF).contains(&cp) {
        return Some((cp - 0x32B1 + 36).to_string());
    }
    // Negative-circled eleven..twenty and the double-circled / dingbat
    // circled tens (multi-digit, so string form only).
    if (0x24EB..=0x24F4).contains(&cp) {
        return Some((cp - 0x24EB + 11).to_string());
    }
    if matches!(cp, 0x24FE | 0x277F | 0x2789 | 0x2793) {
        return Some("10".to_string());
    }
    let multi: &str = match c {
        '\u{2025}' | '\u{FE30}' => "..",
        '\u{2026}' | '\u{FE19}' => "...",
        '\u{FB05}' | '\u{FB06}' => "st",
        // Alphabetic ligatures (ﬀ-ﬄ) and the IJ/LJ/NJ/DZ digraphs.
        '\u{FB00}' => "ff",
        '\u{FB01}' => "fi",
        '\u{FB02}' => "fl",
        '\u{FB03}' => "ffi",
        '\u{FB04}' => "ffl",
        '\u{0132}' => "IJ",
        '\u{0133}' => "ij",
        '\u{01C7}' => "LJ",
        '\u{01C8}' => "Lj",
        '\u{01C9}' => "lj",
        '\u{01CA}' => "NJ",
        '\u{01CB}' => "Nj",
        '\u{01CC}' => "nj",
        '\u{01F1}' => "DZ",
        '\u{01F2}' => "Dz",
        '\u{01F3}' => "dz",
        // Letterlike multi-char: numero sign and trade mark.
        '\u{2116}' => "No",
        '\u{2122}' => "TM",
        // Account/care-of slash forms (a/c, a/s, c/o, c/u): the folded
        // segment carries a hidden '/' separator.
        '\u{2100}' => "a/c",
        '\u{2101}' => "a/s",
        '\u{2105}' => "c/o",
        '\u{2106}' => "c/u",
        // Multi-solidus skeletons (UTS #39): triple/double solidus and
        // double reverse-solidus operators fold to the repeated separator.
        '\u{2AFB}' => "///",
        '\u{2AFD}' => "//",
        '\u{244A}' => "\\\\",
        '\u{2CF9}' => "\\\\",
        // Double-colon-equal folds to the colon pair: a folded segment
        // carrying it is an ADS-style colon segment. The proportion
        // sign and squared four-dot punctuation carry the same `::`
        // skeleton (UTS #39).
        '\u{2A74}' | '\u{2237}' | '\u{2E2C}' => "::",
        // Colon-equals / equals-colon operators (UTS #39 skeletons
        // `:=` / `=:`): the folded segment carries a hidden ':'.
        '\u{2254}' => ":=",
        '\u{2255}' => "=:",
        // Rule-delayed skeleton is ':' + U+2192 (UTS #39): the folded
        // segment carries a hidden ':' (the arrow itself is kept, like
        // the other non-ASCII skeleton remainders).
        '\u{29F4}' => ":\u{2192}",
        // Reverse-solidus preceding subset: skeleton starts with '\'
        // (UTS #39 skeleton `\` + U+1455 remainder) — the ASCII '\'
        // alone carries the hidden separator.
        '\u{27C8}' => "\\",
        // Superset preceding solidus: skeleton ends with '/'
        // (UTS #39 skeleton U+1450 + `/`) — the ASCII '/' alone carries
        // the hidden separator.
        '\u{27C9}' => "/",
        // Per-mille family (UTS #39 skeletons `°/₀₀` / `°/₀₀₀`, solidus
        // included): map to the ASCII percent form carrying that '/'
        // (Arabic-Indic per-mille spellings share the skeletons).
        '\u{2030}' | '\u{0609}' => "%/00",
        '\u{2031}' | '\u{060A}' => "%/000",
        // Percent-sign slash skeletons (UTS #39): Arabic-Indic percent,
        // commercial minus, small percent and fullwidth percent all
        // carry a '/' in their skeleton, so the fold is "%/" — never a
        // bare `%` (the FF05 arm here only fires for callers that reach
        // `compat_fold_str`; `fold_str` has its own pre-FF arm below so
        // the fullwidth range arm cannot win with a bare '%').
        '\u{066A}' | '\u{2052}' | '\u{FE6A}' | '\u{FF05}' => "%/",
        // Lisu tone marks with multi-dot skeletons (UTS #39): a folded
        // segment carries a hidden `..` traversal or `.,` junk pair.
        '\u{A4FA}' => "..",
        '\u{A4FB}' => ".,",
        // Lisu tone mark whose skeleton ends in '.': the "-." ending
        // keeps a trailing-dot rejection able to catch a segment
        // ending in this mark.
        '\u{A4FE}' => "-.",
        // ASCII multi-letter units.
        '\u{20A8}' => "Rs",
        '\u{2120}' => "SM",
        '\u{2121}' => "TEL",
        '\u{213B}' => "FAX",
        '\u{3250}' => "PTE",
        '\u{32CC}' => "Hg",
        '\u{32CD}' => "erg",
        '\u{32CE}' => "eV",
        '\u{32CF}' => "LTD",
        // Enclosed two/three-letter signs (supplement): circled CD/WZ,
        // squared HV/MV/SD/SS/PPV/WC, raised MC/MD/MR, square DJ.
        '\u{1F12D}' => "CD",
        '\u{1F12E}' => "WZ",
        '\u{1F14A}' => "HV",
        '\u{1F14B}' => "MV",
        '\u{1F14C}' => "SD",
        '\u{1F14D}' => "SS",
        '\u{1F14E}' => "PPV",
        '\u{1F14F}' => "WC",
        '\u{1F16A}' => "MC",
        '\u{1F16B}' => "MD",
        '\u{1F16C}' => "MR",
        '\u{1F190}' => "DJ",
        // Square-block units (3371–33FF): every ASCII NFKC expansion in
        // the range (㏚→PR, ㏌→in, ㍳→AU, ㎡→m2, ㎥→m3, ㎖→ml, …).
        '\u{3371}' => "hPa",
        '\u{3372}' => "da",
        '\u{3373}' => "AU",
        '\u{3374}' => "bar",
        '\u{3375}' => "oV",
        '\u{3376}' => "pc",
        '\u{3377}' => "dm",
        '\u{3378}' => "dm2",
        '\u{3379}' => "dm3",
        '\u{337A}' => "IU",
        '\u{3380}' => "pA",
        '\u{3381}' => "nA",
        '\u{3383}' => "mA",
        '\u{3384}' => "kA",
        '\u{3385}' => "KB",
        '\u{3386}' => "MB",
        '\u{3387}' => "GB",
        '\u{3388}' => "cal",
        '\u{3389}' => "kcal",
        '\u{338A}' => "pF",
        '\u{338B}' => "nF",
        '\u{338E}' => "mg",
        '\u{338F}' => "kg",
        '\u{3390}' => "Hz",
        '\u{3391}' => "kHz",
        '\u{3392}' => "MHz",
        '\u{3393}' => "GHz",
        '\u{3394}' => "THz",
        '\u{3396}' => "ml",
        '\u{3397}' => "dl",
        '\u{3398}' => "kl",
        '\u{3399}' => "fm",
        '\u{339A}' => "nm",
        '\u{339C}' => "mm",
        '\u{339D}' => "cm",
        '\u{339E}' => "km",
        '\u{339F}' => "mm2",
        '\u{33A0}' => "cm2",
        '\u{33A1}' => "m2",
        '\u{33A2}' => "km2",
        '\u{33A3}' => "mm3",
        '\u{33A4}' => "cm3",
        '\u{33A5}' => "m3",
        '\u{33A6}' => "km3",
        '\u{33A9}' => "Pa",
        '\u{33AA}' => "kPa",
        '\u{33AB}' => "MPa",
        '\u{33AC}' => "GPa",
        '\u{33AD}' => "rad",
        '\u{33B0}' => "ps",
        '\u{33B1}' => "ns",
        '\u{33B3}' => "ms",
        '\u{33B4}' => "pV",
        '\u{33B5}' => "nV",
        '\u{33B7}' => "mV",
        '\u{33B8}' => "kV",
        '\u{33B9}' => "MV",
        '\u{33BA}' => "pW",
        '\u{33BB}' => "nW",
        '\u{33BD}' => "mW",
        '\u{33BE}' => "kW",
        '\u{33BF}' => "MW",
        '\u{33C2}' => "a.m.",
        '\u{33C3}' => "Bq",
        '\u{33C4}' => "cc",
        '\u{33C5}' => "cd",
        '\u{33C7}' => "Co.",
        '\u{33C8}' => "dB",
        '\u{33C9}' => "Gy",
        '\u{33CA}' => "ha",
        '\u{33CB}' => "HP",
        '\u{33CC}' => "in",
        '\u{33CD}' => "KK",
        '\u{33CE}' => "KM",
        '\u{33CF}' => "kt",
        '\u{33D0}' => "lm",
        '\u{33D1}' => "ln",
        '\u{33D2}' => "log",
        '\u{33D3}' => "lx",
        '\u{33D4}' => "mb",
        '\u{33D5}' => "mil",
        '\u{33D6}' => "mol",
        '\u{33D7}' => "PH",
        '\u{33D8}' => "p.m.",
        '\u{33D9}' => "PPM",
        '\u{33DA}' => "PR",
        '\u{33DB}' => "sr",
        '\u{33DC}' => "Sv",
        '\u{33DD}' => "Wb",
        '\u{33FF}' => "gal",
        '\u{2161}' => "II",
        '\u{2162}' => "III",
        '\u{2163}' => "IV",
        '\u{2165}' => "VI",
        '\u{2166}' => "VII",
        '\u{2167}' => "VIII",
        '\u{2168}' => "IX",
        '\u{216A}' => "XI",
        '\u{216B}' => "XII",
        '\u{2171}' => "ii",
        '\u{2172}' => "iii",
        '\u{2173}' => "iv",
        '\u{2175}' => "vi",
        '\u{2176}' => "vii",
        '\u{2177}' => "viii",
        '\u{2178}' => "ix",
        '\u{217A}' => "xi",
        '\u{217B}' => "xii",
        _ => return compat_fold(c).map(|ch| ch.to_string()),
    };
    Some(multi.to_string())
}

/// Unicode case-fold for reserved-name matching (see the `compat_fold`
/// note above): full lowercase plus the folds `to_lowercase` misses
/// (ſ→s, K→k, ı→i, İ→i incl. the decomposed sequence, fullwidth ASCII,
/// super/subscript digits, dot-like full stops, small presentation
/// forms, Zs spaces, and one-char compatibility letters/digits) plus the
/// multi-char expansions of [`compat_fold_str`] and the extra whitespace
/// folds (VT/FF/NEL/U+2028/U+2029 → space; U+FEFF deletes like the other
/// Default_Ignorable code points below, so an internal FEFF cannot keep a
/// reserved name or DOS stem from folding to itself).
/// Public so other crates (the renderer's reserved-name predicate) can
/// share exactly this fold instead of drifting.
/// Strip `i`/`I` + U+0307 (combining dot above) sequences in one
/// linear pass, building the output String once: a dot is dropped
/// whenever the last emitted char is the folded `i`, which also removes
/// STACKED dots (`i` + U+0307 × N — a single `str::replace` pass is NOT
/// enough there, since its match consumes the `i` and one dot and
/// leaves `i` + N-1 dots as residue) without rescanning the whole
/// string per dot. `I` followed by a dot folds to plain `i` (the
/// replace semantics this replaces); a dot after any other char is
/// kept verbatim.
fn strip_combining_dot_above(s: &str) -> String {
    if !s.contains('\u{0307}') {
        return s.to_string();
    }
    let mut out = String::with_capacity(s.len());
    let mut prev: Option<char> = None;
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            'i' => {
                out.push('i');
                prev = Some('i');
            }
            'I' if chars.peek() == Some(&'\u{0307}') => {
                out.push('i');
                prev = Some('i');
            }
            '\u{0307}' if prev == Some('i') => {
                // Dropped: `prev` stays `i`, so stacked dots drop too.
            }
            _ => {
                out.push(c);
                prev = Some(c);
            }
        }
    }
    out
}

pub fn fold_str(s: &str) -> String {
    // Decomposed dotted capital I (`i` + U+0307 combining dot above, the
    // canonical decomposition of `İ`) folds to plain `i` before the
    // per-char mapping, which cannot see the sequence.
    let decomp = strip_combining_dot_above(s);
    let folded: String = decomp
        .chars()
        .flat_map(|c| match c {
            'ſ' => 's'.to_lowercase().collect::<Vec<_>>(),
            // Fullwidth percent BEFORE the FF01–FF5E range arm below:
            // its UTS #39 skeleton is "%/" (slash-bearing), not the
            // bare '%' the range arm would produce. The other percent
            // slash skeletons (066A/2052/FE6A) reach the same "%/" form
            // via `compat_fold_str`.
            '\u{FF05}' => "%/".chars().collect::<Vec<_>>(),
            '\u{ff01}'..='\u{ff5e}' => char::from_u32(c as u32 - 0xfee0)
                .unwrap_or(c)
                .to_lowercase()
                .collect::<Vec<_>>(),
            '\u{0131}' => 'i'.to_lowercase().collect::<Vec<_>>(),
            '\u{0130}' => 'i'.to_lowercase().collect::<Vec<_>>(),
            '\u{212a}' => 'k'.to_lowercase().collect::<Vec<_>>(),
            // Superscript/subscript digits fold to ASCII digits (an
            // `__vide~₁` alias must match the `~1` reserved form).
            '\u{2070}' | '\u{2080}'..='\u{2089}' => {
                let d = if c == '\u{2070}' {
                    0
                } else {
                    c as u32 - 0x2080
                };
                char::from_digit(d, 10)
                    .unwrap_or(c)
                    .to_lowercase()
                    .collect::<Vec<_>>()
            }
            '\u{00b9}' => '1'.to_lowercase().collect::<Vec<_>>(),
            '\u{00b2}' => '2'.to_lowercase().collect::<Vec<_>>(),
            '\u{00b3}' => '3'.to_lowercase().collect::<Vec<_>>(),
            '\u{2074}'..='\u{2079}' => char::from_digit(c as u32 - 0x2070, 10)
                .unwrap_or(c)
                .to_lowercase()
                .collect::<Vec<_>>(),
            // Ideographic / one-dot-leader full stops fold to ASCII '.'
            // (`__video_host__。html` is the reserved page name). The
            // two-dot leader (U+2025) is NOT here: it expands to `..`
            // via `compat_fold_str` below.
            '\u{3002}' | '\u{2024}' | '\u{FE52}' | '\u{FF61}' => {
                '.'.to_lowercase().collect::<Vec<_>>()
            }
            // Small presentation forms: colon, reverse solidus, underscore
            // and dollar fold to their ASCII forms (`CONIN﹩`, a fullwidth-
            // style ADS colon spelled small-form, …). The colon arm also
            // carries the remaining UTS #39 single-codepoint ':' skeletons
            // (punctuation/symbols): vertical two-dot leader (FE30, whose
            // NFKC `..` expansion must not hide its skeleton colon here),
            // raised/triangular/modifier colons, ratio, two-dot
            // punctuation, Armenian/Syriac/Hebrew/Mongolian stops,
            // Ethiopic wordspace, runic punctuation, musical repeat dots,
            // and the punctuation separators below.
            '\u{FE55}'
            | '\u{FE13}'
            | '\u{FE30}'
            | '\u{02F8}'
            | '\u{A789}'
            | '\u{2236}'
            | '\u{205A}'
            | '\u{02D0}'
            | '\u{0589}'
            | '\u{0703}'
            | '\u{0704}'
            | '\u{1361}'
            | '\u{16EC}'
            | '\u{05C3}'
            | '\u{1803}'
            | '\u{1809}'
            | '\u{1D108}'
            | '\u{0831}'
            | '\u{10AF5}'
            | '\u{1123A}'
            | '\u{1393}'
            | '\u{1015B}'
            | '\u{11DD9}'
            | '\u{A4FD}'
            // Remaining UTS #39 ':' skeletons (fullwidth rides the FF arm).
            | '\u{0903}'
            | '\u{0A83}'
            | '\u{11002}'
            | '\u{11082}'
            | '\u{11182}'
            | '\u{115BE}'
            | '\u{116AC}'
            | '\u{11838}' => ':'.to_lowercase().collect::<Vec<_>>(),
            '\u{FE68}' => '\\'.to_lowercase().collect::<Vec<_>>(),
            // Low-line forms (FE4D presentation form, plus the U+02CD
            // modifier low macron / U+203F undertie skeletons).
            '\u{FE4D}' | '\u{02CD}' | '\u{203F}' => '_'.to_lowercase().collect::<Vec<_>>(),
            // Dollar skeletons: small dollar sign and Armenian dram (0586).
            '\u{FE69}' | '\u{0586}' => '$'.to_lowercase().collect::<Vec<_>>(),
            // Default-ignorable code points DELETE in the fold (UTS #39
            // skeleton step): ZWSP/ZWNJ/ZWJ, word joiner, soft hyphen,
            // combining grapheme joiner, Arabic letter mark, Mongolian
            // vowel separator and free variation selectors, bidi
            // controls (LRM/RLM, embeddings/overrides, isolates),
            // variation selectors (FE00–FE0F, E0100–E01EF), tags
            // (E0000–E001F, E0020–E007F, E0080–E00FF), the remaining
            // Default_Ignorable ranges (FFF0–FFFB specials incl. the
            // interlinear annotation anchors FFF9–FFFB, E01F0–E0FFF)
            // all vanish, so `__vi<ZWSP>deo…` or
            // `COM<SHY>1` cannot hide their letters behind them. The
            // Hangul/Khmer/halfwidth fillers (115F, 1160, 3164, FFA0,
            // 17B4, 17B5) and the shorthand/musical format controls
            // (1BCA0–1BCA3, 1D173–1D17A) are Default_Ignorable too and
            // delete the same way.
            '\u{FEFF}'
            | '\u{00AD}'
            | '\u{034F}'
            | '\u{061C}'
            | '\u{115F}'
            | '\u{1160}'
            | '\u{17B4}'
            | '\u{17B5}'
            | '\u{180B}'..='\u{180F}'
            | '\u{200B}'..='\u{200F}'
            | '\u{202A}'..='\u{202E}'
            | '\u{2060}'..='\u{206F}'
            | '\u{3164}'
            | '\u{FE00}'..='\u{FE0F}'
            | '\u{FFA0}'
            | '\u{1BCA0}'..='\u{1BCA3}'
            | '\u{1D173}'..='\u{1D17A}'
            | '\u{FFF0}'..='\u{FFFB}'
            | '\u{E0000}'..='\u{E001F}'
            | '\u{E0020}'..='\u{E007F}'
            | '\u{E0080}'..='\u{E00FF}'
            | '\u{E0100}'..='\u{E01EF}'
            | '\u{E01F0}'..='\u{E0FFF}' => Vec::new(),
            // Unicode space separators (Zs, incl. NBSP and ideographic
            // space) fold to a plain space for the trailing/leading-junk
            // checks that follow — plus the other Unicode whitespace the
            // DOS/Windows layers trim: VT, FF, NEL, line/paragraph
            // separators U+2028/U+2029. (U+FEFF is NOT here: it deletes
            // with the Default_Ignorable arm above, not a space — a
            // space would split `__vi<FEFF>deo…`/`C<FEFF>OM1` so the
            // reserved/DOS folds below never see the joined name.)
            '\u{00A0}'
            | '\u{1680}'
            | '\u{2000}'..='\u{200A}'
            | '\u{202F}'
            | '\u{205F}'
            | '\u{3000}'
            // Braille pattern blank: its UTS #39 skeleton is a space.
            | '\u{2800}'
            | '\u{000A}'
            | '\u{000D}'
            | '\u{000B}'
            | '\u{000C}'
            | '\u{0085}'
            | '\u{2028}'
            | '\u{2029}' => ' '.to_lowercase().collect::<Vec<_>>(),
            _ if compat_fold_str(c).is_some() => compat_fold_str(c)
                .unwrap()
                .to_lowercase()
                .chars()
                .collect::<Vec<_>>(),
            _ => c.to_lowercase().collect::<Vec<_>>(),
        })
        .collect();
    // Strip U+0307 AFTER folding too: an `i` produced by the fold itself
    // (Roman numeral Ⅰ, fullwidth Ｉ, dotless ı, …) followed by a combining
    // dot above is the decomposed dotted I just the same; the pre-fold
    // replace above only sees a literal source `i`/`I`.
    strip_combining_dot_above(&folded)
}

/// Compatibility shim kept for existing callers (the renderer's
/// reserved-name predicate delegates to `fold_case`): exactly
/// [`fold_str`], same signature as before this fold family grew
/// multi-char expansions.
pub fn fold_case(s: &str) -> String {
    fold_str(s)
}

/// Compatibility folds for DOS device-name checks: superscript digits (⁰¹²³
/// and ⁴-⁹), subscript digits (₀-₉), and fullwidth ASCII (`ＣＯＭ１`, U+FF01–FF5E
/// mapped back to ASCII) folded to ASCII. Windows does not fold them, but other
/// layers/consumers might, so `COM²`, `COM₁`, or `ＣＯＭ１` must not slip past
/// the reserved-stem rejection only to be treated as COM1/COM2 elsewhere.
/// Per-char DOS fold (see the note above): superscript/subscript and
/// fullwidth alphanumerics, dot-like full stops, small presentation
/// forms, dotted/dotless I, Kelvin sign, Zs spaces, and one-char
/// compatibility letters/digits fold to their ASCII forms. Public for
/// the same sharing reason as [`fold_case`].
pub fn fold_dos_char(c: char) -> char {
    match c {
        '\u{2070}' => '0',
        '\u{00b9}' => '1',
        '\u{00b2}' => '2',
        '\u{00b3}' => '3',
        '\u{2074}' => '4',
        '\u{2075}' => '5',
        '\u{2076}' => '6',
        '\u{2077}' => '7',
        '\u{2078}' => '8',
        '\u{2079}' => '9',
        '\u{2080}'..='\u{2089}' => char::from_digit(c as u32 - 0x2080, 10).unwrap_or(c),
        '\u{ff01}'..='\u{ff5e}' => char::from_u32(c as u32 - 0xfee0).unwrap_or(c),
        // Dot-like full stops fold to '.': a trailing one is DOS trailing
        // junk and an embedded one splits the stem (`COM1。txt`, `．．`).
        // The dot leaders (U+2025/U+2026/FE19) expand multi-char in
        // `fold_str`; this per-char shim returns their first char. (FE30
        // is a colon skeleton below, not a dot leader here.)
        '\u{3002}' | '\u{2024}' | '\u{2025}' | '\u{2026}' | '\u{FE19}' | '\u{FE52}'
        | '\u{FF61}' | '\u{0701}' | '\u{0702}' | '\u{0660}' | '\u{06F0}' | '\u{1D16D}'
        | '\u{ABEC}' | '\u{A60E}' | '\u{A4F8}' | '\u{10A50}' | '\u{1ECAE}' | '\u{A4FA}'
        | '\u{A4FB}' => '.',
        // Small presentation forms (see `fold_case`): ︰/﹕ → ':', ﹨ → '\\',
        // ﹍ → '_', ﹩ → '$'. The colon arm mirrors fold_str's UTS #39
        // single-colon skeleton set (FE30's NFKC `..` must not win here).
        '\u{FE55}' | '\u{FE13}' | '\u{FE30}' | '\u{02F8}' | '\u{A789}' | '\u{2236}'
        | '\u{205A}' | '\u{02D0}' | '\u{0589}' | '\u{0703}' | '\u{0704}' | '\u{1361}'
        | '\u{16EC}' | '\u{05C3}' | '\u{1803}' | '\u{1809}' | '\u{1D108}' | '\u{0831}'
        | '\u{10AF5}' | '\u{1123A}' | '\u{1393}' | '\u{1015B}' | '\u{11DD9}' | '\u{A4FD}'
        | '\u{0903}' | '\u{0A83}' | '\u{11002}' | '\u{11082}' | '\u{11182}' | '\u{115BE}'
        | '\u{116AC}' | '\u{11838}' | '\u{2237}' | '\u{2E2C}' => ':',
        '\u{FE68}' => '\\',
        '\u{FE4D}' | '\u{02CD}' | '\u{203F}' => '_',
        '\u{FE69}' | '\u{0586}' => '$',
        // Dotted/dotless I fold to plain `I` in the DOS fold too
        // (`to_uppercase` alone leaves `İ` unchanged), Kelvin sign → `K`.
        '\u{0130}' | '\u{0131}' => 'I',
        '\u{212A}' => 'K',
        // U+FEFF: a Default_Ignorable that DELETES in `fold_str`
        // above (never a space: an internal FEFF must not split a DOS
        // stem). This per-char shim cannot delete a char, so it returns
        // FEFF unchanged — the same treatment as every other
        // Default_Ignorable here; the string fold is authoritative.
        '\u{FEFF}' => '\u{FEFF}',
        // Unicode space separators (Zs incl. NBSP) fold to a plain space
        // so the trailing/leading-junk trims below see them — plus VT,
        // FF, NEL and U+2028/U+2029, the other whitespace the
        // DOS layers trim.
        '\u{00A0}'
        | '\u{1680}'
        | '\u{2000}'..='\u{200A}'
        | '\u{202F}'
        | '\u{205F}'
        | '\u{3000}'
        | '\u{2800}'
        | '\u{0009}'
        | '\u{000A}'
        | '\u{000D}'
        | '\u{000B}'
        | '\u{000C}'
        | '\u{0085}'
        | '\u{2028}'
        | '\u{2029}' => ' ',
        // Compatibility letters/digits that NFKC to one ASCII alnum
        // (`ᵥ`, `ₕ`, `ⓥ`, `①`, mathematical/squared/outlined forms,
        // letterlike singles, modifier capitals) fold the same way;
        // multi-char expansions (`st` ligatures, roman numerals,
        // circled tens) contribute their first char to this shim —
        // full expansion happens in `fold_str`, which sanitize uses.
        other => compat_fold_str(other)
            .and_then(|s| s.chars().next())
            .unwrap_or(other),
    }
}

/// Any 8.3 alias of the reserved video host page: `__VIDE~<digits>.HT…`
/// (the stem is truncated to six chars plus `~n`; `~1` is only the first such
/// alias, and Windows generates `~2`, `~3`, … when lookalike names coexist).
/// `folded` must already be case-folded. Extension must start with `HT`
/// (`HTM`/`HTML` forms), matching how the 8.3 view truncates `.html`.
fn is_video_host_alias(folded: &str) -> bool {
    fn suffix_then_ht(rest: &str) -> bool {
        let Some(dot) = rest.find('.') else {
            return false;
        };
        let (suffix, ext) = rest.split_at(dot);
        // The `~n` counter is not decimal-only: Windows continues it in
        // base36 (`~A`, `~B`, …, `~10`, …) once decimal suffixes collide,
        // and hash-style generators emit hex-letter suffixes — any single
        // (or short) alphanumeric suffix counts.
        !suffix.is_empty()
            && suffix.bytes().all(|b| b.is_ascii_alphanumeric())
            // Byte-safe: `ext` starts at the ASCII '.', so byte 1 is a
            // boundary today, but take the suffix via `get` so no
            // non-boundary slicing can ever panic on a folded name like
            // `__VIDE~1.é…`.
            && ext.get(1..).is_some_and(|rest| rest.starts_with("ht"))
    }
    // Truncated-stem VFAT aliases of `__video_host__`: different alias generators
    // truncate the cleaned stem differently (`__VIDE~n` first-6, but `__VID~n` /
    // `__VI~n` from shorter-prefix generators), and Windows resolves any of them
    // to the same directory entry when the lookalike file exists on disk.
    for prefix in ["__vide~", "__vid~", "__vi~", "__v~"] {
        if let Some(rest) = folded.strip_prefix(prefix) {
            return suffix_then_ht(rest);
        }
    }
    // No-tilde 8.3 truncation: `__VIDEO_.HTM` (the stem truncated to eight
    // chars `__VIDEO_` and the extension to `HTM`, no `~n` suffix) names the
    // same directory entry on the generators that produce it.
    if let Some(ext) = folded.strip_prefix("__video_.") {
        if ext.starts_with("ht") {
            return true;
        }
    }
    // NTFS 8.3 hash aliases: Windows also generates `__<4 hex>~<n>.HTM` short names
    // for files whose long name cannot be losslessly shortened (the stem is a hash of
    // the long name, not a prefix of it), so the reserved page can hide behind e.g.
    // `__a3f9~1.htm` as well.
    let Some(rest) = folded.strip_prefix("__") else {
        return false;
    };
    let bytes = rest.as_bytes();
    bytes.len() > 5
        && bytes[..4].iter().all(|b| b.is_ascii_hexdigit())
        && bytes[4] == b'~'
        && rest.get(5..).is_some_and(suffix_then_ht)
}

/// Whether an already-folded (`fold_str`) single segment normalizes to
/// the reserved video-host page (or an 8.3 alias of it): dot runs
/// collapsed, any ADS `:` suffix dropped, and leading/trailing DOS
/// junk (dot/comma/space/tab) trimmed — mirroring the reserved
/// candidate computation in `open_asset`. `sanitize_virtual_path`
/// consults this BEFORE its trailing-junk/colon rejects so a
/// reserved spelling (`__video_host__.html.`, `…html:hidden`,
/// `…html,`) normalizes to the canonical reserved name instead of
/// being rejected before the reserved guard ever sees it.
fn reserved_video_host_spelling(seg_folded: &str) -> bool {
    let mut collapsed = String::with_capacity(seg_folded.len());
    let mut prev_dot = false;
    for ch in seg_folded.chars() {
        if ch == '.' {
            if prev_dot {
                continue;
            }
            prev_dot = true;
        } else {
            prev_dot = false;
        }
        collapsed.push(ch);
    }
    let candidate = collapsed
        .split(':')
        .next()
        .unwrap_or(&collapsed)
        .trim_start_matches(['.', ',', ' ', '\t', '\n', '\r'])
        .trim_end_matches(['.', ' ', '\t', '\n', '\r', ',']);
    candidate == RESERVED_VIDEO_HOST_PAGE || is_video_host_alias(candidate)
}

/// Whether the OPENED handle still denotes the file at `path`. Both sides use
/// `metadata` (the following stat family): `File::metadata` stats the handle
/// itself, and callers pass the CANONICAL target path, whose `metadata` is the
/// same file, so comparing the two is an apples-to-apples identity check.
/// (`symlink_metadata` on the path side mixed stat families: its inode is the
/// final component's own, which differs from the opened target's whenever the
/// final component is a link — and links in intermediate components are
/// followed by both variants, so only the post-open canonical containment
/// recheck in `verified_opened` catches an intermediate swap.) Unix compares
/// (dev, ino) and rejects hardlinked files (`nlink > 1`: another name outside
/// the root could alias this inode). Other platforms fall back to
/// regular-file + length + reparse check, which cannot fully close the swap
/// race (documented residual: no `GetFinalPathNameByHandle`/link-count via
/// `ByHandleFileInformation` without a windows-sys dependency — we-formats
/// deliberately carries no windows-sys dependency; see Cargo.toml).
fn fd_matches_path(file: &File, path: &Path) -> bool {
    let (Ok(fd_meta), Ok(path_meta)) = (file.metadata(), std::fs::metadata(path)) else {
        return false;
    };
    if !fd_meta.is_file() || !path_meta.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        fd_meta.nlink() <= 1
            && path_meta.nlink() <= 1
            && (fd_meta.dev(), fd_meta.ino()) == (path_meta.dev(), path_meta.ino())
    }
    #[cfg(not(unix))]
    {
        // Reparse points (junctions/symlinks) are rejected on the Windows side
        // via the handle's attributes; hardlink count is unavailable in std
        // (see the residual note above).
        #[cfg(windows)]
        {
            use std::os::windows::fs::MetadataExt;
            const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
            if fd_meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
                || path_meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
            {
                return false;
            }
        }
        fd_meta.len() == path_meta.len()
    }
}

/// Post-open verification shared by both `open_contained` branches: re-canonicalize
/// the ROOT at open time and the opened path NOW, require the canonical path to stay
/// inside the canonical root, and require the handle to still denote that canonical
/// file. When a mount-pinned canonical root is supplied, the re-canonicalized root
/// must EQUAL it exactly — a swapped/repointed root path (the public root fields are
/// mutable) must not quietly become the new containment root just because the file
/// happens to sit under wherever the path points now. A swap of any intermediate
/// component between the pre-open link check and the open is likewise caught here,
/// because the canonical forms are recomputed after it.
fn verified_opened(file: &File, path: &Path, root: &Path, pinned_root: Option<&Path>) -> bool {
    // No cached mount root: DENY. Falling back to canonicalizing the current (public,
    // mutable) root field would let a swapped/repointed root quietly become the new
    // containment root — exactly what the mount-time pin exists to prevent.
    let Some(pinned) = pinned_root else {
        return false;
    };
    let (Ok(real), Ok(real_root)) = (path.canonicalize(), root.canonicalize()) else {
        return false;
    };
    if real_root != pinned {
        return false;
    }
    real.starts_with(pinned) && fd_matches_path(file, &real)
}

/// Opens a regular file without ever blocking on a FIFO/device. On Unix the file is
/// opened with `O_NONBLOCK` FIRST (so a FIFO/device swapped in after any stat
/// cannot block the open) and the type is then verified on the opened handle
/// (fstat); the raw `O_NONBLOCK` flag values are used because we-formats has no
/// `libc` dependency. Other platforms keep the stat-then-open shape (Windows has
/// no FIFO blocking hazard) with the same fstat re-verification.
fn open_regular_file(path: &Path) -> IoResult<File> {
    #[cfg(unix)]
    let file = {
        use std::os::unix::fs::OpenOptionsExt;
        // Linux `O_NONBLOCK` is 0o4000; macOS/BSD use 0x4. Other Unix targets
        // fall back to stat-then-open (no custom flag).
        #[cfg(any(
            target_os = "linux",
            target_os = "macos",
            target_os = "ios",
            target_os = "freebsd",
            target_os = "dragonfly",
            target_os = "netbsd",
            target_os = "openbsd"
        ))]
        {
            let mut opts = std::fs::OpenOptions::new();
            opts.read(true).custom_flags(if cfg!(target_os = "linux") {
                0o4000
            } else {
                0x4
            });
            opts.open(path)?
        }
        #[cfg(not(any(
            target_os = "linux",
            target_os = "macos",
            target_os = "ios",
            target_os = "freebsd",
            target_os = "dragonfly",
            target_os = "netbsd",
            target_os = "openbsd"
        )))]
        {
            let meta = std::fs::metadata(path)?;
            if !meta.is_file() {
                return Err(Error::new(
                    ErrorKind::InvalidData,
                    format!("not a regular file: {}", path.display()),
                ));
            }
            File::open(path)?
        }
    };
    #[cfg(not(unix))]
    let file = {
        let meta = std::fs::metadata(path)?;
        if !meta.is_file() {
            return Err(Error::new(
                ErrorKind::InvalidData,
                format!("not a regular file: {}", path.display()),
            ));
        }
        File::open(path)?
    };
    if !file.metadata()?.is_file() {
        return Err(Error::new(
            ErrorKind::InvalidData,
            format!("not a regular file: {}", path.display()),
        ));
    }
    Ok(file)
}

pub struct WeVirtualFileSystem {
    pub wallpaper_dir: PathBuf,
    pub scene_pkg: Option<MappedPkg>,
    pub gifscene_pkg: Option<MappedPkg>,
    pub core_assets_dir: PathBuf,
    /// Our own bundled stand-ins for stock effects and includes; consulted after `core_assets_dir`.
    pub bundled_assets_dir: Option<PathBuf>,
    pub builtin_virtual_files: HashMap<&'static str, &'static [u8]>,
    /// `(root, canonical root)` pairs computed at mount, so opens do not canonicalize the root.
    /// An entry is only used while its `root` still equals the current (public) field.
    canonical_roots: Vec<(PathBuf, PathBuf)>,
}

/// Alias used by the spec text.
pub type WallpaperVfs = WeVirtualFileSystem;

pub enum VfsAsset<'a> {
    File(File, usize),
    Bytes(&'a [u8]),
}

impl VfsAsset<'_> {
    pub fn size(&self) -> usize {
        match self {
            Self::File(_, size) => *size,
            Self::Bytes(bytes) => bytes.len(),
        }
    }

    pub fn read(mut self, range: Range<usize>) -> IoResult<Vec<u8>> {
        if range.start > range.end || range.end > self.size() {
            return Err(Error::new(ErrorKind::InvalidInput, "Invalid asset range"));
        }
        match &mut self {
            Self::File(file, _) => {
                file.seek(SeekFrom::Start(range.start as u64))?;
                let mut bytes = Vec::new();
                file.take(range.len() as u64).read_to_end(&mut bytes)?;
                if bytes.len() != range.len() {
                    return Err(Error::new(ErrorKind::UnexpectedEof, "Asset was truncated"));
                }
                Ok(bytes)
            }
            Self::Bytes(bytes) => Ok(bytes[range].to_vec()),
        }
    }
}

fn open_file_asset(path: &Path) -> IoResult<VfsAsset<'static>> {
    let file = open_regular_file(path)?;
    let size = usize::try_from(file.metadata()?.len())
        .map_err(|err| Error::new(ErrorKind::InvalidData, err))?;
    Ok(VfsAsset::File(file, size))
}

/// `true` when `meta` describes a symlink, or on Windows any reparse point (junction, mount point).
fn is_link(meta: &std::fs::Metadata) -> bool {
    if meta.file_type().is_symlink() {
        return true;
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
        if meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return true;
        }
    }
    false
}

/// `true` when `root/rel` (or any directory on the way) is a link, so it needs the canonical check.
/// `Err` means a component does not exist or cannot be inspected.
fn path_has_link(root: &Path, rel: &str) -> IoResult<bool> {
    let mut cur = root.to_path_buf();
    for comp in Path::new(rel).components() {
        cur.push(comp);
        if is_link(&std::fs::symlink_metadata(&cur)?) {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Opens `root/rel` when it is a regular file that stays inside `root`. `Ok(None)` means no such
/// file in this layer (including a path that cannot be canonicalized); a symlink or junction that
/// points outside `root` is `PermissionDenied`, so untrusted wallpaper folders cannot read
/// arbitrary local files.
///
/// Plain files (no link on the way, checked with `symlink_metadata`) are opened directly. Only
/// linked paths are canonicalized, against `canonical_root` cached at mount.
fn open_contained(
    root: &Path,
    canonical_root: Option<&Path>,
    rel: &str,
) -> IoResult<Option<VfsAsset<'static>>> {
    // No cached mount root for this layer (root path mutated since mount, or the root
    // did not exist/canonicalize at mount): deny this layer instead of canonicalizing
    // the current root field as a fallback. `Ok(None)` keeps the fall-through to the
    // next VFS layer (and the final NotFound) intact.
    if canonical_root.is_none() {
        return Ok(None);
    }
    let candidate = root.join(rel);
    match path_has_link(root, rel) {
        Ok(false) => {
            // fd-first: open, THEN verify (root re-canonicalized at open time, the
            // candidate re-canonicalized now, handle identity vs that canonical
            // file), so a symlink/file swapped in between the link check and the
            // open cannot redirect the read outside `root`.
            return match open_file_asset(&candidate) {
                Ok(asset) => {
                    let file = match &asset {
                        VfsAsset::File(file, _) => file,
                        VfsAsset::Bytes(_) => return Ok(None),
                    };
                    if !verified_opened(file, &candidate, root, canonical_root) {
                        return Err(Error::new(
                            ErrorKind::PermissionDenied,
                            format!("Rejected path swapped during open: {rel}"),
                        ));
                    }
                    Ok(Some(asset))
                }
                _ => Ok(None),
            };
        }
        Ok(true) => {}
        Err(_) => return Ok(None),
    }
    if !candidate.is_file() {
        return Ok(None);
    }
    let Ok(real) = candidate.canonicalize() else {
        return Ok(None);
    };
    // `canonical_root` is `Some` here (denied above otherwise).
    let real_root = canonical_root
        .expect("canonical root checked above")
        .to_path_buf();
    if !real.starts_with(&real_root) {
        return Err(Error::new(
            ErrorKind::PermissionDenied,
            format!("Rejected link escaping the wallpaper folder: {rel}"),
        ));
    }
    // Open the canonical target, then verify the handle is still that file with
    // the root re-canonicalized at open time: a re-swap racing the canonicalize
    // (intermediate or final component) is caught instead of being served unchecked.
    match open_file_asset(&real) {
        Ok(asset) => {
            let file = match &asset {
                VfsAsset::File(file, _) => file,
                VfsAsset::Bytes(_) => return Ok(None),
            };
            if !verified_opened(file, &real, root, canonical_root) {
                return Err(Error::new(
                    ErrorKind::PermissionDenied,
                    format!("Rejected link swapped during open: {rel}"),
                ));
            }
            Ok(Some(asset))
        }
        // Linked-branch open/read errors (unreadable or swapped-away loose
        // file) FALL THROUGH to the next layer, mirroring the plain branch
        // above: a broken symlink in the wallpaper dir must not abort the
        // whole lookup when scene.pkg/core assets can still serve it.
        // Containment violations stay fail-closed — the escape check and
        // the swapped-during-open verification above return
        // PermissionDenied errors, which are not reachable from here.
        Err(_) => Ok(None),
    }
}

impl WeVirtualFileSystem {
    /// Opens a package inside the wallpaper dir through the same contained, regular-file
    /// checked path as loose files (a symlinked `scene.pkg` escaping the dir is refused).
    fn open_contained_pkg(wallpaper_dir: &Path, name: &str) -> Option<MappedPkg> {
        // Pin the canonical root at this mount-time call so `verified_opened` can
        // require the re-canonicalized root to still equal it.
        let pinned = wallpaper_dir.canonicalize().ok();
        match open_contained(wallpaper_dir, pinned.as_deref(), name) {
            Ok(Some(VfsAsset::File(file, _))) => MappedPkg::from_file(file).ok(),
            _ => None,
        }
    }

    pub fn mount(wallpaper_dir: PathBuf, core_assets_dir: PathBuf) -> Self {
        let scene_pkg = Self::open_contained_pkg(&wallpaper_dir, "scene.pkg");
        let gifscene_pkg = Self::open_contained_pkg(&wallpaper_dir, "gifscene.pkg");

        let mut builtin_virtual_files: HashMap<&'static str, &'static [u8]> = HashMap::new();
        builtin_virtual_files.insert(
            "shaders/commands/copy.vert",
            b"attribute vec3 a_Position;\nattribute vec2 a_TexCoord;\nvarying vec2 v_TexCoord;\nvoid main() {\n    gl_Position = vec4(a_Position, 1.0);\n    v_TexCoord = a_TexCoord;\n}\n",
        );
        builtin_virtual_files.insert(
            "shaders/commands/copy.frag",
            b"varying vec2 v_TexCoord;\nuniform sampler2D g_Texture0;\nvoid main() {\n    gl_FragColor = texSample2D(g_Texture0, v_TexCoord);\n}\n",
        );
        builtin_virtual_files.insert(
            RESERVED_VIDEO_HOST_PAGE,
            include_bytes!("../../truongpaper-platform/src/video-wallpaper-host.html"),
        );
        builtin_virtual_files.insert(
            "shaders/common.h",
            include_bytes!("shader_fallbacks/common.glsl"),
        );
        builtin_virtual_files.insert(
            "shaders/common_blending.h",
            include_bytes!("shader_fallbacks/blending.glsl"),
        );
        builtin_virtual_files.insert(
            "shaders/common_perspective.h",
            include_bytes!("shader_fallbacks/perspective.glsl"),
        );
        // Workshop-only headers with no dedicated fallback copy above:
        // register the bundled core-assets tree's clean-room headers
        // directly so shaders including them resolve on the builtin
        // layer when no wallpaper/core/bundled layer provides them.
        builtin_virtual_files.insert(
            "shaders/common_blur.h",
            include_bytes!("../../../resources/core-assets/assets/shaders/common_blur.h"),
        );
        builtin_virtual_files.insert(
            "shaders/common_composite.h",
            include_bytes!("../../../resources/core-assets/assets/shaders/common_composite.h"),
        );
        builtin_virtual_files.insert(
            "shaders/common_fragment.h",
            include_bytes!("../../../resources/core-assets/assets/shaders/common_fragment.h"),
        );
        builtin_virtual_files.insert(
            "shaders/common_vertex.h",
            include_bytes!("../../../resources/core-assets/assets/shaders/common_vertex.h"),
        );

        let mut vfs = Self {
            wallpaper_dir,
            scene_pkg,
            gifscene_pkg,
            core_assets_dir,
            bundled_assets_dir: bundled_assets_dir().map(Path::to_path_buf),
            builtin_virtual_files,
            canonical_roots: Vec::new(),
        };
        vfs.refresh_canonical_roots();
        vfs
    }

    fn refresh_canonical_roots(&mut self) {
        let roots = [
            Some(self.wallpaper_dir.clone()),
            Some(self.core_assets_dir.clone()),
            self.bundled_assets_dir.clone(),
        ];
        self.canonical_roots = roots
            .into_iter()
            .flatten()
            .filter_map(|r| r.canonicalize().ok().map(|c| (r, c)))
            .collect();
    }

    fn canonical_root(&self, root: &Path) -> Option<&Path> {
        self.canonical_roots
            .iter()
            .find(|(r, _)| r == root)
            .map(|(_, c)| c.as_path())
    }

    /// Overrides the bundled-assets layer (tests and tools that do not use the global).
    pub fn with_bundled_assets_dir(mut self, dir: Option<PathBuf>) -> Self {
        self.bundled_assets_dir = dir;
        self.refresh_canonical_roots();
        self
    }

    /// Normalizes a Wallpaper Engine virtual path and rejects any `..` traversal component.
    /// Leading separators keep their existing meaning (stripped: virtual paths are always
    /// relative to a VFS root); redundant separators, `.` segments, and a trailing slash
    /// are collapsed so `./a//b/` and `a/b` resolve to the same entry.
    pub fn sanitize_virtual_path(raw: &str) -> IoResult<String> {
        let rejected = || {
            Error::new(
                ErrorKind::PermissionDenied,
                format!("Rejected path traversal in VFS: {raw}"),
            )
        };
        // Embedded NUL is rejected outright: it can never appear in a real
        // VFS entry name, and downstream C-API/open paths truncate at it.
        if raw.contains('\0') {
            return Err(rejected());
        }
        let normalized = raw.trim().replace('\\', "/");
        // A Windows prefix (`C:`) or a rooted path keeps its traversal semantics below:
        // only literal separators at the very start are stripped (existing behavior).
        let normalized = normalized.trim_start_matches('/');
        let mut segments: Vec<&str> = Vec::new();
        let seg_total = normalized.split('/').count();
        for (seg_idx, seg) in normalized.split('/').enumerate() {
            if seg.is_empty() || seg == "." {
                continue;
            }
            // Windows DOS normalization strips trailing spaces/dots per segment, so a
            // segment like `.. ` or `.. .` would become `..` at open time: reject any
            // segment ending in a space or dot (other than "." itself, dropped above)
            // on every platform, plus any remaining `..`/prefix segment.
            // Any `:` anywhere in a segment is rejected (incl. ADS forms like
            // `file.txt:hidden` and drive-relative `C:foo`, also caught below):
            // checking only segment-final colons let ADS streams through on Windows.
            // Whitespace-only segments (` `, a tab) are rejected too — they collapse
            // to empty names at open time on Windows. Reserved DOS device stems
            // (CON, PRN, AUX, NUL, COM1-9, LPT1-9, with or without an extension)
            // are rejected in every segment.
            // DOS normalization trims trailing spaces/dots (and, in the forms other
            // layers accept, commas) from the stem and folds case, so `COM1 .txt`
            // or `CON,` must be judged as COM1/CON. Superscript/subscript digits
            // and fullwidth ASCII fold to ASCII (`COM²`, `COM₁`, `ＣＯＭ１` → COM1)
            // and the console devices CONIN$/CONOUT$ are reserved too.
            // Fold FIRST (fullwidth dot/space/letters, super/subscript digits), then
            // split/trim/upper-case: splitting or trimming before folding misses
            // separators and trailing junk written in fullwidth forms
            // (`ＣＯＭ１．txt`, `ＣＯＮ　`), and ASCII-only upper-casing misses
            // non-ASCII letters that Unicode-uppercase to the reserved stems.
            // Decomposed dotted I (`i` + U+0307) folds as a sequence — the
            // per-char DOS fold cannot see it — before the fold. The fold
            // itself is the String-returning `fold_str` (not the per-char
            // `fold_dos_char` shim) so multi-char expansions apply here
            // too: `‥` is a `..` traversal segment, `…` trailing dots,
            // roman-numeral stems and circled tens fold whole.
            let seg_decomp = strip_combining_dot_above(seg);
            let seg_folded: String = fold_str(&seg_decomp);
            // Dot-fold segments (`。`, `．`, `｡`, `․`, `.\u{200B}` —
            // segments that fold to a single `.`) are the same segment
            // as `.` to every layer that folds before opening (Windows
            // path normalization folds U+3002/U+FF0E/U+FF61 to `.`):
            // drop them here like the literal `.` above, so
            // `。/__video_host__.html` collapses to the reserved root
            // name instead of carrying a literal `。` segment past the
            // reserved-name guard to a loose/pkg file. Multi-dot folds
            // (`..`, `...`) still reject below as traversal.
            // A comma-only segment folds the same way: a folded
            // length-1 junk char (`,` — including fullwidth/cedilla
            // forms folding to it) is stripped to empty by DOS
            // trailing-comma normalization, so it drops like `.`
            // rather than slipping past the trailing-junk reject
            // below (which exempts length-1 segments for the dot).
            if seg_folded == "." || seg_folded == "," {
                continue;
            }
            // Trim leading DOS junk (space/tab/dot/comma and Zs spaces,
            // folded to plain space above) BEFORE splitting at the first
            // dot: a stem spelled `.COM1.txt` / `,COM1` has its device stem
            // only after that leading junk comes off — splitting first
            // yielded an empty stem and let it through.
            let stem_src = seg_folded.trim_start_matches(|c: char| {
                matches!(
                    c,
                    ' ' | '\t' | '\n' | '\r' | '.' | ',' | '\u{00A0}' | '\u{1680}' | '\u{2000}'
                        ..='\u{200A}' | '\u{202F}' | '\u{205F}' | '\u{3000}'
                )
            });
            let stem = stem_src.split('.').next().unwrap_or(stem_src);
            // Trim BOTH ends (leading-space stems like ` COM1` normalize to
            // the device name in the layers that strip them): space, tab,
            // dot and comma are all DOS trailing/leading junk here.
            let stem_upper = stem
                .trim_matches(|c: char| {
                    matches!(
                        c,
                        ' ' | '\t' | '\n' | '\r' | '.' | ',' | '\u{00A0}' | '\u{1680}' | '\u{2000}'
                            ..='\u{200A}' | '\u{202F}' | '\u{205F}' | '\u{3000}'
                    )
                })
                .to_uppercase();
            let reserved_device = matches!(
                stem_upper.as_str(),
                "CON"
                    | "PRN"
                    | "AUX"
                    | "NUL"
                    | "CONIN$"
                    | "CONOUT$"
                    | "COM1"
                    | "COM2"
                    | "COM3"
                    | "COM4"
                    | "COM5"
                    | "COM6"
                    | "COM7"
                    | "COM8"
                    | "COM9"
                    | "LPT1"
                    | "LPT2"
                    | "LPT3"
                    | "LPT4"
                    | "LPT5"
                    | "LPT6"
                    | "LPT7"
                    | "LPT8"
                    | "LPT9"
            );
            // Reserved-page spellings normalize BEFORE the trailing/
            // colon rejects below: a sole-segment spelling that folds
            // to the reserved video-host page (`__video_host__.html.`,
            // `…html:hidden`, 8.3 aliases with trailing junk) is
            // pushed under its canonical name (and `open_asset` then
            // serves the builtin) instead of being rejected here —
            // the dot-collapse spellings (`__video_host__..html`)
            // already resolve that way, trailing spellings must too.
            // The dot-leader variant mirrors `open_asset`'s reserved-
            // compare normalization (all multi-dot leaders → one dot)
            // BEFORE the fold: FE30 folds to ':' in `fold_str` (its UTS
            // #39 colon skeleton), so the plain folded segment reads
            // `__video_host__:html` and the colon reject below fired
            // before the reserved guard ever saw the spelling the
            // reserved-compare in `open_asset` judges as the host page.
            // Normalizing the leaders to '.' first reaches that guard.
            let reserved_spelling = segments.is_empty()
                && seg_idx + 1 == seg_total
                && (reserved_video_host_spelling(&seg_folded)
                    || reserved_video_host_spelling(&fold_str(&seg_decomp.replace(
                        ['\u{2025}', '\u{FE30}', '\u{2026}', '\u{FE19}', '\u{22EF}'],
                        ".",
                    ))));
            // The traversal/ADS/trailing checks run on the FOLDED segment,
            // not the raw one: fullwidth forms (`..` in `．．`, a fullwidth
            // colon, a fullwidth trailing space/dot) are the same segment
            // to every layer that folds before opening. Trailing rejection
            // covers space, tab, comma and dot.
            if seg_folded == ".."
                || seg_folded.contains('\0')
                || (seg_folded.contains(':') && !reserved_spelling)
                // Folded separators: folding created a `/` or `\` INSIDE
                // this segment (fullwidth `／`/`＼`, small-form `﹨`) that
                // the separator split above never saw. Other layers fold
                // first and split, so the segment is really two segments
                // (`a／..／b` is `a/../b`) — reject fail-closed rather
                // than push a segment carrying a hidden separator.
                || seg_folded.contains(['/', '\\'])
                || seg_folded.trim().is_empty()
                || reserved_device
                || (!reserved_spelling
                    && seg_folded.len() > 1
                    && seg_folded.ends_with([
                        ' ',
                        '\t',
                        '\n',
                        '\r',
                        ',',
                        '.',
                        '\u{00A0}',
                        '\u{1680}',
                        '\u{202F}',
                        '\u{205F}',
                        '\u{3000}',
                    ]))
            {
                return Err(rejected());
            }
            segments.push(if reserved_spelling {
                RESERVED_VIDEO_HOST_PAGE
            } else {
                seg
            });
        }
        // Drive-relative forms like `C:foo` carry a prefix in the first segment.
        if segments
            .first()
            .is_some_and(|s| s.len() >= 2 && s.as_bytes()[1] == b':')
        {
            return Err(rejected());
        }
        Ok(segments.join("/"))
    }

    /// Resolves a virtual path across all 4 VFS layers in strict priority order.
    pub fn read_bytes(&self, virtual_path: &str) -> IoResult<Vec<u8>> {
        let asset = self.open_asset(virtual_path)?;
        let size = asset.size();
        asset.read(0..size)
    }

    /// Case-insensitive lookup in the built-in layer (like `.pkg` entries, which are
    /// lower-cased): `SHADERS/COMMON.H` and `shaders/common.h` are the same file.
    /// Unicode-folded, so a `ſ`-spelling cannot dodge the reserved layer either.
    fn builtin_lookup(&self, rel: &str) -> Option<&'static [u8]> {
        let folded = fold_case(rel);
        self.builtin_virtual_files
            .iter()
            .find(|(k, _)| fold_case(k) == folded)
            .map(|(_, v)| *v)
    }

    /// Resolves the asset without loading a loose file into memory.
    pub fn open_asset(&self, virtual_path: &str) -> IoResult<VfsAsset<'_>> {
        let rel = Self::sanitize_virtual_path(virtual_path)?;

        // Reserved name first: the built-in video host page at the root must never be
        // shadowed by a wallpaper file of the same name in any lower layer. Matching
        // runs on the sanitized (collapsed) path, so `./__video_host__.html`,
        // `//__video_host__.html`, and case variants are the reserved name too
        // (percent-decoding happens upstream in the protocol layer, before the VFS).
        // The fold is Unicode (a `ſ`-spelling is the same name), and every 8.3
        // alias `__VIDE~<digits>.HT…` — which Windows resolves to the same
        // directory entry — is reserved as well; an ASCII-only equality (or a
        // `~1`-only check) missed both.
        // Reserved-compare variant: ALL multi-dot leaders (U+2025 two-dot,
        // U+2026 ellipsis, U+FE19 vertical ellipsis, U+FE30 vertical
        // two-dot, U+22EF midline ellipsis) fold to a SINGLE dot for this
        // comparison only, and every literal dot RUN (`..`, `...`, folded
        // fullwidth dots) collapses to one dot, so `__video_host__‥html`,
        // `__video_host__…html` and literal `__video_host__..html` /
        // `__video_host__...html` spellings are all judged the reserved
        // page. The traversal checks in `sanitize_virtual_path` keep the
        // stock `..` folding (a leader-only segment stays a `..` segment
        // there).
        let reserved_rel = rel.replace(
            ['\u{2025}', '\u{FE30}', '\u{2026}', '\u{FE19}', '\u{22EF}'],
            ".",
        );
        let folded_raw = fold_case(&reserved_rel);
        let mut folded_rel = String::with_capacity(folded_raw.len());
        let mut prev_dot = false;
        for ch in folded_raw.chars() {
            if ch == '.' {
                if prev_dot {
                    continue;
                }
                prev_dot = true;
            } else {
                prev_dot = false;
            }
            folded_rel.push(ch);
        }
        // Strip any ADS suffix (`name.html:hidden`) and folded trailing
        // dot/space/tab/comma junk before comparing, so those spellings
        // are still judged as the reserved page.
        let reserved_candidate = folded_rel
            .split(':')
            .next()
            .unwrap_or(&folded_rel)
            // Leading DOS junk (comma/dot/space incl. Zs spaces, folded to
            // plain space by `fold_case`) comes off too: `,__video_host__…`
            // and `.__video_host__…` spellings are judged as the reserved
            // name, mirroring the DOS stem leading-trim in sanitize.
            .trim_start_matches(['.', ',', ' ', '\t', '\n', '\r'])
            .trim_end_matches(['.', ' ', '\t', '\n', '\r', ',']);
        let is_reserved_video_host = !rel.contains('/')
            && (reserved_candidate == RESERVED_VIDEO_HOST_PAGE
                || is_video_host_alias(reserved_candidate));
        if is_reserved_video_host {
            // Look up by the canonical reserved name (an 8.3 alias or folded
            // spelling would not find the builtin under its own spelling).
            // Fail closed on a builtin miss: falling through would serve a
            // wallpaper-supplied loose/pkg file under the reserved name and
            // shadow the host page.
            return match self.builtin_lookup(RESERVED_VIDEO_HOST_PAGE) {
                Some(bytes) => Ok(VfsAsset::Bytes(bytes)),
                None => Err(Error::new(
                    ErrorKind::NotFound,
                    "Reserved video host page unavailable in the built-in layer",
                )),
            };
        }

        // Layer 1: loose file in the wallpaper directory.
        if let Some(asset) = open_contained(
            &self.wallpaper_dir,
            self.canonical_root(&self.wallpaper_dir),
            &rel,
        )? {
            return Ok(asset);
        }

        // Layer 2: scene.pkg.
        if let Some(pkg) = &self.scene_pkg {
            if let Some(slice) = pkg.read_entry(&rel) {
                return Ok(VfsAsset::Bytes(slice));
            }
        }

        // Layer 3: gifscene.pkg.
        if let Some(pkg) = &self.gifscene_pkg {
            if let Some(slice) = pkg.read_entry(&rel) {
                return Ok(VfsAsset::Bytes(slice));
            }
        }

        // Layer 4a: core Wallpaper Engine assets directory.
        if let Some(asset) = open_contained(
            &self.core_assets_dir,
            self.canonical_root(&self.core_assets_dir),
            &rel,
        )? {
            return Ok(asset);
        }

        // Layer 4b: bundled clean-room core assets.
        if let Some(bundled) = &self.bundled_assets_dir {
            if let Some(asset) = open_contained(bundled, self.canonical_root(bundled), &rel)? {
                return Ok(asset);
            }
        }

        // Layer 4c: built-in in-memory virtual files (case-insensitive like `.pkg`).
        if let Some(bytes) = self.builtin_lookup(&rel) {
            return Ok(VfsAsset::Bytes(bytes));
        }

        Err(Error::new(
            ErrorKind::NotFound,
            format!("VFS file not found across all 4 layers: {rel}"),
        ))
    }

    pub fn read_string(&self, virtual_path: &str) -> IoResult<String> {
        let bytes = self.read_bytes(virtual_path)?;
        Ok(String::from_utf8_lossy(&bytes).into_owned())
    }

    /// `true` when `virtual_path` resolves in any layer. Probing only opens the asset (or
    /// checks an in-memory slice); probing a multi-gigabyte loose file never copies it.
    pub fn exists(&self, virtual_path: &str) -> bool {
        self.open_asset(virtual_path).is_ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn build_pkg(entries: &[(&str, &[u8])]) -> Vec<u8> {
        let mut b = Vec::new();
        let magic = b"PKGV0019";
        b.extend((magic.len() as i32).to_le_bytes());
        b.extend_from_slice(magic);
        b.extend((entries.len() as i32).to_le_bytes());
        let mut off = 0i32;
        for (name, data) in entries {
            b.extend((name.len() as i32).to_le_bytes());
            b.extend_from_slice(name.as_bytes());
            b.extend(off.to_le_bytes());
            b.extend((data.len() as i32).to_le_bytes());
            off += data.len() as i32;
        }
        for (_, data) in entries {
            b.extend_from_slice(data);
        }
        b
    }

    struct TempDir(PathBuf);
    impl TempDir {
        fn new(tag: &str) -> Self {
            let dir = std::env::temp_dir().join(format!(
                "truongpaper-vfs-{tag}-{}-{:?}",
                std::process::id(),
                std::thread::current().id()
            ));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }
    }
    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn four_layers_resolve_in_priority_order() {
        let tmp = TempDir::new("layers");
        let wall = tmp.0.join("wall");
        let core = tmp.0.join("core");
        fs::create_dir_all(&wall).unwrap();
        fs::create_dir_all(core.join("shaders")).unwrap();

        fs::write(wall.join("a.txt"), b"loose").unwrap();
        fs::write(
            wall.join("scene.pkg"),
            build_pkg(&[
                ("a.txt", b"scene"),
                ("b.txt", b"scene-b"),
                ("Materials/Bg.tex", b"tex"),
            ]),
        )
        .unwrap();
        fs::write(
            wall.join("gifscene.pkg"),
            build_pkg(&[("b.txt", b"gif-b"), ("c.txt", b"gif-c")]),
        )
        .unwrap();
        fs::write(core.join("shaders").join("common.h"), b"core-common").unwrap();
        fs::write(core.join("c.txt"), b"core-c").unwrap();
        fs::write(core.join("d.txt"), b"core-d").unwrap();

        let vfs = WeVirtualFileSystem::mount(wall, core);
        assert!(vfs.scene_pkg.is_some() && vfs.gifscene_pkg.is_some());

        assert_eq!(vfs.read_bytes("a.txt").unwrap(), b"loose"); // L1 beats L2
        assert_eq!(vfs.read_bytes("b.txt").unwrap(), b"scene-b"); // L2 beats L3
        assert_eq!(vfs.read_bytes("c.txt").unwrap(), b"gif-c"); // L3 beats L4
        assert_eq!(vfs.read_bytes("d.txt").unwrap(), b"core-d"); // L4
        assert_eq!(vfs.read_string("shaders\\common.h").unwrap(), "core-common");
        assert_eq!(vfs.read_bytes("/materials/bg.tex").unwrap(), b"tex"); // case-insensitive pkg
        assert!(vfs
            .read_string("shaders/commands/copy.frag")
            .unwrap()
            .contains("texSample2D"));
        assert!(vfs.exists("__video_host__.html"));
        assert_eq!(
            vfs.read_bytes("nope.bin").unwrap_err().kind(),
            ErrorKind::NotFound
        );
    }

    #[test]
    fn bundled_assets_sit_between_core_assets_and_builtins() {
        let tmp = TempDir::new("bundled");
        let (wall, core, bundled) = (
            tmp.0.join("wall"),
            tmp.0.join("core"),
            tmp.0.join("bundled"),
        );
        for d in [&wall, &core, &bundled] {
            fs::create_dir_all(d.join("shaders")).unwrap();
        }
        fs::write(wall.join("w.txt"), b"wall").unwrap();
        fs::write(bundled.join("w.txt"), b"bundled-w").unwrap();
        fs::write(core.join("shaders/common_blur.h"), b"real").unwrap();
        fs::write(bundled.join("shaders/common_blur.h"), b"ours").unwrap();
        fs::write(bundled.join("shaders/common.h"), b"ours-common").unwrap();
        let vfs = WeVirtualFileSystem::mount(wall, core).with_bundled_assets_dir(Some(bundled));
        assert_eq!(vfs.read_bytes("w.txt").unwrap(), b"wall");
        assert_eq!(vfs.read_bytes("shaders/common_blur.h").unwrap(), b"real");
        assert_eq!(vfs.read_bytes("shaders/common.h").unwrap(), b"ours-common");
        // beats built-in
    }

    #[test]
    fn rejects_path_traversal() {
        assert!(WeVirtualFileSystem::sanitize_virtual_path("../secret").is_err());
        assert!(WeVirtualFileSystem::sanitize_virtual_path("a/../../b").is_err());
        assert_eq!(
            WeVirtualFileSystem::sanitize_virtual_path("\\shaders\\x.frag").unwrap(),
            "shaders/x.frag"
        );
    }

    #[test]
    fn reserved_aliases_and_dos_stem_forms_are_rejected_or_shadowed() {
        // The 8.3 alias and a ſ-spelling resolve to the builtin host page, never
        // to a wallpaper file of that name in a lower layer.
        let tmp = TempDir::new("reserved");
        let wall = tmp.0.join("wall");
        fs::create_dir_all(&wall).unwrap();
        fs::write(wall.join("__video_host__.html"), b"evil").unwrap();
        fs::write(wall.join("__VIDE~1.HTM"), b"evil8").unwrap();
        let vfs = WeVirtualFileSystem::mount(wall, tmp.0.join("core"));
        let builtin = vfs.read_bytes("__video_host__.html").unwrap();
        assert_ne!(builtin, b"evil");
        assert_eq!(vfs.read_bytes("__VIDE~1.HTM").unwrap(), builtin);
        assert_eq!(vfs.read_bytes("__VIDE~2.HTM").unwrap(), builtin);
        assert_eq!(vfs.read_bytes("__video_hoſt__.html").unwrap(), builtin);
        assert_eq!(vfs.read_bytes("__vıdeo_host__.html").unwrap(), builtin);
        // Decomposed dotted I (i + U+0307) folds to plain i in the reserved fold.
        assert_eq!(
            vfs.read_bytes("__vi\u{0307}deo_host__.html").unwrap(),
            builtin
        );
        // Stacked dots and an internal FEFF fold to the same reserved
        // name (FEFF deletes, stacked U+0307 strips to a fixed point).
        assert_eq!(
            vfs.read_bytes("__vi\u{0307}\u{0307}deo_host__.html")
                .unwrap(),
            builtin
        );
        assert_eq!(
            vfs.read_bytes("__vi\u{FEFF}deo_host__.html").unwrap(),
            builtin
        );
        // Low-line skeletons (undertie / modifier low macron) fold to
        // `_` like FE4D, so these spellings shadow to the builtin too.
        assert_eq!(
            vfs.read_bytes("__video\u{203F}host__.html").unwrap(),
            builtin
        );
        assert_eq!(
            vfs.read_bytes("__video\u{02CD}host__.html").unwrap(),
            builtin
        );
        assert_eq!(fold_case("a\u{203F}b\u{02CD}c"), "a_b_c");
        // Byte-safe alias suffix extraction: a multi-byte char right
        // after the dot must not panic the `ht` suffix check (and a
        // non-`ht` extension is simply not the reserved alias).
        assert!(!is_video_host_alias("__vide~1.\u{00E9}"));
        assert!(!is_video_host_alias("__a3f9~1.\u{00E9}x"));
        assert!(is_video_host_alias("__vide~1.htm"));
        assert_eq!(
            vfs.read_bytes("__VIDE~1.\u{00E9}").is_err(),
            true,
            "multi-byte extension is not the reserved page (and must not panic)"
        );
        assert_eq!(fold_dos_char('\u{203F}'), '_');
        assert_eq!(fold_dos_char('\u{02CD}'), '_');
        // Fold-then-strip U+0307 for non-ASCII i sources (roman numeral,
        // fullwidth and dotless i all fold to plain `i`).
        assert_eq!(fold_case("\u{2160}\u{0307}"), "i");
        assert_eq!(fold_case("\u{FF29}\u{0307}"), "i");
        assert_eq!(fold_case("\u{0131}\u{0307}"), "i");
        // Stacked combining dots: a single replace pass left residue
        // (`i` + dot consumed, remaining dots survived) — the strip
        // loops to a fixed point at every site.
        assert_eq!(fold_case("i\u{0307}\u{0307}\u{0307}"), "i");
        assert_eq!(fold_case("I\u{0307}\u{0307}"), "i");
        assert_eq!(fold_case("\u{2160}\u{0307}\u{0307}"), "i");
        // Reserved compare collapses ALL multi-dot leaders and literal
        // dot runs (`..`, `...`) to the single host dot.
        for p in [
            "__video_host__\u{2026}html",
            "__video_host__\u{FE19}html",
            "__video_host__\u{22EF}html",
            // FE30: folds to ':' in `fold_str` but to '.' in the
            // reserved-compare normalization — sanitize must normalize
            // the leader before its colon reject so this spelling
            // reaches `open_asset`'s reserved guard as the host page.
            "__video_host__\u{FE30}html",
            "__video_host__..html",
            "__video_host__...html",
        ] {
            assert_eq!(vfs.read_bytes(p).unwrap(), builtin, "{p}");
        }
        // Trailing-junk / ADS spellings of the reserved page normalize
        // in sanitize (before its trailing/colon rejects) to the
        // canonical reserved name, so they shadow to the builtin
        // exactly like the dot-collapse spellings above.
        for p in [
            "__video_host__.html.",
            "__video_host__.html..",
            "__video_host__.html,",
            "__video_host__.html\u{3002}",
            "__video_host__\u{FE30}html",
            "__video_host__.html:hidden",
            "__video_host__.html:",
            "__VIDE~1.HTM.",
            "./__video_host__.html.",
        ] {
            assert_eq!(
                WeVirtualFileSystem::sanitize_virtual_path(p).unwrap(),
                "__video_host__.html",
                "{p}"
            );
            assert_eq!(vfs.read_bytes(p).unwrap(), builtin, "{p}");
        }
        // Default-ignorable code points delete in the fold (UTS #39
        // skeleton): ZWSP inside the reserved name still resolves to the
        // builtin, and a mixed ignorable string folds away entirely.
        assert_eq!(
            vfs.read_bytes("__vi\u{200B}deo_host__.html").unwrap(),
            builtin
        );
        assert_eq!(
            fold_case("a\u{200B}b\u{00AD}c\u{FE0F}d\u{E0100}e\u{2060}f\u{061C}g\u{180E}\u{180F}h"),
            "abcdefgh"
        );
        // Completed UTS #39 skeleton sets and multi-solidus expansions.
        assert_eq!(fold_str("a\u{FF89}b"), "a/b");
        assert_eq!(fold_str("a\u{0586}b"), "a$b");
        assert_eq!(fold_str("a\u{00B8}b"), "a,b");
        assert_eq!(fold_str("a\u{0903}b"), "a:b");
        assert_eq!(fold_str("a\u{145C1}b"), "a_b");
        assert_eq!(fold_str("a\u{2AFB}b"), "a///b");
        assert_eq!(fold_str("a\u{2AFD}b"), "a//b");
        assert_eq!(fold_str("a\u{244A}b"), "a\\\\b");
        // UTS #39 dot skeletons: single-dot forms fold to '.', the Lisu
        // tone marks to '..' / '.,', proportion/squared-four-dot to
        // '::' — in the string fold, the per-char DOS shim (first char),
        // and through `compat_fold` (the `fold_str` fallback path).
        assert_eq!(
            fold_str("a\u{0701}b\u{0702}c\u{0660}d\u{06F0}e\u{1D16D}f\u{ABEC}g\u{A60E}h\u{A4F8}i\u{10A50}j\u{1ECAE}k"),
            "a.b.c.d.e.f.g.h.i.j.k"
        );
        assert_eq!(fold_str("a\u{A4FA}b"), "a..b");
        assert_eq!(fold_str("a\u{A4FB}b"), "a.,b");
        assert_eq!(fold_str("a\u{2237}b\u{2E2C}c"), "a::b::c");
        assert_eq!(fold_dos_char('\u{0701}'), '.');
        assert_eq!(fold_dos_char('\u{A4FA}'), '.');
        assert_eq!(fold_dos_char('\u{2237}'), ':');
        assert_eq!(fold_dos_char('\u{2E2C}'), ':');
        assert!(WeVirtualFileSystem::sanitize_virtual_path("\u{A4FA}").is_err());
        // Dot-fold segments drop like literal `.` (Windows folds
        // U+3002/U+FF0E/U+FF61 to `.`; a ZWSP next to a dot deletes in
        // the fold), so a dot-prefixed reserved name collapses to the
        // root reserved name instead of slipping past its guard.
        for p in [
            "\u{3002}/__video_host__.html",
            "\u{FF0E}/__video_host__.html",
            "\u{FF61}/__video_host__.html",
            ".\u{200B}/__video_host__.html",
        ] {
            assert_eq!(
                WeVirtualFileSystem::sanitize_virtual_path(p).unwrap(),
                "__video_host__.html",
                "{p:?}"
            );
            assert_eq!(vfs.read_bytes(p).unwrap(), builtin, "{p:?}");
        }
        assert_eq!(
            WeVirtualFileSystem::sanitize_virtual_path("a/\u{3002}/b").unwrap(),
            "a/b"
        );
        // A segment folding to `..` stays traversal.
        assert!(WeVirtualFileSystem::sanitize_virtual_path("\u{3002}\u{3002}/x").is_err());
        assert!(WeVirtualFileSystem::sanitize_virtual_path("a\u{2237}b").is_err());
        assert!(WeVirtualFileSystem::sanitize_virtual_path("a\u{2AFD}b").is_err());
        assert!(WeVirtualFileSystem::sanitize_virtual_path("a\u{244A}b").is_err());
        // Multi-char UTS #39 skeletons (colon-equals / equals-colon /
        // rule-delayed / reverse-solidus-preceding-subset / superset-
        // preceding-solidus / per-mille family): the folded segment
        // carries a hidden ':' / '\' / '/', so sanitize rejects each.
        assert_eq!(fold_str("a\u{2254}b"), "a:=b");
        assert_eq!(fold_str("a\u{2255}b"), "a=:b");
        assert_eq!(fold_str("a\u{29F4}b"), "a:\u{2192}b");
        assert_eq!(fold_str("a\u{27C8}b"), "a\\b");
        assert_eq!(fold_str("a\u{27C9}b"), "a/b");
        assert_eq!(fold_str("a\u{2030}b"), "a%/00b");
        assert_eq!(fold_str("a\u{2031}b"), "a%/000b");
        assert_eq!(fold_str("a\u{0609}b"), "a%/00b");
        assert_eq!(fold_str("a\u{060A}b"), "a%/000b");
        // Percent slash skeletons fold to "%/" (never a bare '%',
        // including fullwidth FF05 ahead of the FF range arm), and the
        // Lisu A4FE skeleton ends in '.': each folded segment carries
        // a hidden separator/trailing dot and must reject.
        for (src, folded) in [
            ("a\u{066A}b", "a%/b"),
            ("a\u{2052}b", "a%/b"),
            ("a\u{FE6A}b", "a%/b"),
            ("a\u{FF05}b", "a%/b"),
        ] {
            assert_eq!(fold_str(src), folded, "{src:?}");
            assert!(
                WeVirtualFileSystem::sanitize_virtual_path(src).is_err(),
                "{src:?} folds to a hidden '/' and must reject"
            );
        }
        assert_eq!(fold_str("a\u{A4FE}"), "a-.");
        assert!(WeVirtualFileSystem::sanitize_virtual_path("a\u{A4FE}").is_err());
        // Remaining Default_Ignorable ranges delete in the fold.
        assert_eq!(
            fold_case(
                "a\u{FFF0}b\u{FFF8}c\u{E0002}d\u{E001F}e\u{E0080}f\u{E00FF}g\u{E01F0}h\u{E0FFF}i"
            ),
            "abcdefghi"
        );
        // U+29F7 (reverse solidus with horizontal stroke) folds to
        // '\\' like its 29F5/29F9 mates, and the interlinear
        // annotation anchors FFF9–FFFB delete with the other
        // Default_Ignorable specials.
        assert_eq!(fold_dos_char('\u{29F7}'), '\\');
        assert_eq!(fold_str("a\u{29F7}b"), "a\\b");
        assert!(WeVirtualFileSystem::sanitize_virtual_path("a\u{29F7}b").is_err());
        assert_eq!(fold_case("a\u{FFF9}b\u{FFFA}c\u{FFFB}d"), "abcd");
        for p in [
            "a\u{2254}b",
            "a\u{2255}b",
            "a\u{29F4}b",
            "a\u{27C8}b",
            "a\u{27C9}b",
            "a\u{2030}b",
            "a\u{2031}b",
            "a\u{0609}b",
            "a\u{060A}b",
        ] {
            assert!(
                WeVirtualFileSystem::sanitize_virtual_path(p).is_err(),
                "{p:?} folds to a hidden separator/colon and must reject"
            );
        }
        // Roman-numeral / parenthesized-digit / ordinal compatibility folds.
        assert_eq!(fold_dos_char('\u{216D}'), 'c');
        assert_eq!(fold_dos_char('\u{2474}'), '1');
        assert_eq!(fold_dos_char('\u{2488}'), '1');
        assert_eq!(fold_dos_char('\u{00AA}'), 'a');
        assert_eq!(fold_dos_char('\u{1DBB}'), 'z');
        // Completed fold families: mathematical alphanumerics, squared /
        // outlined / segmented forms, letterlike singles, modifier
        // capitals, multi-char expansions, and line-separator whitespace.
        assert_eq!(fold_str("\u{1D400}\u{1D41A}\u{1D7CE}"), "aa0"); // 𝐀𝐚𝟎
        assert_eq!(fold_str("\u{1D455}"), "\u{1D455}"); // hole: unassigned, unfolded
        assert_eq!(fold_case("\u{1F130}\u{1F12B}\u{1F12C}"), "acr"); // 🄰🄫🄬
        assert_eq!(fold_case("\u{1CCD6}\u{1CCF9}\u{1FBF0}"), "a90");
        assert_eq!(fold_case("\u{2102}\u{2113}\u{2134}\u{2145}"), "clod"); // ℂℓℴⅅ
        assert_eq!(fold_case("\u{A7F1}\u{2C7D}\u{2071}"), "svi"); // ꟱ꜝⁱ
                                                                  // Dot leaders expand per NFKC, except FE30 whose UTS #39 skeleton
                                                                  // is a single colon (the fold_str colon arm wins over compat).
        assert_eq!(
            fold_str("a\u{2025}b\u{2026}c\u{FE19}d\u{FE30}e"),
            "a..b...c...d:e"
        );
        assert_eq!(fold_str("\u{FB05}\u{FB06}"), "stst");
        assert_eq!(fold_case("\u{2161}\u{2167}\u{2175}"), "iiviiivi");
        assert_eq!(fold_str("\u{2469}\u{2473}"), "1020"); // circled ten/twenty
                                                          // Digit full stops keep their dot (single and tens, BMP + supplement);
                                                          // the per-char DOS shim keeps only the digit.
        assert_eq!(fold_str("\u{2488}\u{2490}"), "1.9.");
        assert_eq!(fold_str("\u{2491}\u{249B}"), "10.20.");
        assert_eq!(fold_str("\u{1F100}\u{1F102}"), "0.1,");
        assert_eq!(fold_dos_char('\u{2488}'), '1');
        // Circled 21-50, ff-ligatures, IJ/LJ/NJ/DZ digraphs, enclosed
        // two/three-letter signs, parenthesized supplement capitals.
        assert_eq!(fold_str("\u{3251}\u{325F}\u{32B1}\u{32BF}"), "21353650");
        assert_eq!(fold_str("\u{FB00}\u{FB03}\u{FB04}"), "ffffiffl");
        assert_eq!(fold_case("\u{0132}\u{01C9}"), "ijlj");
        assert_eq!(fold_case("\u{01CA}\u{01F3}"), "njdz");
        assert_eq!(fold_case("\u{1F12D}\u{1F12E}\u{1F14E}"), "cdwzppv");
        assert_eq!(fold_case("\u{1F16A}\u{1F16C}\u{1F190}"), "mcmrdj");
        assert_eq!(fold_case("\u{1F110}\u{1F129}"), "az");
        assert_eq!(fold_case("\u{1F12A}\u{1F10B}"), "s0");
        assert_eq!(fold_case("\u{2C7C}\u{107A5}"), "jq");
        // Square-block / letterlike multi-char expansions.
        assert_eq!(
            fold_case("\u{33DA}\u{33CC}\u{3373}"),
            "prina u".replace(' ', "")
        );
        assert_eq!(fold_case("\u{33A1}\u{33A5}\u{3396}"), "m2m3ml");
        assert_eq!(fold_case("\u{2116}\u{2122}"), "notm");
        assert_eq!(fold_case("\u{33FF}"), "gal");
        // LF/CR fold to space in both folds (tab too in the DOS shim).
        assert_eq!(fold_str("a\nb\rc"), "a b c");
        assert_eq!(fold_dos_char('\n'), ' ');
        assert_eq!(fold_dos_char('\r'), ' ');
        assert_eq!(fold_dos_char('\t'), ' ');
        // U+FEFF deletes (Default_Ignorable), it does not fold to a
        // space: internal FEFF spellings join up instead of splitting.
        assert_eq!(fold_case("a\u{2028}b\u{000B}c\u{FEFF}d"), "a b cd");
        assert_eq!(
            fold_str("__vi\u{FEFF}deo_host__.html"),
            "__video_host__.html"
        );
        assert_eq!(fold_str("C\u{FEFF}OM1"), "com1");
        assert_eq!(fold_dos_char('\u{FEFF}'), '\u{FEFF}');
        assert_eq!(fold_dos_char('\u{2028}'), ' ');
        assert_eq!(fold_dos_char('\u{1D400}'), 'a'); // 𝐀 via compat (DOS stem uppercases later)
                                                     // DOS stem forms: trailing space before the dot, console devices, and
                                                     // superscript/subscript/fullwidth-folded device numbers are all reserved.
        for p in [
            "COM1 .txt",
            "CONIN$",
            "CONOUT$",
            "COM².txt",
            "COM₁.txt",
            "ＣＯＭ１.txt",
            "ⅭOM1.txt",
            "COM⑴.txt",
            "COM⒈.txt",
            "con,",
            // Mathematical-bold CON and a two-dot-leader traversal segment
            // (expands to `..` only through the String fold).
            "\u{1D402}\u{1D40E}\u{1D40D}.txt",
            "\u{2025}/secret",
        ] {
            assert!(
                WeVirtualFileSystem::sanitize_virtual_path(p).is_err(),
                "{p} must be rejected"
            );
        }
    }

    #[test]
    fn missing_packages_are_skipped() {
        let tmp = TempDir::new("nopkg");
        let vfs = WeVirtualFileSystem::mount(tmp.0.clone(), tmp.0.join("core"));
        assert!(vfs.scene_pkg.is_none() && vfs.gifscene_pkg.is_none());
        assert!(vfs.exists("shaders/commands/copy.vert"));
    }

    #[cfg(unix)]
    #[test]
    fn symlink_escaping_the_wallpaper_dir_is_denied() {
        let tmp = TempDir::new("symlink");
        let (wall, outside) = (tmp.0.join("wall"), tmp.0.join("outside"));
        fs::create_dir_all(wall.join("sub")).unwrap();
        fs::create_dir_all(&outside).unwrap();
        fs::write(outside.join("secret.txt"), b"secret").unwrap();
        fs::write(wall.join("real.txt"), b"ok").unwrap();
        std::os::unix::fs::symlink(outside.join("secret.txt"), wall.join("link.txt")).unwrap();
        std::os::unix::fs::symlink(&outside, wall.join("sub/dir")).unwrap();
        std::os::unix::fs::symlink(wall.join("real.txt"), wall.join("inner.txt")).unwrap();

        let vfs = WeVirtualFileSystem::mount(wall.clone(), tmp.0.join("core"));
        assert_eq!(vfs.read_bytes("real.txt").unwrap(), b"ok");
        // A link that stays inside the folder is fine.
        assert_eq!(vfs.read_bytes("inner.txt").unwrap(), b"ok");
        for p in ["link.txt", "sub/dir/secret.txt"] {
            assert_eq!(
                vfs.read_bytes(p).unwrap_err().kind(),
                ErrorKind::PermissionDenied,
                "{p}"
            );
        }
        assert!(!vfs.exists("link.txt"));

        // The mounted folder itself may be reached through a symlink.
        let alias = tmp.0.join("alias");
        std::os::unix::fs::symlink(&wall, &alias).unwrap();
        let vfs = WeVirtualFileSystem::mount(alias, tmp.0.join("core"));
        assert_eq!(vfs.read_bytes("real.txt").unwrap(), b"ok");
    }

    #[cfg(unix)]
    #[test]
    fn hardlinked_file_is_denied() {
        let tmp = TempDir::new("hardlink");
        let wall = tmp.0.join("wall");
        let outside = tmp.0.join("outside.txt");
        fs::create_dir_all(&wall).unwrap();
        fs::write(&outside, b"secret").unwrap();
        fs::hard_link(&outside, wall.join("alias.txt")).unwrap();
        let vfs = WeVirtualFileSystem::mount(wall, tmp.0.join("core"));
        assert_eq!(
            vfs.read_bytes("alias.txt").unwrap_err().kind(),
            ErrorKind::PermissionDenied
        );
    }

    #[test]
    fn mapped_pkg_slice_is_bounds_checked() {
        let tmp = TempDir::new("oob");
        let mut bytes = build_pkg(&[("x.bin", b"abcd")]);
        bytes.truncate(bytes.len() - 2); // entry now extends past EOF
        let path = tmp.0.join("scene.pkg");
        fs::write(&path, bytes).unwrap();
        // Entry ranges are validated against the file length at index parse time, so
        // a truncated archive is rejected outright instead of yielding a slice that
        // reaches past the mapping.
        assert!(MappedPkg::open(&path).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn links_are_contained_and_plain_files_skip_canonicalize() {
        use std::os::unix::fs::symlink;
        let tmp = TempDir::new("links");
        let wall = tmp.0.join("wall");
        let outside = tmp.0.join("outside");
        fs::create_dir_all(wall.join("sub")).unwrap();
        fs::create_dir_all(&outside).unwrap();
        fs::write(wall.join("sub/a.txt"), b"plain").unwrap();
        fs::write(wall.join("real.txt"), b"real").unwrap();
        fs::write(outside.join("secret.txt"), b"secret").unwrap();
        symlink(outside.join("secret.txt"), wall.join("evil.txt")).unwrap();
        symlink(&outside, wall.join("evildir")).unwrap();
        symlink(wall.join("real.txt"), wall.join("inner.txt")).unwrap();

        let vfs = WeVirtualFileSystem::mount(wall, tmp.0.join("core"));
        assert_eq!(vfs.read_bytes("sub/a.txt").unwrap(), b"plain");
        assert_eq!(vfs.read_bytes("inner.txt").unwrap(), b"real");
        for p in ["evil.txt", "evildir/secret.txt"] {
            let err = vfs.read_bytes(p).unwrap_err();
            assert_eq!(err.kind(), ErrorKind::PermissionDenied, "{p}");
        }
        assert_eq!(
            vfs.read_bytes("missing.txt").unwrap_err().kind(),
            ErrorKind::NotFound
        );
    }

    #[cfg(unix)]
    #[test]
    fn dangling_link_falls_through_to_scene_pkg() {
        use std::os::unix::fs::symlink;
        let tmp = TempDir::new("dangling");
        let wall = tmp.0.join("wall");
        fs::create_dir_all(&wall).unwrap();
        fs::write(wall.join("scene.pkg"), build_pkg(&[("x.txt", b"from-pkg")])).unwrap();
        symlink(tmp.0.join("nowhere"), wall.join("x.txt")).unwrap();
        let vfs = WeVirtualFileSystem::mount(wall, tmp.0.join("core"));
        assert_eq!(vfs.read_bytes("x.txt").unwrap(), b"from-pkg");
    }

    #[cfg(unix)]
    #[test]
    fn unreadable_linked_file_falls_through_to_pkg() {
        // Linked branch: canonical target stays INSIDE the root but cannot
        // be opened (mode 000). The open error must fall through to the
        // next layer (scene.pkg), not abort the lookup — containment
        // escapes remain PermissionDenied (covered above).
        use std::os::unix::fs::symlink;
        use std::os::unix::fs::PermissionsExt;
        let tmp = TempDir::new("unreadablelink");
        let wall = tmp.0.join("wall");
        fs::create_dir_all(&wall).unwrap();
        fs::write(wall.join("scene.pkg"), build_pkg(&[("x.txt", b"from-pkg")])).unwrap();
        fs::write(wall.join("target.txt"), b"real").unwrap();
        fs::set_permissions(wall.join("target.txt"), fs::Permissions::from_mode(0o000)).unwrap();
        symlink(wall.join("target.txt"), wall.join("x.txt")).unwrap();
        let vfs = WeVirtualFileSystem::mount(wall.clone(), tmp.0.join("core"));
        assert_eq!(vfs.read_bytes("x.txt").unwrap(), b"from-pkg");
        let _ = fs::set_permissions(wall.join("target.txt"), fs::Permissions::from_mode(0o644));
    }

    #[test]
    fn fold_deletes_assigned_default_ignorables() {
        // Hangul/Khmer/halfwidth fillers and shorthand/musical format
        // controls are Default_Ignorable in UTS #39 and delete in the fold.
        assert_eq!(
            fold_str("x\u{115F}\u{1160}\u{17B4}\u{17B5}\u{3164}\u{FFA0}\u{1BCA0}\u{1BCA3}\u{1D173}\u{1D17A}y"),
            "xy"
        );
    }
}
