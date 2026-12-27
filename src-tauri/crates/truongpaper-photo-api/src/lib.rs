//! `truongpaper-photo-api`: Ian Truong Photography API v1 client, EXIF-aware decoder,
//! 5-photo offline queue, persistent shown history, and cache eviction manager.
//!
//! * [`client`]: `GET /v1/photos/random` and `GET /api/public/albums` behind an injectable
//!   [`PhotoTransport`].
//! * [`limiter`]: 90-per-5-minutes sliding window with exponential backoff and jitter.
//! * [`queue`]: offline queue refill, small-album exit and exhaustion auto-reset.
//! * [`decoder`]: EXIF Orientation aware dimensions and `<= 8192px` texture decode.
//!
//! SQLite data access (queue pop, mark shown, history-preserving eviction, history reset,
//! saved albums, settings) lives in `truongpaper-core` and is re-exported here, so
//! `use truongpaper_photo_api::*;` exposes the same names as the spec's reference code.

use serde::{Deserialize, Serialize};
use std::time::Duration;

pub mod client;
pub mod decoder;
pub mod error;
pub mod limiter;
pub mod queue;

pub use client::{
    check_status, is_allowed_image_url, parse_retry_after, DownloadOutcome, FnTransport,
    HttpResponse, PhotoApiClient, PhotoTransport, RandomPhotoQuery,
};
pub use decoder::{
    decode_photo_bytes_for_wgpu, decode_photo_for_wgpu, decode_photo_for_wgpu_fitted,
    effective_max_dimension, inspect_display_dimensions, inspect_display_dimensions_from_bytes,
    DecodedGpuPhoto,
};
pub use error::{PhotoApiError, PhotoApiResult};
pub use limiter::SlidingRateLimiter;
pub use queue::{
    classify_candidate_photo, classify_candidate_photo_with_displayed, needs_refill, refill_queue,
    refill_queue_with_budget, refill_queue_with_client, refill_queue_with_deck,
    refill_queue_with_deck_client, refill_queue_with_updates, RefillOutcome,
};

pub use truongpaper_core::error::{CoreError, CoreResult};
pub use truongpaper_core::models::*;
pub use truongpaper_core::repo::*;

pub const API_RANDOM_URL: &str = "https://photos-api.iantruongphotography.com/v1/photos/random";
pub const API_PHOTOS_URL: &str = "https://photos-api.iantruongphotography.com/v1/photos";
pub const PUBLIC_CATALOG_URL: &str =
    "https://iantruongphotography.com/api/public/albums?type=photo&limit=100";

/// Safety cap on `/v1/photos` pagination (200 photos per page -> up to 10,000 photos).
pub const MAX_PHOTO_LIST_PAGES: usize = 50;
/// How long a synced `photo_deck` is reused before checking `/v1/photos` for newly uploaded photos.
pub const DECK_REFRESH_INTERVAL_MS: i64 = 6 * 60 * 60 * 1000;

/// Unused photos kept on disk per active filter.
pub const QUEUE_TARGET_UNUSED: usize = 5;
/// A background refill starts when the unused count is at or below this.
pub const QUEUE_REFILL_THRESHOLD: usize = 2;
/// Maximum random-photo requests per refill.
pub const MAX_REFILL_ATTEMPTS: usize = 12;
/// Small-album early exit: consecutive `AlreadyInUnusedQueue` answers before refill stops.
pub const SMALL_ALBUM_EXIT_CONSECUTIVE_DUPS: usize = 4;
/// Server-side budget: ~100 requests per IP per 5 minutes.
pub const RATE_LIMIT_HARD_CAP: usize = 100;
/// Safe ceiling used by [`SlidingRateLimiter`] (10-request margin under the hard cap).
pub const RATE_LIMIT_MAX_REQUESTS: usize = 90;
pub const RATE_LIMIT_WINDOW: Duration = Duration::from_secs(300);

/// JPEG width tiers (px) the Photo API serves with `width=` (quality 92, display-sized; the
/// originals are on the website).
pub const PHOTO_WIDTH_TIERS: [u32; 3] = [2560, 3840, 5120];
/// Tier used when the displays are unknown (also the API's default without `width=`).
pub const DEFAULT_PHOTO_WIDTH: u32 = 3840;

/// Photo width (px) that fills a `width` x `height` (physical pixels) display in "fill" mode,
/// for the API's mostly 3:2 landscape photos: the display width, or 1.5x its height when that
/// is more (portrait displays, and landscape ones narrower than 3:2 such as 4:3).
pub fn fill_width_for_display(width: u32, height: u32) -> u32 {
    let from_height = (u64::from(height) * 3).div_ceil(2);
    u64::from(width)
        .max(from_height)
        .try_into()
        .unwrap_or(u32::MAX)
}

/// Smallest [`PHOTO_WIDTH_TIERS`] entry that fills every display (`(width, height)` in physical
/// pixels) in "fill" mode; the largest tier when even that is too narrow, and
/// [`DEFAULT_PHOTO_WIDTH`] when no display is known.
pub fn photo_width_tier(displays: &[(u32, u32)]) -> u32 {
    let Some(needed) = displays
        .iter()
        .filter(|(w, h)| *w > 0 && *h > 0)
        .map(|&(w, h)| fill_width_for_display(w, h))
        .max()
    else {
        return DEFAULT_PHOTO_WIDTH;
    };
    PHOTO_WIDTH_TIERS
        .iter()
        .copied()
        .find(|&tier| tier >= needed)
        .unwrap_or(PHOTO_WIDTH_TIERS[PHOTO_WIDTH_TIERS.len() - 1])
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ApiPhotoResponse {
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

/// One page returned by `GET /v1/photos`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PhotoListPage {
    pub items: Vec<ApiPhotoResponse>,
    #[serde(default)]
    pub fallback_used: bool,
    pub next_cursor: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_album_urls_and_slugs() {
        assert_eq!(
            parse_album_slug("https://iantruongphotography.com/album/bald-mountain-11-1"),
            Some("bald-mountain-11-1".to_string())
        );
        assert_eq!(
            parse_album_slug("cape-horn-11-7"),
            Some("cape-horn-11-7".to_string())
        );
    }

    #[test]
    fn constants_match_spec() {
        assert_eq!(QUEUE_TARGET_UNUSED, 5);
        assert_eq!(QUEUE_REFILL_THRESHOLD, 2);
        assert_eq!(MAX_REFILL_ATTEMPTS, 12);
        assert_eq!(RATE_LIMIT_HARD_CAP, 100);
        const { assert!(RATE_LIMIT_MAX_REQUESTS < RATE_LIMIT_HARD_CAP) };
        assert_eq!(DEFAULT_MAX_CACHE_BYTES, 2 * 1024 * 1024 * 1024);
        assert!(PHOTO_WIDTH_TIERS.contains(&DEFAULT_PHOTO_WIDTH));
    }

    #[test]
    fn width_tier_is_the_smallest_that_fills_every_display() {
        // Landscape: the physical width.
        assert_eq!(photo_width_tier(&[(1920, 1080)]), 2560);
        assert_eq!(photo_width_tier(&[(2560, 1440)]), 2560);
        assert_eq!(photo_width_tier(&[(3440, 1440)]), 3840);
        assert_eq!(photo_width_tier(&[(3840, 2160)]), 3840);
        // Portrait: 1.5x the height (a 3:2 landscape photo filling a tall screen).
        assert_eq!(fill_width_for_display(1080, 1920), 2880);
        assert_eq!(photo_width_tier(&[(1080, 1920)]), 3840);
        assert_eq!(photo_width_tier(&[(1440, 2560)]), 3840);
        // Landscape narrower than 3:2 (4:3) also needs 1.5x its height to fill.
        assert_eq!(photo_width_tier(&[(2048, 1536)]), 2560);
        assert_eq!(photo_width_tier(&[(2732, 2048)]), 3840);
        // Mixed: the most demanding display wins.
        assert_eq!(photo_width_tier(&[(1920, 1080), (1080, 1920)]), 3840);
        assert_eq!(photo_width_tier(&[(2560, 1440), (1920, 1080)]), 2560);
        // HiDPI: sizes are physical pixels (a 1512x982 pt MacBook panel at 2x).
        assert_eq!(photo_width_tier(&[(1512 * 2, 982 * 2)]), 3840);
        assert_eq!(photo_width_tier(&[(2560 * 2, 1440 * 2)]), 5120);
        // Unknown displays: the default tier.
        assert_eq!(photo_width_tier(&[]), DEFAULT_PHOTO_WIDTH);
        assert_eq!(photo_width_tier(&[(0, 0)]), DEFAULT_PHOTO_WIDTH);
        // Wider than the largest tier: the largest tier.
        assert_eq!(photo_width_tier(&[(6016, 3384)]), 5120);
        assert_eq!(photo_width_tier(&[(2160, 3840)]), 5120);
        assert_eq!(photo_width_tier(&[(7680, 2160)]), 5120);
    }

    #[test]
    fn api_photo_response_parses_live_sample() {
        let json = r#"{"albumSlug":"bald-mountain-11-1",
            "albumUrl":"https://iantruongphotography.com/album/bald-mountain-11-1",
            "bytes":17616840,"fallbackUsed":false,"featured":true,"height":4505,
            "id":"e95f46a6b4d6b9b772df7c79","imageUrl":"https://photos-api.iantruongphotography.com/v1/images/x/y",
            "width":6757}"#;
        let p: ApiPhotoResponse = serde_json::from_str(json).unwrap();
        assert_eq!((p.width, p.height), (Some(6757), Some(4505)));
        assert_eq!(p.bytes, 17_616_840);
    }
}
