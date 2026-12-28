// TruongPaper's own wording helpers. Sizes, times, dates and plurals come from the shared
// format.ts (TruongTemplate), re-exported here so pages import one module.
import { convertFileSrc } from '@tauri-apps/api/core';
import type {
  FilterMode,
  MonitorInfo,
  PhotoItem,
  PhotoStatus,
  Playlist,
  WallpaperItem,
  WallpaperSource,
  WallpaperType,
} from '../types/ipc';

export const MB = 1024 * 1024;
export const GB = 1024 * MB;

/** Album name for a photo: the real title when known, else the slug made readable. */
export const photoAlbumTitle = (photo: { albumSlug: string }, titles?: Record<string, string>) =>
  titles?.[photo.albumSlug] ?? photo.albumSlug.replace(/-/g, ' ');

const SITE = 'iantruongphotography.com';

/** The album page to open: the API's link only when it points at the photography site. */
export const safeAlbumUrl = (photo: { albumSlug: string; albumUrl: string }): string => {
  try {
    const url = new URL(photo.albumUrl);
    if (url.protocol === 'https:' && (url.hostname === SITE || url.hostname.endsWith(`.${SITE}`)))
      return url.href;
  } catch {
    /* fall through */
  }
  return `https://${SITE}/album/${encodeURIComponent(photo.albumSlug)}`;
};

export function formatOfflinePhotoCount(count: number): string {
  return `${count} ${count === 1 ? 'photo' : 'photos'} ready offline`;
}

export function offlinePhotosForDisplay(
  status: PhotoStatus | null,
  monitor: MonitorInfo | undefined,
  matchOrientation: boolean,
): PhotoItem[] {
  return photosForDisplay(status?.unusedQueue ?? [], monitor, matchOrientation);
}

/** The photos that fit `monitor`'s orientation, when orientation matching is on. */
export function photosForDisplay(
  photos: PhotoItem[],
  monitor: MonitorInfo | undefined,
  matchOrientation: boolean,
): PhotoItem[] {
  if (!monitor || !matchOrientation) return photos;
  return photos.filter(
    ({ width, height }) =>
      width !== null && height !== null && height > width === monitor.isPortrait,
  );
}

/** A cached photo's 800 px preview, or with `tile` its 400 px still for small tiles. */
export function photoPreviewSrc(
  photo: PhotoItem | null | undefined,
  size?: 'tile',
): string | undefined {
  if (!photo) return undefined;
  // The browser demo supplies inline previews and has no local photo cache.
  if (photo.filePath.startsWith('data:')) return photo.filePath;
  return `${convertFileSrc(photo.id, 'photo-preview')}?v=${photo.downloadedAt}${size ? `&size=${size}` : ''}`;
}

/**
 * A small still of a library wallpaper's preview (512 px, first frame of a GIF). Full-size
 * and animated previews made the Studio window hold hundreds of MB of image memory.
 */
export function wallpaperPreviewSrc(
  item:
    | (Pick<WallpaperItem, 'wallpaperId' | 'previewPath' | 'bytes'> &
        Partial<Pick<WallpaperItem, 'projectJson'>>)
    | null
    | undefined,
): string | undefined {
  if (!item?.previewPath) return undefined;
  // The browser demo and remote previews pass through unchanged.
  if (/^(https?:|data:|blob:)/i.test(item.previewPath)) return item.previewPath;
  const internals = (window as unknown as { __TAURI_INTERNALS__?: { convertFileSrc?: unknown } })
    .__TAURI_INTERNALS__;
  if (!internals || typeof internals.convertFileSrc !== 'function') return item.previewPath;
  return `${convertFileSrc(item.wallpaperId, 'wallpaper-preview')}?v=${encodeURIComponent(item.projectJson?.truongpaper?.revision ?? item.bytes)}`;
}

/** The first wallpaper in a playlist, or a photo for photo-only lists. */
export function playlistPreviewSrc(
  playlist: Playlist,
  wallpapers: WallpaperItem[],
  photo?: string,
) {
  const first = playlist.items.find((item) => item.kind === 'workshop');
  const wallpaper = first && wallpapers.find((w) => w.wallpaperId === first.wallpaperId);
  return wallpaperPreviewSrc(wallpaper) ?? photo;
}

/**
 * Converts an on-disk path returned by the Rust backend into a URL the webview
 * can load through Tauri's `asset:` protocol. Remote, data and blob URLs pass through.
 */
export function toAssetUrl(pathOrUrl: string | null | undefined): string | null {
  if (!pathOrUrl) return null;
  if (/^(https?:|data:|blob:|asset:|photo-preview:|wallpaper-preview:)/i.test(pathOrUrl))
    return pathOrUrl;
  try {
    const internals = (window as unknown as { __TAURI_INTERNALS__?: { convertFileSrc?: unknown } })
      .__TAURI_INTERNALS__;
    if (internals && typeof internals.convertFileSrc === 'function') {
      return convertFileSrc(pathOrUrl);
    }
  } catch {
    // Fall through to the raw path.
  }
  return pathOrUrl;
}

export const WALLPAPER_TYPE_LABEL: Record<WallpaperType, string> = {
  photo: 'Photo',
  scene: 'Scene',
  video: 'Video',
  web: 'Web',
  application: 'Application',
};

// Older versions could import unsupported project types. They must stay removable.
export function wallpaperTypeLabel(type: string): string {
  return Object.hasOwn(WALLPAPER_TYPE_LABEL, type)
    ? WALLPAPER_TYPE_LABEL[type as WallpaperType]
    : 'Unsupported';
}

/** Keep incompatible installs manageable in Library, but never offer them for playback. */
export function canPlayWallpaper(item: WallpaperItem): boolean {
  return !item.windowsOnly && Object.hasOwn(WALLPAPER_TYPE_LABEL, item.type);
}

/** Wallpaper Engine Workshop items carry their type as a tag ("Scene", "Video", "Web", "Application"). */
export function workshopTypeFromTags(tags: string[]): string {
  const known = ['Scene', 'Video', 'Web', 'Application'];
  const hit = tags.find((t) => known.some((k) => k.toLowerCase() === t.toLowerCase()));
  return hit ? hit[0].toUpperCase() + hit.slice(1).toLowerCase() : 'Wallpaper';
}

/** Asks Steam's image CDN for a card-sized preview instead of the full (often animated) original. */
export function workshopThumbUrl(url: string): string {
  let parsed: URL;
  try {
    parsed = new URL(url);
  } catch {
    return url;
  }
  const host = parsed.hostname.toLowerCase();
  if (!(
    host.endsWith('.steamusercontent.com') || /^steamuserimages-[a-z]\.akamaihd\.net$/.test(host)
  ))
    return url;
  const resize = {
    imw: '512',
    imh: '288',
    ima: 'fit',
    impolicy: 'Letterbox',
    imcolor: '#000000',
    letterbox: 'false',
  };
  for (const [key, value] of Object.entries(resize)) parsed.searchParams.set(key, value);
  return parsed.toString();
}

export const PHOTO_POOL_OPTIONS = [
  ['all', 'All public photos'],
  ['featured', 'Featured photos only'],
  ['albums', 'Selected saved albums'],
] as const satisfies ReadonlyArray<readonly [FilterMode, string]>;

export const ROTATION_INTERVALS: Array<{ label: string; seconds: number }> = [
  { label: '1 min', seconds: 60 },
  { label: '5 min', seconds: 300 },
  { label: '15 min', seconds: 900 },
  { label: '30 min', seconds: 1800 },
  { label: '1 hour', seconds: 3600 },
  { label: '4 hours', seconds: 14400 },
  { label: '12 hours', seconds: 43200 },
  { label: '24 hours', seconds: 86400 },
  { label: 'Never (manual only)', seconds: 0 },
];

/** Shortest Photography interval: each new photo is downloaded from the photographer's site. */
export const MIN_PHOTO_ROTATION_SECONDS = 300;

/** Photography intervals (playlists keep the full {@link ROTATION_INTERVALS} list). */
export const PHOTO_ROTATION_INTERVALS = ROTATION_INTERVALS.filter(
  (r) => r.seconds === 0 || r.seconds >= MIN_PHOTO_ROTATION_SECONDS,
);

export const FIT_MODE_LABEL = {
  fit_blur: 'Fit, blurred edges',
  fill: 'Fill screen (crop)',
  fit_black: 'Fit, black bars',
  stretch: 'Stretch',
} as const;

export const FIT_MODE_HINT: Record<keyof typeof FIT_MODE_LABEL, string> = {
  fit_blur: 'Show the whole picture; a blurred copy fills the empty edges.',
  fill: 'Cover the screen and crop what does not fit.',
  fit_black: 'Show the whole picture with black bars where it does not fit.',
  stretch: 'Stretch the picture to the screen shape (can distort it).',
};

export const TRANSITION_LABEL = {
  crossfade: 'Crossfade',
  blur_dissolve: 'Blur dissolve',
  liquid_glass: 'Liquid morph',
} as const;

export const PLAYLIST_MODE_LABEL = {
  photos_only: 'Photos',
  workshop_only: 'Wallpapers',
  mixed: 'Photos + wallpapers',
} as const;

/** Shown in Photography and the tray while the photo service is unreachable. */
export const OFFLINE_NOTICE = 'Offline - showing cached photos';

/** Source value for pickers that mix photos, single wallpapers and playlists. */
export const sourceKey = (source: WallpaperSource): string =>
  source.kind === 'photo_api' || source.kind === 'none'
    ? source.kind
    : source.kind === 'workshop'
      ? `w:${source.wallpaperId}`
      : `p:${source.playlistId}`;
export const sourceFromKey = (key: string): WallpaperSource =>
  key === 'photo_api'
    ? { kind: 'photo_api' }
    : key === 'none'
      ? { kind: 'none' }
      : key.startsWith('w:')
        ? { kind: 'workshop', wallpaperId: key.slice(2) }
        : { kind: 'playlist', playlistId: key.slice(2) };

export * from './format';
