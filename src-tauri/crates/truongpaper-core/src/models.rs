//! Shared photo-cache model structs and their IPC shapes.

use serde::{Deserialize, Serialize};
use std::collections::HashMap;

/// Default on-disk photo cache budget: 2 GB (about 600 display-sized photos), so rotation has
/// plenty of variety from disk once the daily download budget is spent.
pub const DEFAULT_MAX_CACHE_BYTES: u64 = 2 * 1024 * 1024 * 1024;
/// The default cache budget of earlier builds; installs still on it move to
/// [`DEFAULT_MAX_CACHE_BYTES`] once.
pub const LEGACY_DEFAULT_MAX_CACHE_BYTES: u64 = 250 * 1024 * 1024;
/// Smallest cache budget the UI offers (100 MB).
pub const MIN_MAX_CACHE_BYTES: u64 = 100 * 1024 * 1024;
/// Largest cache budget the UI offers (10 GB).
pub const MAX_MAX_CACHE_BYTES: u64 = 10 * 1024 * 1024 * 1024;

/// Clamps a cache budget to the UI contract ([`MIN_MAX_CACHE_BYTES`]..=[`MAX_MAX_CACHE_BYTES`]),
/// so a stored or IPC-supplied value outside that range cannot disable or explode eviction.
pub fn clamp_max_cache_bytes(bytes: u64) -> u64 {
    bytes.clamp(MIN_MAX_CACHE_BYTES, MAX_MAX_CACHE_BYTES)
}

/// Parses either `https://iantruongphotography.com/album/bald-mountain-11-1` or
/// `bald-mountain-11-1` into a normalized (lower-case) album slug.
///
/// Returns `None` when the input is empty, contains characters other than
/// ASCII letters, digits and `-`, has leading/trailing/consecutive
/// hyphens, exceeds 256 characters, or carries extra path segments
/// after the first `/album/` slug segment.
pub fn parse_album_slug(input: &str) -> Option<String> {
    // Cut the query/fragment FIRST: a `/album/<other>` inside `?…`/`#…`
    // is not the path and must not override the real slug segment.
    let path = input
        .trim()
        .split(['?', '#'])
        .next()
        .unwrap_or("")
        .trim_end_matches('/');
    if path.is_empty() {
        return None;
    }
    // The FIRST `/album/` segment names the slug: a later nested
    // `/album/` segment (or any further path segment after the slug)
    // overrides nothing — a slug followed by more path is not a slug
    // URL at all and fails, instead of the last segment silently
    // winning over the real one. The marker search is case-insensitive
    // (an `/ALBUM/` extra-path URL must reject too, not fall through to
    // last-segment acceptance); the slug slice itself is taken as
    // spelled (ASCII-case search only, no whole-path lowercasing).
    let album_marker = path
        .as_bytes()
        .windows("/album/".len())
        .position(|w| w.eq_ignore_ascii_case(b"/album/"));
    let slug = if let Some(idx) = album_marker {
        let after = &path[idx + "/album/".len()..];
        if after.contains('/') {
            return None;
        }
        after
    } else if let Some(idx) = path.rfind('/') {
        &path[idx + 1..]
    } else {
        path
    };
    let slug = slug.trim().to_lowercase();
    // An empty-slug URL (`…/album`, `…/album/`) leaves the literal segment
    // `album` as the last path component — that is no slug at all, not an
    // album literally named "album".
    if slug.is_empty() || slug == "album" {
        return None;
    }
    // Bound and shape: at most 256 chars (the backup importer's slug cap,
    // in characters — a valid slug is ASCII-only below, so chars == bytes),
    // ASCII letters/digits/`-` only (mirroring the frontend parser), and
    // no leading/trailing/consecutive hyphens (edge hyphens admit
    // unbounded `-`-padded variants of one slug).
    if slug.chars().count() > 256
        || slug.starts_with('-')
        || slug.ends_with('-')
        || slug.contains("--")
        || !slug.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
    {
        return None;
    }
    Some(slug)
}

/// Photo orientation as stored in `photos_cache.orientation` / `photos_history.orientation`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Orientation {
    /// `width >= height`
    Landscape,
    /// `height > width`
    Portrait,
}

impl Orientation {
    /// Classifies display dimensions (after EXIF rotation).
    pub fn from_dimensions(width: u32, height: u32) -> Self {
        if height > width {
            Orientation::Portrait
        } else {
            Orientation::Landscape
        }
    }

    /// The exact string stored in SQLite.
    pub fn as_str(self) -> &'static str {
        match self {
            Orientation::Landscape => "landscape",
            Orientation::Portrait => "portrait",
        }
    }

    /// Strict parse of `"landscape"` / `"portrait"`.
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "landscape" => Some(Orientation::Landscape),
            "portrait" => Some(Orientation::Portrait),
            _ => None,
        }
    }
}

/// Which pool the rotation draws from (`settings.photo_filter_mode`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FilterMode {
    All,
    Featured,
    Albums,
}

/// Active selection filter for queue pops, refills and history resets.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PhotoFilter {
    /// Empty = all public photos; otherwise one or more enabled album slugs.
    pub album_slugs: Vec<String>,
    pub featured_only: bool,
    /// `Some("landscape")` or `Some("portrait")` when orientation filtering is enabled.
    pub required_orientation: Option<String>,
    pub auto_reset_history_on_exhaustion: bool,
    /// Photo API JPEG width tier (`width=` parameter) the deck is fetched at; `None` sends no
    /// width (the API's default tier).
    #[serde(default)]
    pub image_width: Option<u32>,
}

/// Sentinel slug for "Albums mode with no enabled albums": matches nothing, unlike the empty
/// list which means "all public photos". Deliberately not a valid album slug.
pub const NO_ALBUMS_SENTINEL: &str = "\u{1}truongpaper-no-albums";

impl PhotoFilter {
    /// Whether this filter can never match a photo (slugs were supplied but none is valid,
    /// including the [`NO_ALBUMS_SENTINEL`] for Albums-with-none-enabled).
    pub fn matches_nothing(&self) -> bool {
        !self.album_slugs.is_empty()
            && self
                .album_slugs
                .iter()
                .all(|s| parse_album_slug(s).is_none())
    }

    /// Typed view of [`PhotoFilter::required_orientation`]. Any value other than
    /// `"portrait"` is treated as landscape (matches the reference SQL).
    pub fn orientation(&self) -> Option<Orientation> {
        self.required_orientation.as_deref().map(|o| {
            if o == "portrait" {
                Orientation::Portrait
            } else {
                Orientation::Landscape
            }
        })
    }

    /// Key of the API photo pool (albums and featured flag), shared by every width tier.
    /// Supplied-but-all-invalid slugs (Albums with none enabled) get their own `!none` pool so
    /// they never share the all-photos deck.
    pub fn pool_key(&self) -> String {
        let mut slugs: Vec<String> = self
            .album_slugs
            .iter()
            .filter_map(|s| parse_album_slug(s))
            .collect();
        slugs.sort();
        slugs.dedup();
        if slugs.is_empty() && self.matches_nothing() {
            return format!("f={};a=!none", u8::from(self.featured_only));
        }
        format!("f={};a={}", u8::from(self.featured_only), slugs.join(","))
    }

    /// Canonical key identifying the API photo list for `photo_deck`: the pool plus the width
    /// tier (each tier lists its own image links, and photos narrower than a tier are left out
    /// of it). Independent of display orientation and exhaustion auto-reset so one deck serves
    /// all monitors.
    pub fn deck_key(&self) -> String {
        match self.image_width {
            Some(width) => format!("{};w={width}", self.pool_key()),
            None => self.pool_key(),
        }
    }
}

/// One entry in the shuffled local `photo_deck` table returned by `GET /v1/photos`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeckPhotoEntry {
    pub id: String,
    pub album_slug: String,
    pub album_url: String,
    pub image_url: String,
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub bytes: u64,
    pub featured: bool,
    pub fallback_used: bool,
}

/// Next photo to show from `photo_deck`, with whether its file is already cached on disk.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeckCandidate {
    pub entry: DeckPhotoEntry,
    pub sort_order: i64,
    pub already_on_disk: bool,
}

/// Settings that drive [`PhotoFilter`] construction (`settings` table keys).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PhotoSettings {
    pub filter_mode: FilterMode,
    pub featured_only: bool,
    pub exhaustion_auto_reset: bool,
    pub max_cache_bytes: u64,
}

impl Default for PhotoSettings {
    fn default() -> Self {
        Self {
            filter_mode: FilterMode::All,
            featured_only: false,
            exhaustion_auto_reset: true,
            max_cache_bytes: DEFAULT_MAX_CACHE_BYTES,
        }
    }
}

/// Result of checking an API candidate against local state before downloading it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CandidateStatus {
    UniqueAndUnseen,
    AlreadyInUnusedQueue,
    AlreadyInHistory,
    Blacklisted,
    OrientationMismatch,
}

/// Full `photos_cache` row.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CachedPhotoRow {
    pub id: String,
    /// Relative to the app data dir: `wallpapers/photos/<id>.jpg`.
    pub file_path: String,
    pub file_present: bool,
    pub album_slug: String,
    pub album_url: String,
    pub featured: bool,
    pub fallback_used: bool,
    pub width: u32,
    pub height: u32,
    pub orientation: String,
    pub bytes: u64,
    pub is_favorite: bool,
    pub downloaded_at: i64,
    pub last_shown_at: Option<i64>,
    pub shown_count: u32,
}

/// Values needed to insert a freshly downloaded photo into the unused queue.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewCachedPhoto {
    pub id: String,
    pub rel_path: String,
    pub album_slug: String,
    pub album_url: String,
    pub featured: bool,
    pub fallback_used: bool,
    pub width: u32,
    pub height: u32,
    pub bytes: u64,
    pub downloaded_at: i64,
}

impl NewCachedPhoto {
    /// Orientation derived from the display dimensions.
    pub fn orientation(&self) -> Orientation {
        Orientation::from_dimensions(self.width, self.height)
    }
}

/// `photos_history` row (kept even after the file is evicted from disk).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PhotoHistoryEntry {
    pub photo_id: String,
    pub album_slug: String,
    pub featured: bool,
    pub orientation: String,
    pub first_shown_at: i64,
    pub last_shown_at: i64,
}

/// `photos_blacklist` row.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BlacklistEntry {
    pub photo_id: String,
    pub album_slug: Option<String>,
    pub hidden_at: i64,
}

/// IPC photo item with an absolute, asset-protocol-ready `file_path`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PhotoItem {
    pub id: String,
    pub album_slug: String,
    pub album_url: String,
    pub file_path: String,
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub bytes: u64,
    pub featured: bool,
    pub is_favorite: bool,
    pub downloaded_at: i64,
    pub last_shown_at: Option<i64>,
}

/// Full `saved_albums` row.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SavedAlbumRow {
    pub album_slug: String,
    pub title: String,
    pub description: Option<String>,
    pub category: Option<String>,
    pub album_url: String,
    pub cover_thumbnail_url: Option<String>,
    pub cover_blurhash: Option<String>,
    pub image_count: Option<u32>,
    pub is_enabled: bool,
    pub added_at: i64,
}

/// Values for inserting / refreshing a `saved_albums` row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SavedAlbumUpsert {
    pub album_slug: String,
    pub title: String,
    pub description: Option<String>,
    pub category: Option<String>,
    pub album_url: String,
    pub cover_thumbnail_url: Option<String>,
    pub cover_blurhash: Option<String>,
    pub image_count: Option<u32>,
    pub added_at: i64,
}

/// IPC view of a saved album.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SavedAlbum {
    pub album_slug: String,
    #[serde(rename = "displayName")]
    pub title: String,
    pub album_url: String,
    pub is_enabled: bool,
    pub cover_thumbnail_url: Option<String>,
    pub image_count: Option<u32>,
    pub added_at: i64,
}

impl From<&SavedAlbumRow> for SavedAlbum {
    fn from(row: &SavedAlbumRow) -> Self {
        Self {
            album_slug: row.album_slug.clone(),
            title: row.title.clone(),
            album_url: row.album_url.clone(),
            is_enabled: row.is_enabled,
            cover_thumbnail_url: row.cover_thumbnail_url.clone(),
            image_count: row.image_count,
            added_at: row.added_at,
        }
    }
}

/// One album in the public catalog (`GET /api/public/albums`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PublicCatalogAlbum {
    pub album_id: String,
    #[serde(rename = "type")]
    pub album_type: String,
    pub title: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub category: String,
    pub image_count: u32,
    pub cover_image_url: String,
    pub cover_thumbnail_url: String,
    #[serde(default)]
    pub cover_blurhash: String,
    pub slug: String,
}

/// One page of the public catalog.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CatalogPage {
    pub items: Vec<PublicCatalogAlbum>,
    pub next_cursor: Option<String>,
}

/// Snapshot returned to the UI (`photo_get_status`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PhotoStatus {
    pub filter_mode: FilterMode,
    /// Effective featured-only after filter-mode forcing (`All` forces `false`,
    /// `Featured` forces `true`; see `load_active_filter`).
    pub featured_only: bool,
    /// Raw persisted `photo_featured_only` setting (`load_photo_settings().featured_only`),
    /// unforced by the filter mode — the Albums-mode checkbox state the UI round-trips.
    /// Serialized camelCase as `featuredOnlyPersisted`. The status builder
    /// (`commands/photo.rs::status`) must populate it from the raw setting; it is NOT
    /// the effective `featured_only` above.
    #[serde(default)]
    pub featured_only_persisted: bool,
    pub unused_queue: Vec<PhotoItem>,
    pub favorite_photos: Vec<PhotoItem>,
    pub current_photo_by_monitor: HashMap<String, Option<PhotoItem>>,
    pub cached_bytes: u64,
    pub max_cache_bytes: u64,
    pub history_count: usize,
    pub blacklist_count: usize,
    pub is_refilling: bool,
    pub rate_limit_remaining: usize,
    /// The last API attempt failed with a network error and nothing has succeeded since.
    pub offline: bool,
    /// Offline with no unused photo left: rotation is serving already-shown cached photos.
    pub showing_cached_only: bool,
    /// New photos downloaded today, and the daily limit.
    #[serde(default)]
    pub downloads_today: u32,
    #[serde(default)]
    pub downloads_per_day: u32,
    /// Known album titles, `slug -> title`.
    #[serde(default)]
    pub album_titles: HashMap<String, String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slug_parsing_handles_urls_slugs_and_garbage() {
        assert_eq!(
            parse_album_slug("https://iantruongphotography.com/album/bald-mountain-11-1/"),
            Some("bald-mountain-11-1".into())
        );
        assert_eq!(
            parse_album_slug("https://iantruongphotography.com/album/Cape-Horn-11-7?x=1#y"),
            Some("cape-horn-11-7".into())
        );
        assert_eq!(
            parse_album_slug("  cape-horn-11-7 "),
            Some("cape-horn-11-7".into())
        );
        // A query/fragment `/album/<other>` never overrides the path slug.
        assert_eq!(
            parse_album_slug("https://iantruongphotography.com/album/real-slug?next=/album/other"),
            Some("real-slug".into())
        );
        assert_eq!(
            parse_album_slug("https://iantruongphotography.com/album/real-slug#/album/other"),
            Some("real-slug".into())
        );
        // Empty-slug URLs leave only the literal `album` segment: no slug.
        assert_eq!(
            parse_album_slug("https://iantruongphotography.com/album"),
            None
        );
        assert_eq!(
            parse_album_slug("https://iantruongphotography.com/album/"),
            None
        );
        assert_eq!(
            parse_album_slug("https://iantruongphotography.com/album?x=1"),
            None
        );
        assert_eq!(parse_album_slug("album"), None);
        assert_eq!(parse_album_slug(""), None);
        assert_eq!(parse_album_slug("bad slug!"), None);
        assert_eq!(parse_album_slug("x'; DROP TABLE photos_cache;--"), None);
        // The first `/album/` segment wins; a nested second segment (or
        // any extra trailing segment) is not a slug URL.
        assert_eq!(
            parse_album_slug("https://iantruongphotography.com/album/real/album/other"),
            None
        );
        assert_eq!(
            parse_album_slug("https://iantruongphotography.com/album/real/extra"),
            None
        );
        // The `/album/` marker is case-insensitive: an uppercase marker
        // with extra path rejects (never last-segment-accepts), and an
        // uppercase marker alone still parses its slug.
        assert_eq!(
            parse_album_slug("https://iantruongphotography.com/ALBUM/real/extra"),
            None
        );
        assert_eq!(
            parse_album_slug("https://iantruongphotography.com/Album/Real-Slug"),
            Some("real-slug".into())
        );
        // Edge/consecutive hyphens, underscores and overlong slugs fail.
        assert_eq!(parse_album_slug("-leading"), None);
        assert_eq!(parse_album_slug("trailing-"), None);
        assert_eq!(parse_album_slug("double--hyphen"), None);
        assert_eq!(parse_album_slug("under_score"), None);
        assert_eq!(parse_album_slug(&"a".repeat(257)), None);
        assert_eq!(parse_album_slug(&"a".repeat(256)), Some("a".repeat(256)));
    }

    #[test]
    fn orientation_from_dimensions_and_strings() {
        assert_eq!(
            Orientation::from_dimensions(4000, 4000),
            Orientation::Landscape
        );
        assert_eq!(
            Orientation::from_dimensions(4505, 6757),
            Orientation::Portrait
        );
        assert_eq!(Orientation::Portrait.as_str(), "portrait");
        assert_eq!(
            Orientation::parse("landscape"),
            Some(Orientation::Landscape)
        );
        assert_eq!(Orientation::parse("square"), None);
    }

    #[test]
    fn filter_mode_serializes_snake_case() {
        assert_eq!(
            serde_json::to_string(&FilterMode::Albums).unwrap(),
            "\"albums\""
        );
        let m: FilterMode = serde_json::from_str("\"featured\"").unwrap();
        assert_eq!(m, FilterMode::Featured);
    }

    #[test]
    fn catalog_page_deserializes_live_sample() {
        let json = r#"{"items":[{"albumId":"a","type":"photo","title":"Cape Horn 11-7",
            "description":"x","category":"Hikes","imageCount":1,
            "coverImageUrl":"https://c/o.jpg","coverThumbnailUrl":"https://c/t.jpg",
            "coverBlurhash":"LuE","slug":"cape-horn-11-7","visibility":"public"}],
            "nextCursor":null}"#;
        let page: CatalogPage = serde_json::from_str(json).unwrap();
        assert_eq!(page.items[0].slug, "cape-horn-11-7");
        assert_eq!(page.items[0].image_count, 1);
        assert!(page.next_cursor.is_none());
    }
}
