//! What the photo caption says: album names and camera settings (EXIF) for Photos API
//! wallpapers, and the clock text. The desktop renderer draws it (`truongpaper_renderer::
//! photo_overlay`).

use chrono::{DateTime, Local};
use rusqlite::{params, Connection, OptionalExtension};
use std::collections::{BTreeMap, HashMap};
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;
use truongpaper_core::{get_setting, set_setting, AppSettings, PhotoCaptionParts};
use truongpaper_renderer::OverlayText;

/// Album titles from the public catalog, `slug -> title` (settings key).
pub const SETTING_ALBUM_TITLES: &str = "album_titles";

/// Album name and camera settings of one photo.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PhotoCaption {
    pub album_slug: String,
    pub album: Option<String>,
    pub exif: Option<String>,
}

/// Which parts of the caption one display shows.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct OverlayPrefs {
    pub time: bool,
    pub album: bool,
    pub exif: bool,
}

impl OverlayPrefs {
    pub fn any(self) -> bool {
        self.time || self.album || self.exif
    }
}

impl From<PhotoCaptionParts> for OverlayPrefs {
    fn from(p: PhotoCaptionParts) -> Self {
        Self {
            time: p.time,
            album: p.album,
            exif: p.exif,
        }
    }
}

/// The caption settings of every display: a default plus displays with their own choice.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CaptionSettings {
    pub default: OverlayPrefs,
    pub by_monitor: BTreeMap<String, OverlayPrefs>,
}

impl CaptionSettings {
    pub fn from_settings(s: &AppSettings) -> Self {
        Self {
            default: OverlayPrefs {
                time: s.photo_show_time,
                album: s.photo_show_album,
                exif: s.photo_show_exif,
            },
            by_monitor: s
                .photo_caption_by_monitor
                .iter()
                .map(|(id, parts)| (id.clone(), OverlayPrefs::from(*parts)))
                .collect(),
        }
    }

    /// What `monitor_id` shows: its own choice, else the default.
    pub fn for_monitor(&self, monitor_id: &str) -> OverlayPrefs {
        self.by_monitor
            .get(monitor_id)
            .copied()
            .unwrap_or(self.default)
    }

    /// Whether any display may show some caption (photo files are only read then).
    pub fn any(&self) -> bool {
        self.default.any() || self.by_monitor.values().any(|p| p.any())
    }

    /// Whether any display may show an album name.
    pub fn album_anywhere(&self) -> bool {
        self.default.album || self.by_monitor.values().any(|p| p.album)
    }

    /// Whether any display may show the clock.
    pub fn time_anywhere(&self) -> bool {
        self.default.time || self.by_monitor.values().any(|p| p.time)
    }
}

/// The caption text for one frame.
pub fn overlay_text(
    prefs: OverlayPrefs,
    caption: Option<&PhotoCaption>,
    now: DateTime<Local>,
    clock_24h: bool,
) -> OverlayText {
    let time_format = if clock_24h { "%-H:%M" } else { "%-I:%M %p" };
    OverlayText {
        time: prefs.time.then(|| now.format(time_format).to_string()),
        date: prefs.time.then(|| now.format("%A, %B %-d").to_string()),
        album: caption
            .filter(|_| prefs.album)
            .and_then(|c| c.album.clone()),
        exif: caption.filter(|_| prefs.exif).and_then(|c| c.exif.clone()),
    }
}

/// `day-6-dresden` -> `Day 6 Dresden` (used until the catalog title is known).
pub fn title_from_slug(slug: &str) -> String {
    slug.split('-')
        .filter(|w| !w.is_empty())
        .map(|w| {
            let mut chars = w.chars();
            match chars.next() {
                Some(first) => first.to_uppercase().chain(chars).collect::<String>(),
                None => String::new(),
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// Trims a stored title, treating whitespace-only values as absent.
/// Control characters are stripped first: a title carrying only
/// controls (or controls around padding) is absent, never a
/// control-only string handed to the overlay renderer.
/// Whether `c` is a Unicode *format* character (general category Cf):
/// zero-width/bidi controls that are not `is_control` (Cc) but still
/// must not reach the overlay renderer — a bidi override
/// (`U+202E`) or invisible joiner in a stored title could visually
/// reorder or hide caption text.
fn is_format_char(c: char) -> bool {
    matches!(c as u32,
        0x00AD
        | 0x0600..=0x0605
        | 0x061C
        | 0x06DD
        | 0x070F
        | 0x0890..=0x0891
        | 0x08E2
        | 0x180E
        | 0x200B..=0x200F
        | 0x202A..=0x202E
        | 0x2060..=0x2064
        | 0x2066..=0x206F
        | 0xFEFF
        | 0xFFF9..=0xFFFB
        | 0x110BD
        | 0x110CD
        | 0x13430..=0x13438
        | 0x1BCA0..=0x1BCA3
        | 0x1D173..=0x1D182
        | 0xE0001
        | 0xE0020..=0xE007F)
}

fn clean_title(title: String) -> Option<String> {
    let title: String = title
        .chars()
        .filter(|c| !c.is_control() && !is_format_char(*c))
        .collect();
    let title = title.trim().to_string();
    (!title.is_empty()).then_some(title)
}

/// The canonical album-slug key, via the core slug parser's equivalence:
/// URL, path, query/fragment and trailing-slash spellings of one album
/// (`https://…/album/Foo-Bar?x=1`, `/album/foo-bar/`, `foo-bar`) all key
/// identically, as do padded/uppercased spellings. A value with no
/// canonical slug (blank, or not slug-shaped at all) has no key (`""`),
/// matching every other slug consumer in the app.
fn canonical_album_slug(slug: &str) -> String {
    truongpaper_core::parse_album_slug(slug).unwrap_or_default()
}

/// Enforces the stored catalog-title caps (`MAX_ALBUM_TITLE_ENTRIES` /
/// `MAX_ALBUM_TITLE_BYTES`) on a map loaded from disk: a crafted or
/// legacy oversized stored map is truncated deterministically (sorted
/// canonical keys, first entries within both caps kept) instead of
/// flowing unbounded into every read path.
fn cap_album_titles(titles: HashMap<String, String>) -> HashMap<String, String> {
    // Canonicalize + dedupe FIRST, with exactly `known_album_title`'s
    // winner rule (exact canonical key, then smallest stored key,
    // first valid title): raw stored keys that canonicalize to one
    // slug are one entry, so they must neither consume two cap slots
    // nor let a padded twin outrank the title a lookup would return.
    let mut entries: Vec<(String, String, String)> = titles
        .into_iter()
        .map(|(stored_slug, title)| {
            let slug = canonical_album_slug(&stored_slug);
            (stored_slug, slug, title)
        })
        .collect();
    entries.sort_by(|a, b| {
        a.1.cmp(&b.1)
            .then_with(|| {
                let a_exact = a.0 == a.1;
                let b_exact = b.0 == b.1;
                b_exact.cmp(&a_exact)
            })
            .then_with(|| a.0.cmp(&b.0))
    });
    let mut titles: HashMap<String, String> = HashMap::new();
    for (_stored_slug, slug, title) in entries {
        if slug.is_empty() || titles.contains_key(&slug) {
            continue;
        }
        if let Some(clean) = clean_title(title) {
            titles.insert(slug, clean);
        }
    }
    if titles.len() <= MAX_ALBUM_TITLE_ENTRIES
        && titles
            .iter()
            .map(|(slug, title)| slug.len() + title.len())
            .sum::<usize>()
            <= MAX_ALBUM_TITLE_BYTES
    {
        return titles;
    }
    let mut keys: Vec<String> = titles.keys().cloned().collect();
    keys.sort();
    let mut kept: HashMap<String, String> = HashMap::new();
    let mut kept_bytes = 0usize;
    for key in keys {
        let title = titles.remove(&key).unwrap_or_default();
        let entry_bytes = key.len() + title.len();
        if kept.len() >= MAX_ALBUM_TITLE_ENTRIES
            || kept_bytes.saturating_add(entry_bytes) > MAX_ALBUM_TITLE_BYTES
        {
            continue;
        }
        kept_bytes += entry_bytes;
        kept.insert(key, title);
    }
    kept
}

/// The catalog title for one canonical `slug` among possibly several
/// stored keys that canonicalize to it (legacy padded/uppercased/URL
/// spellings): deterministic winner — the exact canonical key first,
/// then the lexicographically smallest stored key — skipping blank
/// titles (first *valid* wins). HashMap iteration order must never
/// decide which title a caption shows.
fn catalog_title_for_slug(titles: &HashMap<String, String>, slug: &str) -> Option<String> {
    let mut candidates: Vec<(&String, &String)> = titles
        .iter()
        .filter(|(stored_slug, _)| canonical_album_slug(stored_slug) == slug)
        .collect();
    candidates.sort_by(|a, b| {
        let a_exact = a.0 == slug;
        let b_exact = b.0 == slug;
        b_exact.cmp(&a_exact).then_with(|| a.0.cmp(b.0))
    });
    candidates
        .into_iter()
        .find_map(|(_, title)| clean_title(title.clone()))
}

/// Album title for a slug: a saved album, then the cached catalog, then `None`.
/// Whitespace-only stored titles count as absent in both sources. The slug
/// is canonicalized (trim + lowercase) for both lookups, so a legacy
/// padded/uppercased stored spelling still matches.
pub fn known_album_title(conn: &Connection, slug: &str) -> Option<String> {
    let slug = canonical_album_slug(slug);
    if slug.is_empty() {
        return None;
    }
    // Saved albums: exact canonical row first, else the oldest
    // canonical-equivalent legacy-spelling row (padded/uppercased slug).
    let saved: Option<String> = conn
        .query_row(
            "SELECT title FROM saved_albums WHERE album_slug = ?1 AND title <> ''",
            params![slug],
            |r| r.get(0),
        )
        .optional()
        .ok()
        .flatten()
        .and_then(clean_title)
        .or_else(|| {
            // Oldest equivalent row first (deterministic SQL order), and
            // the first *valid* title among equivalents wins: a
            // whitespace-only title on the oldest twin must not shadow
            // a later twin's real title (nor fall through to catalog).
            let mut stmt = conn
                .prepare(
                    "SELECT album_slug, title FROM saved_albums WHERE title <> '' \
                     ORDER BY added_at ASC, album_slug ASC",
                )
                .ok()?;
            let rows: Vec<(String, String)> = stmt
                .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))
                .ok()?
                .flatten()
                .collect();
            rows.into_iter()
                .filter(|(stored_slug, _)| canonical_album_slug(stored_slug) == slug)
                .find_map(|(_, title)| clean_title(title))
        });
    saved.or_else(|| {
        // Capped load: canonicalize + dedupe under the catalog caps
        // before the lookup, so an oversized crafted stored map is
        // bounded to the same kept set `all_album_titles` enforces
        // instead of scanning every stored key per caption.
        get_setting::<HashMap<String, String>>(conn, SETTING_ALBUM_TITLES)
            .ok()
            .flatten()
            .map(cap_album_titles)
            .and_then(|titles| catalog_title_for_slug(&titles, &slug))
    })
}

/// Caps for the stored catalog-title map, consistent with the catalog
/// fetch bounds (at most 50 pages × 100 albums): the stored map can
/// never legitimately exceed them, so an unbounded growth path (or a
/// crafted oversized stored map re-saved here) is truncated instead of
/// persisted without limit.
const MAX_ALBUM_TITLE_ENTRIES: usize = 5_000;
const MAX_ALBUM_TITLE_BYTES: usize = 1024 * 1024;

/// Stores catalog titles for later captions. Slug keys are canonicalized
/// (trim + lowercase; whitespace-only slugs dropped) and the stored map
/// is capped by entry count and total slug+title bytes.
pub fn store_album_titles<'a>(
    conn: &Connection,
    albums: impl IntoIterator<Item = (&'a str, &'a str)>,
) {
    // Re-key any existing map canonically first (legacy padded/uppercased
    // keys dedupe onto their canonical slug, blank slugs/titles drop).
    let mut titles: HashMap<String, String> = HashMap::new();
    let existing: HashMap<String, String> = get_setting(conn, SETTING_ALBUM_TITLES)
        .ok()
        .flatten()
        .unwrap_or_default();
    // Deterministic canonical dedupe of the loaded map (exact canonical
    // key first, then smallest stored key; first valid title wins) —
    // HashMap iteration order must not pick between legacy spellings or
    // between a blank and a real title for the same slug.
    let mut existing_entries: Vec<(String, String, String)> = existing
        .into_iter()
        .map(|(stored_slug, title)| {
            let slug = canonical_album_slug(&stored_slug);
            (stored_slug, slug, title)
        })
        .collect();
    existing_entries.sort_by(|a, b| {
        a.1.cmp(&b.1)
            .then_with(|| {
                let a_exact = a.0 == a.1;
                let b_exact = b.0 == b.1;
                b_exact.cmp(&a_exact)
            })
            .then_with(|| a.0.cmp(&b.0))
    });
    for (_stored_slug, slug, title) in existing_entries {
        if let Some(title) = clean_title(title) {
            if !slug.is_empty() && !titles.contains_key(&slug) {
                titles.insert(slug, title);
            }
        }
    }
    // Truncate an oversized loaded map BEFORE the cap checks in the
    // insert loop below: with the loaded map already over a cap, every
    // incoming entry — even a replacement of an existing key, which
    // adds no new entry — failed `new_count`/`new_total` and was
    // skipped, so fresh catalog titles never landed and the post-loop
    // truncation then kept (or dropped) the stale titles instead.
    if titles.len() > MAX_ALBUM_TITLE_ENTRIES
        || titles
            .iter()
            .map(|(slug, title)| slug.len() + title.len())
            .sum::<usize>()
            > MAX_ALBUM_TITLE_BYTES
    {
        let mut keys: Vec<String> = titles.keys().cloned().collect();
        keys.sort();
        let mut kept: HashMap<String, String> = HashMap::new();
        let mut kept_bytes = 0usize;
        for key in keys {
            let title = titles.remove(&key).unwrap_or_default();
            let entry_bytes = key.len() + title.len();
            if kept.len() >= MAX_ALBUM_TITLE_ENTRIES
                || kept_bytes.saturating_add(entry_bytes) > MAX_ALBUM_TITLE_BYTES
            {
                continue;
            }
            kept_bytes += entry_bytes;
            kept.insert(key, title);
        }
        titles = kept;
    }
    let mut total_bytes: usize = titles
        .iter()
        .map(|(slug, title)| slug.len() + title.len())
        .sum();
    for (slug, title) in albums {
        let slug = canonical_album_slug(slug);
        let Some(title) = clean_title(title.to_string()) else {
            continue;
        };
        if slug.is_empty() {
            continue;
        }
        // Bytes accounting: replacing an existing key frees its old
        // entry bytes; a new key that would breach either cap is skipped
        // (older stored titles keep their slots).
        let replaced_bytes = titles
            .get(&slug)
            .map(|old| slug.len() + old.len())
            .unwrap_or(0);
        let entry_bytes = slug.len() + title.len();
        let new_total = total_bytes
            .saturating_sub(replaced_bytes)
            .saturating_add(entry_bytes);
        let new_count = titles.len() + usize::from(!titles.contains_key(&slug));
        if new_count > MAX_ALBUM_TITLE_ENTRIES || new_total > MAX_ALBUM_TITLE_BYTES {
            continue;
        }
        total_bytes = new_total;
        titles.insert(slug, title);
    }
    if let Err(err) = set_setting(conn, SETTING_ALBUM_TITLES, &titles) {
        tracing::warn!("could not store album titles: {err}");
    }
}

/// Caption for a cached photo. `album` falls back to a title made from the slug.
/// Caption for a cached photo. `known_title` is [`known_album_title`] (looked up under the
/// database lock); the file is read here, outside it. Without a known title the album name is
/// made from the slug.
pub fn caption_for(album_slug: &str, known_title: Option<String>, file: &Path) -> PhotoCaption {
    caption_for_in(album_slug, known_title, file, None)
}

/// [`caption_for`] with the caller-provided cache root: when `photos_root` is
/// given, the EXIF read is confined to direct children of that root (see
/// [`read_exif_line_in`]); the album text is unaffected either way.
pub fn caption_for_in(
    album_slug: &str,
    known_title: Option<String>,
    file: &Path,
    photos_root: Option<&Path>,
) -> PhotoCaption {
    // A whitespace-only slug or known title is not a title: trim both, fall back from a
    // blank known title to the slug-derived one, and drop an empty result entirely.
    // The slug canonicalizes (URL/padded/uppercased spellings key
    // identically to the stored titles — see `canonical_album_slug`)
    // instead of carrying the caller's raw spelling into the caption.
    let slug_owned = canonical_album_slug(album_slug);
    let slug = slug_owned.as_str();
    // `clean_title` (not a bare trim): control characters are stripped
    // first, so a control-only or control-padded known title is treated
    // as absent instead of reaching the overlay renderer verbatim.
    let known = known_title.and_then(clean_title);
    let album = (!slug.is_empty())
        .then(|| known.unwrap_or_else(|| title_from_slug(slug)))
        .filter(|t| !t.trim().is_empty());
    PhotoCaption {
        album_slug: slug.to_string(),
        album,
        exif: read_exif_line_in(file, photos_root),
    }
}

/// Every known album title (saved albums win over catalog titles), `slug -> title`.
/// Whitespace-only titles are skipped in both sources (a blank saved title must not
/// shadow a real catalog title), and surviving titles are trimmed.
pub fn all_album_titles(conn: &Connection) -> HashMap<String, String> {
    // Canonical slug keys throughout: catalog entries are re-keyed
    // (whitespace-only slugs and titles drop, padded/uppercased/URL
    // legacy keys dedupe onto the canonical slug), and saved albums
    // key canonically too, winning over catalog titles. Duplicate
    // canonical keys resolve deterministically (catalog: exact key,
    // then smallest stored key, first valid title; saved: exact row,
    // then oldest, first valid) — never by HashMap/DB iteration order.
    // The stored catalog map's caps are enforced on load, so an
    // oversized crafted blob cannot flow unbounded into every status.
    let mut titles: HashMap<String, String> = HashMap::new();
    let stored: HashMap<String, String> = get_setting(conn, SETTING_ALBUM_TITLES)
        .ok()
        .flatten()
        .unwrap_or_default();
    let stored = cap_album_titles(stored);
    let mut catalog_entries: Vec<(String, String, String)> = stored
        .into_iter()
        .map(|(stored_slug, title)| {
            let slug = canonical_album_slug(&stored_slug);
            (stored_slug, slug, title)
        })
        .collect();
    catalog_entries.sort_by(|a, b| {
        a.1.cmp(&b.1)
            .then_with(|| {
                let a_exact = a.0 == a.1;
                let b_exact = b.0 == b.1;
                b_exact.cmp(&a_exact)
            })
            .then_with(|| a.0.cmp(&b.0))
    });
    for (_stored_slug, slug, title) in catalog_entries {
        if let Some(clean) = clean_title(title) {
            if !slug.is_empty() && !titles.contains_key(&slug) {
                titles.insert(slug, clean);
            }
        }
    }
    if let Ok(mut stmt) = conn.prepare(
        "SELECT album_slug, title FROM saved_albums WHERE title <> '' \
         ORDER BY added_at ASC, album_slug ASC",
    ) {
        if let Ok(rows) =
            stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))
        {
            let mut saved_rows: Vec<(String, String)> = rows.flatten().collect();
            // Exact-spelling rows outrank legacy equivalents (stable
            // sort keeps the SQL oldest-first order within each rank),
            // then the first valid saved title per canonical slug wins
            // over catalog titles and later twins.
            saved_rows.sort_by_key(|(stored_slug, _)| {
                usize::from(*stored_slug != canonical_album_slug(stored_slug))
            });
            let mut saved_seen: std::collections::HashSet<String> =
                std::collections::HashSet::new();
            for (stored_slug, title) in saved_rows {
                let slug = canonical_album_slug(&stored_slug);
                if slug.is_empty() || saved_seen.contains(&slug) {
                    continue;
                }
                if let Some(clean) = clean_title(title) {
                    saved_seen.insert(slug.clone());
                    titles.insert(slug, clean);
                }
            }
        }
    }
    titles
}

// ---------------------------------------------------------------------------------------------
// EXIF
// ---------------------------------------------------------------------------------------------

/// Camera settings read from a JPEG's EXIF block.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct CameraSettings {
    pub make: Option<String>,
    pub model: Option<String>,
    pub focal_length_mm: Option<f64>,
    pub f_number: Option<f64>,
    pub exposure_s: Option<f64>,
    pub iso: Option<u32>,
    /// Exact EXIF rationals `(numerator, denominator)` behind `f_number` /
    /// `exposure_s`, kept alongside the `f64` values: formatting the binary
    /// `f64` misrounds exact decimal halves (95/100 is stored as
    /// 0.94999… and formatted to "0.9" instead of the half-up "1.0"), so
    /// [`CameraSettings::line`] rounds from these instead whenever present.
    pub f_number_rational: Option<(u32, u32)>,
    pub exposure_rational: Option<(u32, u32)>,
}

impl CameraSettings {
    /// Whether any field carries a usable reading: a TIFF block that
    /// parsed to all-defaults (readable IFD0, no known tags) is NOT
    /// usable — the JPEG walks continue past it to a later APP1 that
    /// may carry the real EXIF instead of returning the empty block.
    fn has_usable_setting(&self) -> bool {
        self.make.is_some()
            || self.model.is_some()
            || self.focal_length_mm.is_some_and(|f| f > 0.0)
            || self.f_number.is_some_and(|f| f > 0.0)
            || self.exposure_s.is_some_and(|t| t > 0.0)
            || self.iso.is_some_and(|iso| iso > 0)
            || self.f_number_rational.is_some_and(|(n, d)| n > 0 && d > 0)
            || self.exposure_rational.is_some_and(|(n, d)| n > 0 && d > 0)
    }

    /// Whether EVERY caption field carries a usable reading. The JPEG
    /// walks keep scanning later APP1 segments (merging into the
    /// accumulator) until this holds or the walk ends — a first APP1
    /// with only Make/Model must not shadow the exposure a second
    /// APP1 carries.
    fn is_complete(&self) -> bool {
        self.make.is_some()
            && self.model.is_some()
            && self.focal_length_mm.is_some_and(|f| f > 0.0)
            && (self.f_number.is_some_and(|f| f > 0.0)
                || self.f_number_rational.is_some_and(|(n, d)| n > 0 && d > 0))
            && (self.exposure_s.is_some_and(|t| t > 0.0)
                || self.exposure_rational.is_some_and(|(n, d)| n > 0 && d > 0))
            && self.iso.is_some_and(|iso| iso > 0)
    }

    /// Fills only fields this block leaves unset (or zero) from
    /// `other`: first valid reading wins per field, mirroring the
    /// duplicate-tag rule in [`parse_tiff`]. Rational/f64 pairs move
    /// together.
    fn merge_missing(&mut self, other: CameraSettings) {
        if self.make.is_none() {
            self.make = other.make;
        }
        if self.model.is_none() {
            self.model = other.model;
        }
        if self.focal_length_mm.is_none_or(|f| f == 0.0) {
            self.focal_length_mm = other.focal_length_mm;
        }
        if self.f_number.is_none_or(|f| f == 0.0) {
            self.f_number = other.f_number;
            self.f_number_rational = other.f_number_rational;
        }
        if self.exposure_s.is_none_or(|t| t == 0.0) {
            self.exposure_s = other.exposure_s;
            self.exposure_rational = other.exposure_rational;
        }
        if self.iso.is_none_or(|iso| iso == 0) {
            self.iso = other.iso;
        }
    }

    /// The accumulated block for a walk that is ending (SOS/EOF):
    /// `Some` only when at least one field is usable.
    fn take_if_usable(self) -> Option<CameraSettings> {
        self.has_usable_setting().then_some(self)
    }

    /// `Canon EOS R7 · 12mm · f/6.3 · 1/125s · ISO 100`; `None` when nothing is known.
    pub fn line(&self) -> Option<String> {
        let mut parts = Vec::new();
        if let Some(camera) = self.camera() {
            parts.push(camera);
        }
        if let Some(f) = self.focal_length_mm.filter(|f| *f > 0.0) {
            // Degenerate tiny focal lengths round to `0mm` at integer
            // precision — a nonsense caption for a real (if unusual)
            // reading. Show the decimal instead below 0.5mm.
            let rounded = f.round();
            if rounded >= 1.0 {
                parts.push(format!("{}mm", rounded as i64));
            } else if f < 0.05 {
                // Below the smallest tenth display: clamp to the
                // minimum decimal rather than printing `0mm`
                // (`trim_decimal(0.04)` rounds to tenths = 0).
                parts.push("0.1mm".to_string());
            } else {
                parts.push(format!("{}mm", trim_decimal(f)));
            }
        }
        if let Some(n) = self.f_number.filter(|n| *n > 0.0) {
            // Round from the exact EXIF rational when present (see
            // `f_number_rational`): the `f64` for 95/100 formats as 0.9.
            let shown = self
                .f_number_rational
                .filter(|(num, den)| *num > 0 && *den > 0)
                .map(|(num, den)| format_rational_tenths(num, den))
                .unwrap_or_else(|| trim_decimal(n));
            // Degenerate tiny f-numbers round to `f/0` at tenth
            // precision; clamp the display to the smallest tenth.
            let shown = if shown == "0" {
                "0.1".to_string()
            } else {
                shown
            };
            parts.push(format!("f/{shown}"));
        }
        if let Some(t) = self.exposure_s.filter(|t| *t > 0.0) {
            let rational = self
                .exposure_rational
                .filter(|(num, den)| *num > 0 && *den > 0);
            parts.push(if t < 1.0 {
                // `1/t` is `den/num`; round that half-up in integers from
                // the exact rational (floor((2*den + num) / (2*num))).
                let denom = rational
                    .map(|(num, den)| (2 * u64::from(den) + u64::from(num)) / (2 * u64::from(num)))
                    .unwrap_or_else(|| (1.0 / t).round() as u64);
                if denom <= 1 {
                    // Degenerate sub-second exposure whose reciprocal
                    // rounds to 1 (`1/1s`): show decimal seconds
                    // instead, which keeps the value the reader saw.
                    let shown = rational
                        .map(|(num, den)| format_rational_tenths(num, den))
                        .unwrap_or_else(|| trim_decimal(t));
                    format!("{shown}s")
                } else {
                    format!("1/{denom}s")
                }
            } else {
                let shown = rational
                    .map(|(num, den)| format_rational_tenths(num, den))
                    .unwrap_or_else(|| trim_decimal(t));
                format!("{shown}s")
            });
        }
        if let Some(iso) = self.iso.filter(|i| *i > 0) {
            parts.push(format!("ISO {iso}"));
        }
        (!parts.is_empty()).then(|| parts.join(" · "))
    }

    /// The model, prefixed with the brand when the model does not already name it.
    fn camera(&self) -> Option<String> {
        let model = self
            .model
            .as_deref()
            .map(str::trim)
            .filter(|m| !m.is_empty());
        let make = self
            .make
            .as_deref()
            .map(str::trim)
            .filter(|m| !m.is_empty());
        match (make, model) {
            (Some(make), Some(model)) => {
                let brand = make.split_whitespace().next().unwrap_or(make);
                if model.to_lowercase().starts_with(&brand.to_lowercase()) {
                    Some(model.to_string())
                } else {
                    Some(format!("{} {model}", title_case_brand(brand)))
                }
            }
            (None, Some(model)) => Some(model.to_string()),
            (Some(make), None) => Some(make.to_string()),
            (None, None) => None,
        }
    }
}

/// `NIKON` -> `Nikon`, `FUJIFILM` -> `Fujifilm`, `samsung` -> `Samsung`;
/// mixed-case brands stay as they are, as do short all-uppercase acronyms
/// (`LG`, `HTC`). All-lowercase brands are title-cased like all-uppercase
/// ones: EXIF makes such as `samsung`/`motorola`/`nokia` are common.
fn title_case_brand(brand: &str) -> String {
    let has_upper = brand.chars().any(|c| c.is_uppercase());
    let has_lower = brand.chars().any(|c| c.is_lowercase());
    if (has_upper && has_lower) || (has_upper && !has_lower && brand.len() <= 3) {
        return brand.to_string();
    }
    let lower = brand.to_lowercase();
    let mut chars = lower.chars();
    chars
        .next()
        .map(|c| c.to_uppercase().chain(chars).collect())
        .unwrap_or_default()
}

/// Formats `value` rounded half-up to one decimal place, dropping a
/// trailing `.0` (`0.95` -> `"1"`, `6.3` -> `"6.3"`, `2.5` -> `"2.5"`).
/// This is the `f64`-only fallback for settings built without an exact
/// rational: it scales by 10 and rounds in `f64` first instead of
/// formatting the binary value directly — `format!("{:.1}", 0.95)` sees
/// the stored 0.94999… and rounds down to 0.9, while `0.95 * 10.0` lands
/// exactly on 9.5 and rounds half-up to 10. Values the caller parsed from
/// EXIF carry their rational and never reach this (see
/// `f_number_rational`).
fn trim_decimal(v: f64) -> String {
    let tenths = (v * 10.0).round();
    if !tenths.is_finite() || tenths.abs() > 9.0e15 {
        let s = format!("{:.1}", v);
        return s.strip_suffix(".0").map(str::to_string).unwrap_or(s);
    }
    let sign = if tenths < 0.0 { "-" } else { "" };
    let tenths = tenths.abs() as u64;
    if tenths % 10 == 0 {
        format!("{sign}{}", tenths / 10)
    } else {
        format!("{sign}{}.{}", tenths / 10, tenths % 10)
    }
}

/// Formats the exact rational `num/den` rounded half-up to one decimal
/// place, dropping a trailing `.0` — integer arithmetic only, so exact
/// decimal halves round up (`95/100` -> `"1"`, `125/100` -> `"1.3"`).
/// `den` must be non-zero (callers filter).
fn format_rational_tenths(num: u32, den: u32) -> String {
    let (num, den) = (u64::from(num), u64::from(den));
    // Rounded tenths count: floor(10*num/den + 1/2) = floor((20*num + den) / (2*den)).
    let tenths = (20 * num + den) / (2 * den);
    if tenths % 10 == 0 {
        (tenths / 10).to_string()
    } else {
        format!("{}.{}", tenths / 10, tenths % 10)
    }
}

/// The caption line for a photo file, or `None` without EXIF.
pub fn read_exif_line(path: &Path) -> Option<String> {
    read_exif_line_in(path, None)
}

/// [`read_exif_line`] confined to a caller-provided cache root (`<app_data>/
/// wallpapers/photos`, see [`crate::data_dir::photos_root`]): with a root, only
/// direct children of that exact root are opened; without one, the root pinned
/// at first use ([`pin_photos_root`]) applies, and with no pin (pinning was
/// refused, e.g. a symlinked component) the read is denied outright rather
/// than falling back to any directory merely *named* `wallpapers/photos`.
pub fn read_exif_line_in(path: &Path, photos_root: Option<&Path>) -> Option<String> {
    // Confine to the photo cache layout first (callers only pass cached photos under
    // `<app_data>/wallpapers/photos/…`): a path outside it is never opened. The open
    // itself is no-follow + non-blocking, and the *opened* file is fstat-checked — a
    // path check followed by an open-by-path races a swap (a FIFO/device swapped in
    // after `is_file` would block the open forever; the non-blocking open cannot wedge
    // us, and the fd metadata check rejects anything that is not a regular file).
    let confined = match photos_root {
        Some(root) => confined_cache_path_in(path, root)?,
        None => confined_cache_path_in(path, PINNED_PHOTOS_ROOT.get()?)?,
    };
    let mut file = open_nonblocking(&confined)?;
    let metadata = file.metadata().ok()?;
    if !metadata.is_file() {
        return None;
    }
    // A hard link planted inside the cache root passes the path confinement
    // (it *is* the confined path) while naming a file outside it: refuse
    // multi-link files, on the opened fd's own metadata/handle.
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if metadata.nlink() > 1 {
            return None;
        }
    }
    #[cfg(windows)]
    if !crate::photo_preview::windows_link_count(&file).is_some_and(|links| links <= 1) {
        return None;
    }
    // Walk the JPEG segment headers from the opened file (seeking over
    // segment bodies) instead of reading a fixed-size head: a valid JPEG
    // whose EXIF APP1 sits beyond the first 256 KiB — large ICC/PS APP
    // segments first — still gets its caption. The walk is bounded in
    // total scanned bytes and segment count; see `exif_settings_from_jpeg`.
    exif_settings_from_jpeg(&mut file).and_then(|s| s.line())
}

/// The app-data photos root pinned at first use (by the preview server and the
/// desktop renderer, which know the real app-data dir): EXIF reads confine to
/// it instead of any directory merely *named* `wallpapers/photos`. First pin
/// wins; later pins (the same root in practice) are ignored.
static PINNED_PHOTOS_ROOT: std::sync::OnceLock<std::path::PathBuf> = std::sync::OnceLock::new();

/// Pins the photos cache root for [`read_exif_line`]'s confinement. The pin
/// is computed by no-follow walk from the app-data anchor (see
/// [`canonical_root_no_follow`]): canonicalizing the lexical root alone
/// would let a `wallpapers`/`photos` symlink swap redefine the root to its
/// target. A root that cannot be walked that way (missing, not a directory,
/// or any component a symlink) is *refused* — nothing is pinned, and
/// unpinned reads deny (see [`read_exif_line_in`]).
pub fn pin_photos_root(root: &Path) {
    if let Some(pinned) = canonical_root_no_follow(root) {
        let _ = PINNED_PHOTOS_ROOT.set(pinned);
    }
}

/// The canonical cache root for a lexical `root`, computed without letting
/// any component below the app-data anchor redefine it: the anchor
/// (`<app_data>` for the `wallpapers/photos` layout) is canonicalized — the
/// trusted creation path — then each remaining component (`wallpapers`,
/// `photos`) is walked with `symlink_metadata` and refused if it is a
/// symlink or not a directory. A root outside that layout is canonicalized
/// whole (no components below its own anchor to walk).
fn canonical_root_no_follow(root: &Path) -> Option<std::path::PathBuf> {
    // Component comparison is case-folded on Windows (the filesystem is
    // case-insensitive there: `Wallpapers\Photos`, `PHOTOS`, … denote
    // the same layout) and exact elsewhere (a differently-cased dir on
    // a case-sensitive filesystem is a different directory and must not
    // be walked as the cache layout).
    fn component_is(name: &std::ffi::OsStr, expected: &str) -> bool {
        #[cfg(windows)]
        {
            name.to_str()
                .is_some_and(|s| s.eq_ignore_ascii_case(expected))
        }
        #[cfg(not(windows))]
        {
            name == expected
        }
    }
    let (anchor, components): (&Path, &[&str]) =
        if root.file_name().is_some_and(|n| component_is(n, "photos"))
            && root
                .parent()
                .and_then(|p| p.file_name())
                .is_some_and(|n| component_is(n, "wallpapers"))
        {
            (root.parent()?.parent()?, &["wallpapers", "photos"])
        } else {
            (root, &[])
        };
    let mut current = std::fs::canonicalize(anchor).ok()?;
    for component in components {
        let next = current.join(component);
        let metadata = std::fs::symlink_metadata(&next).ok()?;
        if metadata.file_type().is_symlink() || !metadata.is_dir() {
            return None;
        }
        current = next;
    }
    Some(current)
}

/// The canonical form of `path` when it is a direct child of the given cache
/// `root`, else `None`. The root goes through the same no-follow walk as
/// the pin ([`canonical_root_no_follow`]) on every read — never a by-path
/// `canonicalize(root)`, which a swapped-in symlink component would
/// resolve to its target and happily confine against.
fn confined_cache_path_in(path: &Path, root: &Path) -> Option<std::path::PathBuf> {
    let canon = std::fs::canonicalize(path).ok()?;
    let root = canonical_root_no_follow(root)?;
    (canon.parent() == Some(root.as_path())).then_some(canon)
}

/// Whether `path` passes the same canonical confinement
/// [`read_exif_line_in`] applies before opening (a direct child of the
/// no-follow-walked cache `root`). Callers that treat "no EXIF line" as a
/// reason to *act* on the file (drop a stale cache entry) must check this
/// separately: confinement-refused also reads as `None`, and acting on
/// that `None` would delete files outside the cache root.
pub(crate) fn is_confined_cache_path(path: &Path, photos_root: &Path) -> bool {
    confined_cache_path_in(path, photos_root).is_some()
}

/// Opens `path` for reading without following any symlink component (fd-relative
/// `openat` walk on Unix, final-path verification on Windows — see
/// `photo_preview::open_no_follow_sync`), so a swapped-in symlink is refused rather
/// than followed and opening a FIFO/device cannot block before the caller can fstat
/// the descriptor (regular files ignore `O_NONBLOCK`).
fn open_nonblocking(path: &Path) -> Option<std::fs::File> {
    crate::photo_preview::open_no_follow_sync(path).ok()
}

/// Total bytes the EXIF segment walk may scan (headers + skipped/read
/// bodies) before giving up. Generous next to real metadata (an EXIF APP1
/// is at most ~64 KiB; preceding ICC/PS APP segments are the only way it
/// sits deep in the file), and the walk seeks over bodies, so reaching
/// the bound costs seeks, not reads.
const MAX_EXIF_HEADER_SCAN: u64 = 16 * 1024 * 1024;
/// Segment-count cap for the walk, on top of the byte bound: a crafted
/// file of minimal-length segments must not loop unboundedly either.
const MAX_JPEG_HEADER_SEGMENTS: usize = 8192;

/// Finds the EXIF APP1 segment of a JPEG by walking segment headers from
/// `reader` (seeking over non-EXIF bodies), bounded by
/// [`MAX_EXIF_HEADER_SCAN`] total scanned bytes and
/// [`MAX_JPEG_HEADER_SEGMENTS`] segments. Mirrors the slice walk in
/// [`parse_jpeg_exif`]: SOI required, 0xFF fill bytes skipped, standalone
/// markers (TEM/RSTn/SOI) carry no length, SOS/EOI end the search, an
/// APP1 body not starting `Exif\0\0` (e.g. XMP) is skipped like any other.
fn exif_settings_from_jpeg<R: Read + Seek>(reader: &mut R) -> Option<CameraSettings> {
    // Accumulator lives before the SOI read so every EOF/error exit
    // below returns whatever earlier APP1s found (partial first
    // APP1 fields survive a truncated later segment) instead of
    // discarding them with `None`.
    let mut acc = CameraSettings::default();
    let mut soi = [0u8; 2];
    match reader.read_exact(&mut soi) {
        Ok(()) => {}
        Err(_) => return acc.take_if_usable(),
    }
    if soi != [0xFF, 0xD8] {
        return acc.take_if_usable();
    }
    let mut scanned: u64 = 2;
    // Accumulates fields across APP1 segments: the walk continues
    // until every field is found (or SOS/EOF), merging each APP1's
    // missing fields into `acc` — a partial first APP1 must not
    // shadow fields only a later APP1 carries.
    for _ in 0..MAX_JPEG_HEADER_SEGMENTS {
        // Segment prefix: 0xFF, then any run of 0xFF fill bytes, then the
        // marker code. The fill run must be skipped as bytes (the first
        // non-FF byte is the code), not re-paired as fresh (0xFF, code)
        // pairs: an even-length fill run would otherwise read the code as
        // the next pair's prefix and abandon the walk (see the slice walk
        // in `parse_jpeg_exif`).
        let marker = {
            let mut byte = [0u8; 1];
            match reader.read_exact(&mut byte) {
                Ok(()) => {}
                Err(_) => return acc.take_if_usable(),
            }
            scanned += 1;
            if scanned > MAX_EXIF_HEADER_SCAN {
                return acc.take_if_usable();
            }
            if byte[0] != 0xFF {
                return acc.take_if_usable();
            }
            loop {
                // Chunked fill scan: a long run of 0xFF padding read one
                // byte at a time costs a syscall per byte. Read up to
                // 8 KiB (bounded by the remaining scan budget), scan
                // for the first non-FF byte, and seek back over the
                // chunk tail past the marker code so the reader sits
                // exactly after it — the length bytes that follow are
                // re-read by the segment parse below and counted there,
                // not here. An all-FF chunk is consumed whole and
                // counted whole against the same 16 MiB budget.
                let remaining = MAX_EXIF_HEADER_SCAN.saturating_sub(scanned);
                if remaining == 0 {
                    return acc.take_if_usable();
                }
                let mut chunk = [0u8; 8192];
                let want = (remaining as usize).min(chunk.len());
                let read = match reader.read(&mut chunk[..want]) {
                    Ok(read) => read,
                    Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(_) => return acc.take_if_usable(),
                };
                if read == 0 {
                    return acc.take_if_usable();
                }
                let Some(offset) = chunk[..read].iter().position(|&b| b != 0xFF) else {
                    scanned += read as u64;
                    if scanned > MAX_EXIF_HEADER_SCAN {
                        return acc.take_if_usable();
                    }
                    continue;
                };
                scanned += (offset + 1) as u64;
                if scanned > MAX_EXIF_HEADER_SCAN {
                    return acc.take_if_usable();
                }
                let leftover = read - (offset + 1);
                if leftover > 0 {
                    match reader.seek(SeekFrom::Current(-(leftover as i64))) {
                        Ok(_) => {}
                        Err(_) => return acc.take_if_usable(),
                    }
                }
                break chunk[offset];
            }
        };
        if marker == 0xD8 || (0xD0..=0xD7).contains(&marker) || marker == 0x01 {
            continue; // Standalone markers carry no length field.
        }
        if marker == 0xDA || marker == 0xD9 {
            // Image data starts (or the file ends): whatever the
            // APP1s walked so far found is the answer.
            return acc.take_if_usable();
        }
        let mut len_bytes = [0u8; 2];
        match reader.read_exact(&mut len_bytes) {
            Ok(()) => {}
            Err(_) => return acc.take_if_usable(),
        }
        scanned += 2;
        let len = u64::from(u16::from_be_bytes(len_bytes));
        // The length includes its own 2 bytes; below that the segment is
        // malformed (the slice walk's range check rejects it too).
        let Some(body_len) = len.checked_sub(2) else {
            return acc.take_if_usable();
        };
        scanned += body_len;
        if scanned > MAX_EXIF_HEADER_SCAN {
            return acc.take_if_usable();
        }
        if marker == 0xE1 {
            // APP1 bodies are at most 65533 bytes: buffer this one whole
            // (the previous head-read did the same) and hand its EXIF
            // payload to the TIFF parser, skipping non-EXIF APP1s (XMP).
            let mut body = vec![0u8; body_len as usize];
            match reader.read_exact(&mut body) {
                Ok(()) => {}
                Err(_) => return acc.take_if_usable(),
            }
            if body.starts_with(b"Exif\0\0") {
                // Merge this APP1's missing fields and keep walking
                // until every field is found: an APP1 whose TIFF does
                // not parse, parses to all-defaults, or is merely
                // partial must not end the walk — a later APP1 may
                // carry the rest of the real EXIF.
                if let Some(settings) = parse_tiff(&body[6..]) {
                    acc.merge_missing(settings);
                    if acc.is_complete() {
                        return Some(acc);
                    }
                }
            }
        } else {
            match reader.seek(SeekFrom::Current(body_len as i64)) {
                Ok(_) => {}
                Err(_) => return acc.take_if_usable(),
            }
        }
    }
    acc.take_if_usable()
}

/// Finds the EXIF APP1 segment of a JPEG and reads the camera settings.
pub fn parse_jpeg_exif(jpeg: &[u8]) -> Option<CameraSettings> {
    if jpeg.get(..2)? != [0xFF, 0xD8] {
        return None;
    }
    let mut pos = 2;
    // Accumulates fields across APP1 segments (mirrors the streaming
    // walk in `exif_settings_from_jpeg`).
    let mut acc = CameraSettings::default();
    while pos + 1 < jpeg.len() {
        if jpeg[pos] != 0xFF {
            return acc.take_if_usable();
        }
        // Skip any 0xFF fill bytes: padding FFs before the real marker code
        // are spec-legal, and treating the byte after the first FF as the
        // marker misreads the segment length that follows it.
        let mut marker_at = pos + 1;
        while marker_at < jpeg.len() && jpeg[marker_at] == 0xFF {
            marker_at += 1;
        }
        let Some(&marker) = jpeg.get(marker_at) else {
            return acc.take_if_usable();
        };
        if marker == 0xD8 || (0xD0..=0xD7).contains(&marker) || marker == 0x01 {
            pos = marker_at + 1;
            continue;
        }
        if marker == 0xDA || marker == 0xD9 {
            // Image data starts: whatever the APP1s walked so far
            // found is the answer.
            return acc.take_if_usable();
        }
        let (Some(&lo), Some(&hi)) = (jpeg.get(marker_at + 1), jpeg.get(marker_at + 2)) else {
            return acc.take_if_usable();
        };
        let len = u16::from_be_bytes([lo, hi]) as usize;
        // Segment layout from the FF prefix at `marker_at - 1`: marker byte,
        // two length bytes, then `len - 2` body bytes. A length below the
        // two length bytes themselves is malformed: checked ranges
        // (no wrapping/panicking slice arithmetic) reject the walk.
        if len < 2 {
            return acc.take_if_usable();
        }
        let Some(body_start) = marker_at.checked_add(3) else {
            return acc.take_if_usable();
        };
        let Some(body_end) = marker_at.checked_add(1).and_then(|at| at.checked_add(len)) else {
            return acc.take_if_usable();
        };
        let Some(body) = jpeg.get(body_start..body_end) else {
            return acc.take_if_usable();
        };
        if marker == 0xE1 && body.starts_with(b"Exif\0\0") {
            // Merge this APP1's missing fields and keep walking until
            // every field is found: an APP1 that does not parse, is
            // all-defaults, or is merely partial must not end the
            // walk (see the streaming reader above).
            if let Some(settings) = parse_tiff(&body[6..]) {
                acc.merge_missing(settings);
                if acc.is_complete() {
                    return Some(acc);
                }
            }
        }
        pos = marker_at + 1 + len;
    }
    acc.take_if_usable()
}

struct Tiff<'a> {
    data: &'a [u8],
    le: bool,
}

impl Tiff<'_> {
    fn u16(&self, at: usize) -> Option<u16> {
        let b = self.data.get(at..at + 2)?;
        Some(if self.le {
            u16::from_le_bytes([b[0], b[1]])
        } else {
            u16::from_be_bytes([b[0], b[1]])
        })
    }

    fn u32(&self, at: usize) -> Option<u32> {
        let b = self.data.get(at..at + 4)?;
        let b = [b[0], b[1], b[2], b[3]];
        Some(if self.le {
            u32::from_le_bytes(b)
        } else {
            u32::from_be_bytes(b)
        })
    }

    /// Signed counterpart of [`Self::u32`] for SRATIONAL (type 10) fields,
    /// whose numerator and denominator are `i32`, not `u32`.
    fn i32(&self, at: usize) -> Option<i32> {
        let b = self.data.get(at..at + 4)?;
        let b = [b[0], b[1], b[2], b[3]];
        Some(if self.le {
            i32::from_le_bytes(b)
        } else {
            i32::from_be_bytes(b)
        })
    }

    /// `(tag, type, count, entry offset)` of every entry in the IFD at `ifd`.
    fn entries(&self, ifd: usize) -> Vec<(u16, u16, u32, usize)> {
        let Some(n) = self.u16(ifd) else {
            return Vec::new();
        };
        // Cap the iteration by the bytes actually remaining: a
        // crafted count of 0xFFFF against a short buffer must not
        // spin 65k doomed reads (each entry needs 12 bytes after
        // the count). Entries past the buffer simply do not exist.
        let remaining = self.data.len().saturating_sub(ifd + 2);
        let capped = (n as usize).min(remaining / 12);
        (0..capped)
            .filter_map(|i| {
                let e = ifd + 2 + i * 12;
                Some((self.u16(e)?, self.u16(e + 2)?, self.u32(e + 4)?, e))
            })
            .collect()
    }

    /// Where an entry's value lives (inline when it fits in 4 bytes).
    fn value_at(&self, typ: u16, count: u32, entry: usize) -> Option<usize> {
        // A zero count has no value: its size-0 "inline" slot is the entry's
        // own value field, and reading it would surface the following bytes
        // (next entry / header) as a spurious value.
        if count == 0 {
            return None;
        }
        let size = match typ {
            1 | 2 | 7 => 1,
            3 => 2,
            4 | 9 => 4,
            5 | 10 => 8,
            _ => return None,
        } * count as usize;
        if size <= 4 {
            Some(entry + 8)
        } else {
            self.u32(entry + 8).map(|o| o as usize)
        }
    }

    fn ascii(&self, typ: u16, count: u32, entry: usize) -> Option<String> {
        if typ != 2 {
            return None;
        }
        let at = self.value_at(typ, count, entry)?;
        let bytes = self.data.get(at..at + count as usize)?;
        let end = bytes.iter().position(|b| *b == 0).unwrap_or(bytes.len());
        let raw: &[u8] = &bytes[..end];
        // Decode UTF-8 first (EXIF text is commonly UTF-8; byte-as-char
        // Latin-1 mapping mangled every multi-byte sequence into
        // mojibake), falling back to Latin-1 for legacy 8-bit text.
        let decoded = match std::str::from_utf8(raw) {
            Ok(utf8) => utf8.to_string(),
            Err(_) => raw.iter().map(|b| *b as char).collect(),
        };
        // Strip internal control characters (embedded NUL-adjacent junk,
        // escape sequences, stray bytes between words): they are never
        // legitimate caption text and would otherwise flow into the
        // rendered overlay / camera line verbatim.
        let s: String = decoded
            .chars()
            .filter(|c| !c.is_control() && !is_format_char(*c))
            .collect();
        let s = s.trim().to_string();
        (!s.is_empty()).then_some(s)
    }

    fn rational(&self, typ: u16, count: u32, entry: usize) -> Option<f64> {
        self.rational_pair(typ, count, entry)
            .map(|(n, d)| n as f64 / d as f64)
    }

    /// The exact `(numerator, denominator)` of a RATIONAL/SRATIONAL entry,
    /// so caption formatting can round from the stored integers instead of
    /// a binary `f64` approximation of them.
    fn rational_pair(&self, typ: u16, count: u32, entry: usize) -> Option<(u32, u32)> {
        if typ != 5 && typ != 10 {
            return None;
        }
        if count == 0 {
            return None;
        }
        let at = self.value_at(typ, count, entry)?;
        if typ == 10 {
            // SRATIONAL: both halves are signed. Reading them as `u32` turns
            // a negative numerator into a huge positive (e.g. -1/125s exposure
            // becomes ~34 million seconds), so read the `i32` pair and reject
            // any negative component — a negative exposure/f-number/focal
            // length is invalid here, like the other rejected rationals
            // (zero denominator, zero count) rather than a downstream value.
            let (n, d) = (self.i32(at)?, self.i32(at + 4)?);
            return (n >= 0 && d > 0).then_some((n as u32, d as u32));
        }
        let (n, d) = (self.u32(at)?, self.u32(at + 4)?);
        (d != 0).then_some((n, d))
    }

    fn integer(&self, typ: u16, count: u32, entry: usize) -> Option<u32> {
        if count == 0 {
            return None;
        }
        let at = self.value_at(typ, count, entry)?;
        match typ {
            3 => self.u16(at).map(u32::from),
            4 => self.u32(at),
            _ => None,
        }
    }
}

fn parse_tiff(data: &[u8]) -> Option<CameraSettings> {
    let le = match data.get(..2)? {
        b"II" => true,
        b"MM" => false,
        _ => return None,
    };
    // The TIFF magic (42, in the declared byte order) must follow the
    // byte-order mark: without it, arbitrary `II`/`MM`-prefixed bytes
    // parse as a plausible-looking IFD directory.
    let magic = match data.get(2..4)? {
        [lo, hi] => u16::from_le_bytes([*lo, *hi]),
        _ => return None,
    };
    let magic = if le { magic } else { magic.swap_bytes() };
    if magic != 42 {
        return None;
    }
    let tiff = Tiff { data, le };
    let ifd0 = tiff.u32(4)? as usize;
    // A bogus IFD0 offset (zero, or out of bounds for even the entry
    // count) is not an empty settings block: return `None` so the
    // segment walks continue to a later APP1 that may carry the real
    // EXIF, instead of returning `Some(default)` from this segment.
    if ifd0 == 0 || tiff.u16(ifd0).is_none() {
        return None;
    }
    let mut out = CameraSettings::default();
    let mut exif_ifd = None;
    // Memoized IFD entry lists per offset, plus a cap on distinct
    // ExifIFD-pointer probes: a crafted IFD0 can carry thousands of
    // duplicate 0x8769 pointers (repeats of one offset, or many
    // distinct invalid offsets), and re-building the entry list for
    // every one before the latch lands is quadratic rebuild work over
    // the segment. Each distinct offset is parsed once, and at most
    // `MAX_EXIF_POINTER_PROBES` distinct offsets are probed at all.
    const MAX_EXIF_POINTER_PROBES: usize = 16;
    let mut entries_cache: HashMap<usize, Vec<(u16, u16, u32, usize)>> = HashMap::new();
    // Duplicate tags keep the FIRST VALID value: a later duplicate —
    // valid or not — never overwrites an earlier valid read, and a
    // `None` result (undecodable duplicate) never erases one either.
    // A first duplicate that itself fails to decode leaves the field
    // unset, so a later valid duplicate still lands.
    for (tag, typ, count, entry) in tiff.entries(ifd0) {
        match tag {
            0x010F => {
                if out.make.is_none() {
                    out.make = tiff.ascii(typ, count, entry);
                }
            }
            0x0110 => {
                if out.model.is_none() {
                    out.model = tiff.ascii(typ, count, entry);
                }
            }
            0x8769 => {
                // An out-of-bounds (or zero) pointer does not lock:
                // only a pointer whose IFD carries at least one KNOWN
                // EXIF tag claims the slot (a readable count of zero,
                // a truncated first entry, or entries for tags this
                // parser never reads does not), so a later valid
                // duplicate pointer still wins.
                if exif_ifd.is_none() {
                    if let Some(ifd) = tiff.integer(typ, count, entry) {
                        // The latch requires a known tag that actually
                        // DECODES to a non-zero value under its entry's
                        // type/count: a known tag carrying the wrong type
                        // (ASCII exposure), a zero count, or an
                        // out-of-bounds value decodes to nothing and must
                        // not block a later valid duplicate pointer.
                        let decoded_known =
                            |(tag, etyp, ecount, eentry): &(u16, u16, u32, usize)| match *tag {
                                0x829A | 0x829D | 0x920A => tiff
                                    .rational_pair(*etyp, *ecount, *eentry)
                                    .is_some_and(|(n, _)| n > 0),
                                0x8827 => {
                                    tiff.integer(*etyp, *ecount, *eentry).is_some_and(|v| v > 0)
                                }
                                _ => false,
                            };
                        let ifd_usize = ifd as usize;
                        let probed_known = if entries_cache.contains_key(&ifd_usize) {
                            // Rebuild-free repeat probe (memoized above).
                            Some(
                                entries_cache[&ifd_usize]
                                    .iter()
                                    .any(|entry| decoded_known(entry)),
                            )
                        } else if entries_cache.len() >= MAX_EXIF_POINTER_PROBES {
                            // Probe budget spent: a later duplicate
                            // pointer no longer rebuilds/probes.
                            None
                        } else {
                            let entries = entries_cache
                                .entry(ifd_usize)
                                .or_insert_with(|| tiff.entries(ifd_usize));
                            Some(entries.iter().any(|entry| decoded_known(entry)))
                        };
                        if ifd != 0 && probed_known == Some(true) {
                            exif_ifd = Some(ifd);
                        }
                    }
                }
            }
            _ => {}
        }
    }
    if let Some(ifd) = exif_ifd {
        // Reuse the memoized probe list for the latched IFD (no rebuild).
        let exif_entries = entries_cache
            .get(&(ifd as usize))
            .cloned()
            .unwrap_or_else(|| tiff.entries(ifd as usize));
        for (tag, typ, count, entry) in exif_entries {
            match tag {
                // Duplicate guards treat a ZERO value as unset: a
                // first duplicate carrying `0` (a `0/125` exposure, a
                // `0` ISO, …) must not block a later valid duplicate —
                // zero counts as unset in every guard below. A later
                // zero never overwrites an earlier valid value.
                0x829A => {
                    if out.exposure_rational.is_none_or(|(n, d)| n == 0 || d == 0) {
                        out.exposure_rational = tiff.rational_pair(typ, count, entry);
                        out.exposure_s = out.exposure_rational.map(|(n, d)| n as f64 / d as f64);
                    }
                }
                0x829D => {
                    if out.f_number_rational.is_none_or(|(n, d)| n == 0 || d == 0) {
                        out.f_number_rational = tiff.rational_pair(typ, count, entry);
                        out.f_number = out.f_number_rational.map(|(n, d)| n as f64 / d as f64);
                    }
                }
                0x8827 => {
                    if out.iso.is_none_or(|iso| iso == 0) {
                        out.iso = tiff.integer(typ, count, entry);
                    }
                }
                0x920A => {
                    if out.focal_length_mm.is_none_or(|f| f == 0.0) {
                        out.focal_length_mm = tiff.rational(typ, count, entry);
                    }
                }
                _ => {}
            }
        }
    }
    Some(out)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use chrono::TimeZone;

    /// Little-endian TIFF with Make, Model and an EXIF IFD.
    pub(crate) fn sample_exif() -> Vec<u8> {
        let mut t: Vec<u8> = b"II*\0".to_vec();
        t.extend_from_slice(&8u32.to_le_bytes());
        // IFD0 at 8: 3 entries.
        let ifd0_len = 2 + 3 * 12 + 4;
        let strings_at = 8 + ifd0_len;
        let make = b"Canon\0";
        let model = b"Canon EOS R7\0";
        let exif_at = strings_at + make.len() + model.len();
        t.extend_from_slice(&3u16.to_le_bytes());
        let entry = |t: &mut Vec<u8>, tag: u16, typ: u16, count: u32, value: u32| {
            t.extend_from_slice(&tag.to_le_bytes());
            t.extend_from_slice(&typ.to_le_bytes());
            t.extend_from_slice(&count.to_le_bytes());
            t.extend_from_slice(&value.to_le_bytes());
        };
        entry(&mut t, 0x010F, 2, make.len() as u32, strings_at as u32);
        entry(
            &mut t,
            0x0110,
            2,
            model.len() as u32,
            (strings_at + make.len()) as u32,
        );
        entry(&mut t, 0x8769, 4, 1, exif_at as u32);
        t.extend_from_slice(&0u32.to_le_bytes());
        t.extend_from_slice(make);
        t.extend_from_slice(model);
        // EXIF IFD: 4 entries, rationals after it.
        let rationals_at = exif_at + 2 + 4 * 12 + 4;
        t.extend_from_slice(&4u16.to_le_bytes());
        entry(&mut t, 0x829A, 5, 1, rationals_at as u32);
        entry(&mut t, 0x829D, 5, 1, (rationals_at + 8) as u32);
        let mut iso = Vec::new();
        iso.extend_from_slice(&0x8827u16.to_le_bytes());
        iso.extend_from_slice(&3u16.to_le_bytes());
        iso.extend_from_slice(&1u32.to_le_bytes());
        iso.extend_from_slice(&100u16.to_le_bytes());
        iso.extend_from_slice(&[0, 0]);
        t.extend_from_slice(&iso);
        entry(&mut t, 0x920A, 5, 1, (rationals_at + 16) as u32);
        t.extend_from_slice(&0u32.to_le_bytes());
        for (n, d) in [(1u32, 125u32), (63, 10), (12, 1)] {
            t.extend_from_slice(&n.to_le_bytes());
            t.extend_from_slice(&d.to_le_bytes());
        }
        let mut jpeg = vec![0xFF, 0xD8, 0xFF, 0xE1];
        let len = (2 + 6 + t.len()) as u16;
        jpeg.extend_from_slice(&len.to_be_bytes());
        jpeg.extend_from_slice(b"Exif\0\0");
        jpeg.extend_from_slice(&t);
        jpeg.extend_from_slice(&[0xFF, 0xDA, 0, 2, 0xFF, 0xD9]);
        jpeg
    }

    #[test]
    fn reads_camera_settings_from_exif() {
        let settings = parse_jpeg_exif(&sample_exif()).unwrap();
        assert_eq!(
            settings.line().as_deref(),
            Some("Canon EOS R7 · 12mm · f/6.3 · 1/125s · ISO 100")
        );
    }

    #[test]
    fn exif_ifd_latch_requires_a_decoded_known_tag() {
        // The first ExifIFD pointer targets an IFD whose only known tag
        // (exposure) carries the wrong type and cannot decode: it must
        // not latch, so the second duplicate pointer to a valid IFD
        // (ISO 200) wins.
        let entry = |t: &mut Vec<u8>, tag: u16, typ: u16, count: u32, value: u32| {
            t.extend_from_slice(&tag.to_le_bytes());
            t.extend_from_slice(&typ.to_le_bytes());
            t.extend_from_slice(&count.to_le_bytes());
            t.extend_from_slice(&value.to_le_bytes());
        };
        let mut t: Vec<u8> = b"II*\0".to_vec();
        t.extend_from_slice(&8u32.to_le_bytes());
        // IFD0 at 8: two ExifIFD pointers (bad first, good second).
        let bad_at = 8 + 2 + 2 * 12 + 4;
        let good_at = bad_at + 2 + 12 + 4;
        t.extend_from_slice(&2u16.to_le_bytes());
        entry(&mut t, 0x8769, 4, 1, bad_at);
        entry(&mut t, 0x8769, 4, 1, good_at);
        t.extend_from_slice(&0u32.to_le_bytes());
        // Bad EXIF IFD: exposure tag with ASCII type (undecodable).
        t.extend_from_slice(&1u16.to_le_bytes());
        entry(&mut t, 0x829A, 2, 4, u32::from_le_bytes(*b"junk"));
        t.extend_from_slice(&0u32.to_le_bytes());
        // Good EXIF IFD: ISO 200 inline SHORT.
        t.extend_from_slice(&1u16.to_le_bytes());
        t.extend_from_slice(&0x8827u16.to_le_bytes());
        t.extend_from_slice(&3u16.to_le_bytes());
        t.extend_from_slice(&1u32.to_le_bytes());
        t.extend_from_slice(&200u16.to_le_bytes());
        t.extend_from_slice(&[0, 0]);
        t.extend_from_slice(&0u32.to_le_bytes());
        let settings = parse_tiff(&t).expect("TIFF parses");
        assert_eq!(settings.iso, Some(200));
    }

    #[test]
    fn cap_album_titles_canonicalizes_and_dedupes_like_known_lookup() {
        // Exact canonical spelling wins over a padded/upper twin.
        let mut titles = HashMap::new();
        titles.insert("Foo-Bar".to_string(), "Upper".to_string());
        titles.insert("foo-bar".to_string(), "Exact".to_string());
        titles.insert(
            " https://example.com/album/baz-qux?x=1 ".to_string(),
            "Baz".to_string(),
        );
        let capped = cap_album_titles(titles);
        assert_eq!(capped.len(), 2);
        assert_eq!(capped["foo-bar"], "Exact");
        assert_eq!(capped["baz-qux"], "Baz");
        // A blank exact title does not shadow a valid twin.
        let mut titles = HashMap::new();
        titles.insert("foo-bar".to_string(), "   ".to_string());
        titles.insert("FOO-BAR".to_string(), "Real".to_string());
        let capped = cap_album_titles(titles);
        assert_eq!(capped["foo-bar"], "Real");
    }

    #[test]
    fn tiff_magic_42_is_required() {
        // A bad magic after the byte-order mark is not a TIFF, even
        // when the rest parses as a plausible IFD.
        let mut bad = sample_exif();
        // Locate the TIFF header inside the JPEG APP1 segment.
        let at = bad.windows(2).position(|w| w == b"II").unwrap();
        bad[at + 2] = 99;
        bad[at + 3] = 0;
        assert_eq!(parse_jpeg_exif(&bad), None);
    }

    #[test]
    fn zero_count_tiff_values_are_absent() {
        // A count-0 entry has no value: reading its inline slot would surface
        // the following entry/header bytes as a spurious rational/integer.
        let mut data = vec![0u8; 64];
        // Plausible following bytes at the entry's value field (offset 18 for
        // an entry at 10): numerator 1, denominator 125 as LE u32s.
        data[18..22].copy_from_slice(&1u32.to_le_bytes());
        data[22..26].copy_from_slice(&125u32.to_le_bytes());
        let tiff = Tiff {
            data: &data,
            le: true,
        };
        assert_eq!(tiff.value_at(5, 0, 10), None);
        assert_eq!(tiff.rational(5, 0, 10), None);
        assert_eq!(tiff.integer(4, 0, 10), None);
        assert_eq!(tiff.integer(3, 0, 10), None);
    }

    #[test]
    fn srational_negative_components_are_rejected_not_read_as_huge() {
        // Entry at 10 (12 bytes: tag/type/count/value); its value field at 18
        // points at the rational pair at 30. SRATIONAL (type 10) halves are
        // signed: -1 must not read back as a huge u32 numerator.
        let mut data = vec![0u8; 64];
        data[18..22].copy_from_slice(&30u32.to_le_bytes());
        let pair = |data: &mut Vec<u8>, n: i32, d: i32| {
            data[30..34].copy_from_slice(&n.to_le_bytes());
            data[34..38].copy_from_slice(&d.to_le_bytes());
        };
        pair(&mut data, -1, 125);
        let tiff = Tiff {
            data: &data,
            le: true,
        };
        assert_eq!(tiff.rational_pair(10, 1, 10), None);
        assert_eq!(tiff.rational(10, 1, 10), None);
        drop(tiff);
        pair(&mut data, 1, -125);
        let tiff = Tiff {
            data: &data,
            le: true,
        };
        assert_eq!(tiff.rational_pair(10, 1, 10), None);
        drop(tiff);
        pair(&mut data, 1, 0);
        let tiff = Tiff {
            data: &data,
            le: true,
        };
        assert_eq!(tiff.rational_pair(10, 1, 10), None);
        drop(tiff);
        // A positive SRATIONAL still reads exactly.
        pair(&mut data, 1, 125);
        let tiff = Tiff {
            data: &data,
            le: true,
        };
        assert_eq!(tiff.rational_pair(10, 1, 10), Some((1, 125)));
        assert_eq!(tiff.rational(10, 1, 10), Some(1.0 / 125.0));
        // Unsigned RATIONAL (type 5) at the same bytes is unaffected.
        assert_eq!(tiff.rational_pair(5, 1, 10), Some((1, 125)));
    }

    #[test]
    fn camera_name_avoids_repeating_the_brand() {
        let s = |make: &str, model: &str| CameraSettings {
            make: Some(make.into()),
            model: Some(model.into()),
            ..Default::default()
        };
        assert_eq!(
            s("NIKON CORPORATION", "NIKON Z 6").line().as_deref(),
            Some("NIKON Z 6")
        );
        assert_eq!(
            s("FUJIFILM", "X-T5").line().as_deref(),
            Some("Fujifilm X-T5")
        );
        assert_eq!(
            s("SONY", "ILCE-7M4").line().as_deref(),
            Some("Sony ILCE-7M4")
        );
        // All-lowercase EXIF makes are title-cased too.
        assert_eq!(
            s("samsung", "SM-G998B").line().as_deref(),
            Some("Samsung SM-G998B")
        );
        assert_eq!(
            s("motorola", "Moto G").line().as_deref(),
            Some("Motorola Moto G")
        );
        assert_eq!(s("nokia", "3310").line().as_deref(), Some("Nokia 3310"));
        // Mixed-case brands stay as they are.
        assert_eq!(
            s("Casio", "EX-Z100").line().as_deref(),
            Some("Casio EX-Z100")
        );
    }

    #[test]
    fn exif_app1_after_ff_fill_bytes_is_found() {
        let sample = sample_exif();
        // Spec-legal 0xFF fill padding before the APP1 marker code.
        let mut filled = vec![0xFF, 0xD8, 0xFF, 0xFF, 0xFF];
        filled.extend_from_slice(&sample[2..]);
        let settings = parse_jpeg_exif(&filled).unwrap();
        assert_eq!(
            settings.line().as_deref(),
            Some("Canon EOS R7 · 12mm · f/6.3 · 1/125s · ISO 100")
        );
    }

    #[test]
    fn exif_stream_walk_skips_even_ff_fill_runs() {
        // Even-length 0xFF fill runs before the APP1 code: re-pairing
        // (0xFF, code) bytes reads the code as the next prefix and loses
        // the segment (the sweep then deletes the cached JPEG as
        // EXIF-less). One and three extra FFs (2- and 4-FF runs total,
        // counting APP1's own FF prefix in the sample) both work.
        let sample = sample_exif();
        // Includes fill runs spanning the 8 KiB chunked-scan reads and
        // their seek-back over the chunk tail past the marker code.
        for extra in [1usize, 3, 8191, 8192, 20_000] {
            let mut filled = vec![0xFF, 0xD8];
            filled.resize(2 + extra, 0xFF);
            filled.extend_from_slice(&sample[2..]);
            let mut cursor = std::io::Cursor::new(filled);
            let settings = exif_settings_from_jpeg(&mut cursor).unwrap();
            assert_eq!(
                settings.line().as_deref(),
                Some("Canon EOS R7 · 12mm · f/6.3 · 1/125s · ISO 100"),
                "{extra} extra FF fill bytes"
            );
        }
    }

    #[test]
    fn exif_app1_beyond_256kib_of_app_segments_is_found() {
        // Large ICC-style APP2 segments first push the APP1 past 256 KiB:
        // the old fixed-size head read missed it (and the photo was then
        // cached as EXIF-less). The segment walk seeks over the bodies.
        let sample = sample_exif();
        let mut jpeg = vec![0xFF, 0xD8];
        for _ in 0..5 {
            jpeg.extend_from_slice(&[0xFF, 0xE2]);
            jpeg.extend_from_slice(&(60_000u16 + 2).to_be_bytes());
            jpeg.resize(jpeg.len() + 60_000, b'x');
        }
        assert!(jpeg.len() > 256 * 1024);
        jpeg.extend_from_slice(&sample[2..]);
        let mut cursor = std::io::Cursor::new(jpeg);
        let settings = exif_settings_from_jpeg(&mut cursor).unwrap();
        assert_eq!(
            settings.line().as_deref(),
            Some("Canon EOS R7 · 12mm · f/6.3 · 1/125s · ISO 100")
        );

        // The segment-count cap bounds a crafted file of minimal-length
        // segments before it can walk forever to a late APP1.
        let mut crafted = vec![0xFF, 0xD8];
        for _ in 0..(MAX_JPEG_HEADER_SEGMENTS + 16) {
            crafted.extend_from_slice(&[0xFF, 0xE0, 0, 2]);
        }
        crafted.extend_from_slice(&sample[2..]);
        let mut cursor = std::io::Cursor::new(crafted);
        assert!(exif_settings_from_jpeg(&mut cursor).is_none());
    }

    #[test]
    fn f_number_and_exposure_round_half_up_from_exact_rationals() {
        // 95/100 stored as f64 is 0.94999…: formatting it directly yields
        // f/0.9. The exact rational rounds half-up to f/1.
        let s = CameraSettings {
            f_number: Some(95.0 / 100.0),
            f_number_rational: Some((95, 100)),
            ..Default::default()
        };
        assert_eq!(s.line().as_deref(), Some("f/1"));
        let s = CameraSettings {
            f_number: Some(63.0 / 10.0),
            f_number_rational: Some((63, 10)),
            ..Default::default()
        };
        assert_eq!(s.line().as_deref(), Some("f/6.3"));
        // Exposure at/above 1s rounds from its rational too (1.25s -> 1.3s),
        // and a sub-second exposure's reciprocal denominator likewise.
        let s = CameraSettings {
            exposure_s: Some(125.0 / 100.0),
            exposure_rational: Some((125, 100)),
            ..Default::default()
        };
        assert_eq!(s.line().as_deref(), Some("1.3s"));
        let s = CameraSettings {
            exposure_s: Some(1.0 / 40.0),
            exposure_rational: Some((1, 40)),
            ..Default::default()
        };
        assert_eq!(s.line().as_deref(), Some("1/40s"));
        // The f64-only fallback scales-and-rounds instead of formatting
        // the binary value directly.
        assert_eq!(trim_decimal(0.95), "1");
        assert_eq!(trim_decimal(6.3), "6.3");
        assert_eq!(trim_decimal(4.0), "4");
    }

    #[test]
    fn long_exposures_read_in_seconds() {
        let s = CameraSettings {
            exposure_s: Some(2.5),
            ..Default::default()
        };
        assert_eq!(s.line().as_deref(), Some("2.5s"));
    }

    #[test]
    fn files_without_exif_have_no_line() {
        assert!(parse_jpeg_exif(&[0xFF, 0xD8, 0xFF, 0xDA, 0, 2]).is_none());
        assert!(parse_jpeg_exif(b"not a jpeg").is_none());
    }

    #[test]
    fn slugs_become_readable_titles() {
        assert_eq!(title_from_slug("day-6-dresden"), "Day 6 Dresden");
        assert_eq!(title_from_slug(""), "");
    }

    #[test]
    fn displays_can_have_their_own_caption() {
        let mut s = AppSettings {
            photo_show_time: true,
            ..Default::default()
        };
        s.photo_caption_by_monitor.insert(
            "right".into(),
            PhotoCaptionParts {
                time: false,
                album: true,
                exif: true,
            },
        );
        s.photo_caption_by_monitor
            .insert("off".into(), PhotoCaptionParts::default());
        let c = CaptionSettings::from_settings(&s);
        // No entry: the default.
        assert_eq!(
            c.for_monitor("left"),
            OverlayPrefs {
                time: true,
                album: false,
                exif: false
            }
        );
        assert_eq!(
            c.for_monitor("right"),
            OverlayPrefs {
                time: false,
                album: true,
                exif: true
            }
        );
        assert!(!c.for_monitor("off").any());
        assert!(c.any() && c.album_anywhere() && c.time_anywhere());

        // Everything off by default, one display with only the album.
        let mut s = AppSettings::default();
        s.photo_caption_by_monitor.insert(
            "one".into(),
            PhotoCaptionParts {
                album: true,
                ..Default::default()
            },
        );
        let c = CaptionSettings::from_settings(&s);
        assert!(c.any() && c.album_anywhere() && !c.time_anywhere());
        assert!(!CaptionSettings::from_settings(&AppSettings::default()).any());
    }

    #[test]
    fn per_display_captions_survive_a_settings_round_trip() {
        let mut s = AppSettings::default();
        s.photo_caption_by_monitor.insert(
            "\\\\.\\DISPLAY2".into(),
            PhotoCaptionParts {
                time: true,
                album: false,
                exif: true,
            },
        );
        let json = serde_json::to_value(&s).unwrap();
        assert_eq!(
            json["photoCaptionByMonitor"]["\\\\.\\DISPLAY2"],
            serde_json::json!({ "time": true, "album": false, "exif": true })
        );
        let back: AppSettings = serde_json::from_value(json).unwrap();
        assert_eq!(back.photo_caption_by_monitor, s.photo_caption_by_monitor);
        // Settings saved before this field existed still load.
        let mut old = serde_json::to_value(AppSettings::default()).unwrap();
        old.as_object_mut().unwrap().remove("photoCaptionByMonitor");
        let old: AppSettings = serde_json::from_value(old).unwrap();
        assert!(old.photo_caption_by_monitor.is_empty());
    }

    #[test]
    fn clock_follows_the_settings() {
        let now = Local.with_ymd_and_hms(2026, 11, 16, 13, 7, 0).unwrap();
        let caption = PhotoCaption {
            album_slug: "day-6-dresden".into(),
            album: Some("Day 6 - Dresden".into()),
            exif: Some("ISO 100".into()),
        };
        let all = OverlayPrefs {
            time: true,
            album: true,
            exif: true,
        };
        let text = overlay_text(all, Some(&caption), now, false);
        assert_eq!(text.time.as_deref(), Some("1:07 PM"));
        let late = Local.with_ymd_and_hms(2026, 11, 16, 21, 5, 0).unwrap();
        assert_eq!(
            overlay_text(all, None, late, true).time.as_deref(),
            Some("21:05")
        );
        assert_eq!(text.date.as_deref(), Some("Monday, November 16"));
        assert_eq!(text.album.as_deref(), Some("Day 6 - Dresden"));
        let none = overlay_text(OverlayPrefs::default(), Some(&caption), now, false);
        assert!(none.is_empty());
    }

    #[test]
    fn degenerate_camera_line_values_never_render_zero() {
        // Tiny focal length: integer rounding would print `0mm`.
        let s = CameraSettings {
            focal_length_mm: Some(0.4),
            ..Default::default()
        };
        assert_eq!(s.line().as_deref(), Some("0.4mm"));
        // Sub-tenth focal length clamps to the minimum decimal, never `0mm`.
        let s = CameraSettings {
            focal_length_mm: Some(0.04),
            ..Default::default()
        };
        assert_eq!(s.line().as_deref(), Some("0.1mm"));
        let s = CameraSettings {
            focal_length_mm: Some(0.001),
            ..Default::default()
        };
        assert_eq!(s.line().as_deref(), Some("0.1mm"));
        // Tiny f-number: tenth rounding would print `f/0`.
        let s = CameraSettings {
            f_number: Some(0.04),
            f_number_rational: Some((1, 25)),
            ..Default::default()
        };
        assert_eq!(s.line().as_deref(), Some("f/0.1"));
        let s = CameraSettings {
            f_number: Some(0.04),
            ..Default::default()
        };
        assert_eq!(s.line().as_deref(), Some("f/0.1"));
        // Sub-second exposure whose reciprocal rounds to 1 shows
        // decimal seconds, not `1/1s`.
        let s = CameraSettings {
            exposure_s: Some(0.8),
            exposure_rational: Some((4, 5)),
            ..Default::default()
        };
        assert_eq!(s.line().as_deref(), Some("0.8s"));
        let s = CameraSettings {
            exposure_s: Some(0.9),
            ..Default::default()
        };
        assert_eq!(s.line().as_deref(), Some("0.9s"));
        // Ordinary sub-second fractions still use the reciprocal form.
        let s = CameraSettings {
            exposure_s: Some(0.5),
            ..Default::default()
        };
        assert_eq!(s.line().as_deref(), Some("1/2s"));
    }

    #[test]
    fn jpeg_walk_continues_to_later_app1_when_first_tiff_is_bad() {
        let sample = sample_exif();
        // Splice a bad-EXIF APP1 (right `Exif\0\0` prefix, garbage TIFF
        // payload) in ahead of the sample's APP1 segment.
        let mut bad = vec![0xFF, 0xD8, 0xFF, 0xE1, 0, 12];
        bad.extend_from_slice(b"Exif\0\0XX\x99\x99");
        bad.extend_from_slice(&sample[2..]);
        let via_slice = parse_jpeg_exif(&bad).expect("second APP1 parses (slice walk)");
        assert_eq!(
            via_slice.line().as_deref(),
            Some("Canon EOS R7 · 12mm · f/6.3 · 1/125s · ISO 100")
        );
        let mut cursor = std::io::Cursor::new(bad);
        let via_stream =
            exif_settings_from_jpeg(&mut cursor).expect("second APP1 parses (stream walk)");
        assert_eq!(via_stream, via_slice);
    }

    #[test]
    fn duplicate_tiff_tags_keep_first_valid_value() {
        // IFD0: Make (count-0 invalid), Make "Canon", Make "Nikon",
        // Model "EOS" (inline), Model "Bad" (later duplicate).
        let strings = b"Canon\0Nikon\0Bad\0";
        let n = 5u16;
        let strings_at = 8 + 2 + n as usize * 12 + 4;
        let canon_at = strings_at as u32;
        let nikon_at = canon_at + 6;
        let bad_at = nikon_at + 6;
        let mut t: Vec<u8> = b"II*\0".to_vec();
        t.extend_from_slice(&8u32.to_le_bytes());
        t.extend_from_slice(&n.to_le_bytes());
        let entry = |t: &mut Vec<u8>, tag: u16, typ: u16, count: u32, value: [u8; 4]| {
            t.extend_from_slice(&tag.to_le_bytes());
            t.extend_from_slice(&typ.to_le_bytes());
            t.extend_from_slice(&count.to_le_bytes());
            t.extend_from_slice(&value);
        };
        let ptr = |v: u32| v.to_le_bytes();
        // Make, count 0: undecodable — must not shadow the valid twin.
        entry(&mut t, 0x010F, 2, 0, ptr(0));
        entry(&mut t, 0x010F, 2, 6, ptr(canon_at));
        // Make again, valid but later: must NOT overwrite "Canon".
        entry(&mut t, 0x010F, 2, 6, ptr(nikon_at));
        // Model inline (4 bytes fit the value field).
        entry(&mut t, 0x0110, 2, 4, *b"EOS\0");
        // Model duplicate via offset: must NOT overwrite "EOS".
        entry(&mut t, 0x0110, 2, 4, ptr(bad_at));
        t.extend_from_slice(&0u32.to_le_bytes());
        t.extend_from_slice(strings);
        let settings = parse_tiff(&t).expect("tiff parses");
        assert_eq!(settings.make.as_deref(), Some("Canon"));
        assert_eq!(settings.model.as_deref(), Some("EOS"));
    }

    #[test]
    fn duplicate_zero_and_oob_exif_pointer_do_not_block_later_valid() {
        // Bogus IFD0 offset: no settings block at all (`None`, so a
        // later APP1 still gets its chance).
        let mut bogus: Vec<u8> = b"II*\0".to_vec();
        bogus.extend_from_slice(&9999u32.to_le_bytes());
        assert!(parse_tiff(&bogus).is_none());
        let mut zero_ifd0: Vec<u8> = b"II*\0".to_vec();
        zero_ifd0.extend_from_slice(&0u32.to_le_bytes());
        assert!(parse_tiff(&zero_ifd0).is_none());
        // Segment length < 2 in the slice walk: `None`, no panic.
        assert_eq!(
            parse_jpeg_exif(&[0xFF, 0xD8, 0xFF, 0xE1, 0, 1, 0xFF, 0xDA]),
            None
        );

        // IFD0: ExifIFD ptr OOB (9999), then a valid pointer.
        // EXIF IFD: exposure 0/125 then 1/125, f-number 0/10 then
        // 63/10, ISO 0 then 100, focal 0/1 then 12/1.
        let exif_at = 8 + 2 + 2 * 12 + 4;
        let rationals_at = exif_at + 2 + 8 * 12 + 4;
        let mut t: Vec<u8> = b"II*\0".to_vec();
        t.extend_from_slice(&8u32.to_le_bytes());
        t.extend_from_slice(&2u16.to_le_bytes());
        let entry = |t: &mut Vec<u8>, tag: u16, typ: u16, count: u32, value: [u8; 4]| {
            t.extend_from_slice(&tag.to_le_bytes());
            t.extend_from_slice(&typ.to_le_bytes());
            t.extend_from_slice(&count.to_le_bytes());
            t.extend_from_slice(&value);
        };
        entry(&mut t, 0x8769, 4, 1, 9999u32.to_le_bytes());
        entry(&mut t, 0x8769, 4, 1, (exif_at as u32).to_le_bytes());
        t.extend_from_slice(&0u32.to_le_bytes());
        t.extend_from_slice(&8u16.to_le_bytes());
        let rat = |i: u32| ((rationals_at as u32) + i * 8).to_le_bytes();
        entry(&mut t, 0x829A, 5, 1, rat(0)); // exposure 0/125
        entry(&mut t, 0x829A, 5, 1, rat(1)); // exposure 1/125
        entry(&mut t, 0x829D, 5, 1, rat(2)); // f-number 0/10
        entry(&mut t, 0x829D, 5, 1, rat(3)); // f-number 63/10
        entry(&mut t, 0x8827, 3, 1, [0, 0, 0, 0]); // ISO 0
        entry(&mut t, 0x8827, 3, 1, [100, 0, 0, 0]); // ISO 100
        entry(&mut t, 0x920A, 5, 1, rat(4)); // focal 0/1
        entry(&mut t, 0x920A, 5, 1, rat(5)); // focal 12/1
        t.extend_from_slice(&0u32.to_le_bytes());
        for (n, d) in [(0u32, 125u32), (1, 125), (0, 10), (63, 10), (0, 1), (12, 1)] {
            t.extend_from_slice(&n.to_le_bytes());
            t.extend_from_slice(&d.to_le_bytes());
        }
        let settings = parse_tiff(&t).expect("later valid duplicates win");
        assert_eq!(settings.exposure_rational, Some((1, 125)));
        assert_eq!(settings.f_number_rational, Some((63, 10)));
        assert_eq!(settings.iso, Some(100));
        assert_eq!(settings.focal_length_mm, Some(12.0));
    }

    #[test]
    fn caption_for_in_canonicalizes_the_slug() {
        let caption = caption_for_in(
            " https://example.com/album/Foo-Bar?x=1 ",
            None,
            Path::new("/nonexistent/photo.jpg"),
            None,
        );
        assert_eq!(caption.album_slug, "foo-bar");
        assert_eq!(caption.album.as_deref(), Some("Foo Bar"));
    }

    #[test]
    fn clean_title_strips_controls_and_treats_control_only_as_absent() {
        assert_eq!(
            clean_title("\u{1}hi\u{7} there\u{1b}".into()),
            Some("hi there".into())
        );
        assert_eq!(clean_title("\u{0}\u{1}\u{2}".into()), None);
        assert_eq!(clean_title(" \u{85} ".into()), None);
        assert_eq!(clean_title("  Plain  ".into()), Some("Plain".into()));
        // Format (Cf) characters — bidi overrides/isolates and
        // zero-width joiners/spaces — are stripped like controls, and
        // a format-only title is absent.
        assert_eq!(
            clean_title("hi\u{202E} there\u{200B}\u{2066}".into()),
            Some("hi there".into())
        );
        assert_eq!(clean_title("\u{200F}\u{FEFF}\u{2060}".into()), None);
    }

    #[test]
    fn format_char_classification_never_covers_ascii() {
        // Slice-97 leg: no ASCII codepoint is a Cf format char (the
        // ranges start well above ASCII), so plain caption text can
        // never be eaten by the format-char filter — while the real
        // Cf boundaries still classify as format.
        for code in 0u8..128 {
            let c = code as char;
            assert!(!is_format_char(c), "U+{code:04X} must not classify as Cf");
        }
        let printable_ascii: String = (0x20u8..=0x7Eu8).map(char::from).collect();
        assert_eq!(
            clean_title(printable_ascii.clone()),
            Some(printable_ascii.trim().to_string()),
            "printable ASCII survives the title cleanup untouched"
        );
        for cp in [
            0x00AD, 0x061C, 0x200B, 0x200F, 0x202A, 0x202E, 0x2060, 0x2064, 0x2066, 0xFEFF, 0xFFF9,
            0xE0001, 0xE0020, 0xE007F,
        ] {
            assert!(
                is_format_char(char::from_u32(cp).unwrap()),
                "U+{cp:04X} is a Cf format char"
            );
        }
        for cp in [0x00A9u32, 0x2000, 0x200A, 0x2010, 0x202F, 0x2065, 0xE0080] {
            assert!(
                !is_format_char(char::from_u32(cp).unwrap()),
                "U+{cp:04X} is just outside the Cf ranges"
            );
        }
    }

    #[test]
    fn exif_walk_continues_past_an_all_defaults_app1() {
        // First APP1: valid TIFF header + readable IFD0 with zero
        // entries (parses to all-defaults). The walk must continue
        // to the second APP1 carrying the real settings.
        let mut jpeg: Vec<u8> = vec![0xFF, 0xD8];
        let mut empty_tiff: Vec<u8> = b"II*\0".to_vec();
        empty_tiff.extend_from_slice(&8u32.to_le_bytes());
        empty_tiff.extend_from_slice(&0u16.to_le_bytes());
        empty_tiff.extend_from_slice(&0u32.to_le_bytes());
        let mut body: Vec<u8> = b"Exif\0\0".to_vec();
        body.extend_from_slice(&empty_tiff);
        jpeg.extend_from_slice(&[0xFF, 0xE1]);
        jpeg.extend_from_slice(&((body.len() + 2) as u16).to_be_bytes());
        jpeg.extend_from_slice(&body);
        // Second APP1: the shared sample (Make/Model + EXIF IFD).
        let sample = sample_exif();
        jpeg.extend_from_slice(&sample);
        let settings = parse_jpeg_exif(&jpeg).expect("second APP1 parses");
        assert_eq!(settings.make.as_deref(), Some("Canon"));
        // Streaming walk agrees.
        let mut cursor = std::io::Cursor::new(jpeg);
        let streamed =
            exif_settings_from_jpeg(&mut cursor).expect("second APP1 parses (stream walk)");
        assert_eq!(streamed.make.as_deref(), Some("Canon"));
    }

    #[test]
    fn partial_first_app1_merges_with_later_app1_and_survives_truncation() {
        // Slice-97 legs: a first APP1 carrying only Make must not
        // shadow the rest a later APP1 carries, and a truncated
        // later segment must return the partial accumulation rather
        // than discarding it — in BOTH walks.
        // Partial TIFF: IFD0 with only Make="Canon".
        let make = b"Canon\0";
        let strings_at = 8 + 2 + 12 + 4;
        let mut tiff: Vec<u8> = b"II*\0".to_vec();
        tiff.extend_from_slice(&8u32.to_le_bytes());
        tiff.extend_from_slice(&1u16.to_le_bytes());
        tiff.extend_from_slice(&0x010Fu16.to_le_bytes());
        tiff.extend_from_slice(&2u16.to_le_bytes());
        tiff.extend_from_slice(&(make.len() as u32).to_le_bytes());
        tiff.extend_from_slice(&(strings_at as u32).to_le_bytes());
        tiff.extend_from_slice(&0u32.to_le_bytes());
        tiff.extend_from_slice(make);
        let app1 = |body_tiff: &[u8]| -> Vec<u8> {
            let mut body = b"Exif\0\0".to_vec();
            body.extend_from_slice(body_tiff);
            let mut seg = vec![0xFF, 0xE1];
            seg.extend_from_slice(&((body.len() + 2) as u16).to_be_bytes());
            seg.extend_from_slice(&body);
            seg
        };
        // Partial first + full second APP1: merged complete.
        let sample = sample_exif();
        let mut merged = vec![0xFF, 0xD8];
        merged.extend_from_slice(&app1(&tiff));
        merged.extend_from_slice(&sample[2..]);
        let via_slice = parse_jpeg_exif(&merged).expect("merged settings (slice)");
        assert_eq!(
            via_slice.line().as_deref(),
            Some("Canon EOS R7 · 12mm · f/6.3 · 1/125s · ISO 100")
        );
        let mut cursor = std::io::Cursor::new(merged);
        let via_stream = exif_settings_from_jpeg(&mut cursor).expect("merged settings (stream)");
        assert_eq!(via_stream, via_slice);
        // Partial first + truncated second segment: partial survives.
        let mut truncated = vec![0xFF, 0xD8];
        truncated.extend_from_slice(&app1(&tiff));
        truncated.extend_from_slice(&[0xFF, 0xE1, 0x00, 0x20]);
        truncated.extend_from_slice(b"Exif\0\0II");
        let via_slice = parse_jpeg_exif(&truncated).expect("partial survives truncation (slice)");
        assert_eq!(via_slice.make.as_deref(), Some("Canon"));
        assert_eq!(via_slice.line().as_deref(), Some("Canon"));
        let mut cursor = std::io::Cursor::new(truncated);
        let via_stream =
            exif_settings_from_jpeg(&mut cursor).expect("partial survives truncation (stream)");
        assert_eq!(via_stream, via_slice);
    }

    #[test]
    fn store_album_titles_canonicalizes_keys_and_drops_blanks() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(truongpaper_core::SQLITE_SCHEMA_SQL)
            .unwrap();
        store_album_titles(
            &conn,
            [
                (" Foo-Bar ", " Foo Title "),
                ("blank-slug", "   "),
                ("https://example.com/album/Baz-Qux?x=1", "Baz Title"),
            ],
        );
        let titles: HashMap<String, String> =
            get_setting(&conn, SETTING_ALBUM_TITLES).unwrap().unwrap();
        assert_eq!(titles.len(), 2, "{titles:?}");
        assert_eq!(titles["foo-bar"], "Foo Title");
        assert_eq!(titles["baz-qux"], "Baz Title");
        // A later canonical twin replaces the stored title; the
        // canonical key (not the raw spelling) carries it.
        store_album_titles(&conn, [("FOO-BAR", "Newer Title")]);
        assert_eq!(
            known_album_title(&conn, " https://example.com/album/foo-bar "),
            Some("Newer Title".to_string())
        );
    }
}
