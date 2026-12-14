// src/lib/format.ts
import { convertFileSrc } from '@tauri-apps/api/core';
import type { FilterMode, MonitorInfo, PhotoItem, PhotoStatus, WallpaperItem, WallpaperSource, WallpaperType } from '../types/ipc';

export const MB = 1024 * 1024;
export const GB = 1024 * MB;

/** Rust `str::trim` set (Unicode Pattern_White_Space), as the backend trims
 *  ids/names/keys. NOT JS `trim()`: Rust trims NEL (U+0085) but not FEFF
 *  (U+FEFF), and JS does the opposite — a JS-trimmed comparison lets a
 *  crafted `"\u0085<id>\u0085"` evade dedupe/overwrite checks the backend
 *  then applies. Use for every backend-bound validation/normalization. */
export const rustTrim = (s: string): string =>
  s.replace(/^[\t\n\v\f\r \u0085\u00a0\u1680\u2000-\u200a\u2028\u2029\u202f\u205f\u3000]+/, '')
    .replace(/[\t\n\v\f\r \u0085\u00a0\u1680\u2000-\u200a\u2028\u2029\u202f\u205f\u3000]+$/, '');

const RUST_TRIM_CHAR = /^[\t\n\v\f\r \u0085\u00a0\u1680\u2000-\u200a\u2028\u2029\u202f\u205f\u3000]$/;

/** Cap a name being typed by its TRIMMED (Rust) length without mutating the
 *  raw text per keystroke: leading/internal/trailing whitespace is preserved
 *  verbatim (trimming happens only for validation/save), and the trimmed
 *  core is sliced to `max` code points only when it exceeds the cap — so
 *  typing "Calm Waters" keeps the space after "Calm" instead of the
 *  controlled value jumping to "CalmWaters". */
export const capTrimmedLength = (raw: string, max: number): string => {
  const cps = [...raw];
  let lead = 0;
  while (lead < cps.length && RUST_TRIM_CHAR.test(cps[lead])) lead += 1;
  let trail = 0;
  while (trail < cps.length - lead && RUST_TRIM_CHAR.test(cps[cps.length - 1 - trail])) trail += 1;
  if (cps.length - lead - trail <= max) return raw;
  return [
    ...cps.slice(0, lead),
    ...cps.slice(lead, lead + max),
    ...(trail > 0 ? cps.slice(cps.length - trail) : []),
  ].join('');
};

/** Album name for a photo: the real title when known, else the slug made readable. */
export const photoAlbumTitle = (photo: { albumSlug: string }, titles?: Record<string, string>) => {
  // hasOwn: an absent slug like "toString" must not resolve through Object.prototype.
  // An empty/blank known title reads as absent (readable slug), not "".
  let title: unknown;
  try { title = titles && Object.hasOwn(titles, photo.albumSlug) ? titles[photo.albumSlug] : undefined; }
  catch { title = undefined; }
  return typeof title === 'string' && rustTrim(title) !== ''
    ? title
    : photo.albumSlug.replace(/-/g, ' ');
};

const SITE = 'iantruongphotography.com';

/** Replace unpaired surrogates with U+FFFD so `encodeURIComponent` cannot throw
 *  a URIError on a crafted slug (a lone `'\uD800'` previously escaped the
 *  try/catch in `safeAlbumUrl` and crashed the caller). */
function sanitizeLoneSurrogates(slug: string): string {
  let out = '';
  for (let i = 0; i < slug.length; i += 1) {
    const code = slug.charCodeAt(i);
    if (code >= 0xd800 && code <= 0xdbff) {
      const next = slug.charCodeAt(i + 1);
      if (next >= 0xdc00 && next <= 0xdfff) { out += slug[i] + slug[i + 1]; i += 1; }
      else out += '\uFFFD';
    } else if (code >= 0xdc00 && code <= 0xdfff) {
      out += '\uFFFD';
    } else {
      out += slug[i];
    }
  }
  return out;
}

/** Encode an album slug for a URL path segment: never throws (lone surrogates
 *  are replaced first), and a pure dot slug ('.'/'..') has its dots
 *  DOUBLE-encoded (`%252E`): a single `%2E` segment is itself a dot segment
 *  to the URL parser (`/album/%2e%2e` normalizes to `/`), collapsing the
 *  link away from the intended album, while `%252E` survives normalization
 *  as a literal segment that the server decodes once to `%2E`. */
function encodeAlbumSlug(slug: string): string {
  let encoded: string;
  try {
    encoded = encodeURIComponent(slug);
  } catch {
    encoded = encodeURIComponent(sanitizeLoneSurrogates(slug));
  }
  if (slug === '.' || slug === '..') encoded = encoded.replace(/\./g, '%252E');
  return encoded;
}

/**
 * The album page to open: only the canonical bare-host link the backend builds
 * (`https://iantruongphotography.com/album/<slug>`, no credentials/port/query/
 * fragment, path naming this very album) is used as-is; anything broader falls
 * back to the canonical link built from the photo's own slug.
 */
export const safeAlbumUrl = (photo: { albumSlug: string; albumUrl: string }): string => {
  try {
    const url = new URL(photo.albumUrl);
    if (url.protocol === 'https:' && url.hostname === SITE && url.port === ''
      && url.username === '' && url.password === ''
      // Lone trailing `?`/`#` serialize in href but fail the shell-open regex;
      // treat them as absent and rebuild the canonical bare form below.
      && (url.search === '' || url.search === '?') && (url.hash === '' || url.hash === '#')
      && encodeAlbumSlug(photo.albumSlug) === photo.albumSlug
      && url.pathname === `/album/${photo.albumSlug}`) {
      return `https://${SITE}${url.pathname}`;
    }
  } catch { /* fall through */ }
  return `https://${SITE}/album/${encodeAlbumSlug(photo.albumSlug)}`;
};

export function formatBytes(bytes: number): string {
  if (!Number.isFinite(bytes) || bytes <= 0) return '0 MB';
  if (bytes >= GB) return `${(bytes / GB).toFixed(2)} GB`;
  return `${(bytes / MB).toFixed(1)} MB`;
}

export function formatOfflinePhotoCount(count: number): string {
  return `${count} ${count === 1 ? 'photo' : 'photos'} ready offline`;
}

/** Plain-object shape probe for a queue row: a non-null, non-array object
 *  whose prototype is `Object.prototype` or `null`. Primitives, arrays,
 *  functions, class instances and hostile proxies (whose probe throws)
 *  are not plain rows. */
const isPlainPhotoEntry = (entry: unknown): entry is PhotoItem => {
  try {
    if (!entry || typeof entry !== 'object' || Array.isArray(entry)) return false;
    const proto: unknown = Object.getPrototypeOf(entry);
    return proto === Object.prototype || proto === null;
  } catch { return false; }
};

export function offlinePhotosForDisplay(
  status: PhotoStatus | null,
  monitor: MonitorInfo | undefined,
  matchOrientation: boolean,
): PhotoItem[] {
  // Guarded queue read: `status`/`unusedQueue` must be an array of
  // plain-object entries — a non-array queue reads as empty, and hostile
  // rows (null/primitive/array/non-plain entries, a throwing probe or a
  // hostile iteration step) are skipped instead of escaping or posing
  // as displayable photos. Entries read before a hostile step are kept.
  let rawQueue: unknown;
  try { rawQueue = status?.unusedQueue; } catch { rawQueue = undefined; }
  const queue: PhotoItem[] = [];
  try {
    if (Array.isArray(rawQueue)) {
      for (const entry of rawQueue) {
        try {
          if (isPlainPhotoEntry(entry)) queue.push(entry);
        } catch { /* skip hostile row */ }
      }
    }
  } catch { /* hostile iteration: keep the entries read so far */ }
  if (!monitor || !matchOrientation) return queue;
  let isPortrait: unknown;
  try { isPortrait = monitor.isPortrait; } catch { return queue; }
  // A non-boolean orientation (foreign/malformed monitor entry) can never
  // match a boolean portrait comparison — without this gate every
  // known-size photo filters out. Unknown orientation reads as
  // unfiltered, like unknown dimensions below.
  if (typeof isPortrait !== 'boolean') return queue;
  // Unknown dimensions (null, non-positive, or unreadable NaN) pass for
  // BOTH orientations: only a KNOWN size can fail the monitor's orientation.
  // A row whose width/height read throws is hostile: skip that row.
  return queue.filter((entry) => {
    try {
      const width: unknown = entry.width;
      const height: unknown = entry.height;
      if (typeof width !== 'number' || typeof height !== 'number' || !(width > 0) || !(height > 0)) return true;
      return (height > width) === isPortrait;
    } catch { return false; }
  });
}

export function photoPreviewSrc(photo: PhotoItem | null | undefined): string | undefined {
  if (!photo) return undefined;
  // The browser demo supplies inline previews and has no local photo cache.
  if (photo.filePath.startsWith('data:')) return photo.filePath;
  // Guarded like `wallpaperPreviewSrc`/`toAssetUrl`: without the Tauri bridge,
  // convertFileSrc throws instead of returning a usable URL.
  try {
    const internals = (window as unknown as { __TAURI_INTERNALS__?: { convertFileSrc?: unknown } }).__TAURI_INTERNALS__;
    if (!internals || typeof internals.convertFileSrc !== 'function') return photo.filePath;
    return `${convertFileSrc(photo.id, 'photo-preview')}?v=${photo.downloadedAt}`;
  } catch {
    return photo.filePath;
  }
}

/**
 * A small still of a library wallpaper's preview (512 px, first frame of a GIF). Full-size
 * and animated previews made the Studio window hold hundreds of MB of image memory.
 */
export function wallpaperPreviewSrc(item: Pick<WallpaperItem, 'wallpaperId' | 'previewPath' | 'bytes'> | null | undefined): string | undefined {
  if (!item?.previewPath) return undefined;
  // The browser demo and remote previews pass through unchanged.
  if (/^(https?:|data:|blob:)/i.test(item.previewPath)) return item.previewPath;
  // Guarded like `photoPreviewSrc`/`toAssetUrl`: without the Tauri bridge,
  // convertFileSrc throws instead of returning a usable URL.
  try {
    const internals = (window as unknown as { __TAURI_INTERNALS__?: { convertFileSrc?: unknown } }).__TAURI_INTERNALS__;
    if (!internals || typeof internals.convertFileSrc !== 'function') return item.previewPath;
    return `${convertFileSrc(item.wallpaperId, 'wallpaper-preview')}?v=${item.bytes}`;
  } catch {
    return item.previewPath;
  }
}

/**
 * Converts an on-disk path returned by the Rust backend into a URL the webview
 * can load through Tauri's `asset:` protocol. Remote, data and blob URLs pass through.
 */
export function toAssetUrl(pathOrUrl: string | null | undefined): string | null {
  if (!pathOrUrl) return null;
  if (/^(https?:|data:|blob:|asset:|photo-preview:|wallpaper-preview:)/i.test(pathOrUrl)) return pathOrUrl;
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

/** Wallpaper Engine Workshop items carry their type as a tag ("Scene", "Video", "Web", "Application"). */
export function workshopTypeFromTags(tags: string[]): string {
  const known = ['Scene', 'Video', 'Web', 'Application'];
  const hit = tags.find((t) => known.some((k) => k.toLowerCase() === t.toLowerCase()));
  return hit ? hit[0].toUpperCase() + hit.slice(1).toLowerCase() : 'Wallpaper';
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

/** Default plural: consonant+y -> ies (entry -> entries), sibilant endings
 *  -> es (class -> classes), everything else -> +s. An explicit `many`
 *  always wins. */
export const plural = (n: number, one: string, many?: string) => {
  const form = many ?? (/[^aeiou\s]y$/i.test(one) ? `${one.slice(0, -1)}ies`
    : /(?:s|x|z|ch|sh)$/i.test(one) ? `${one}es` : `${one}s`);
  return `${n} ${n === 1 ? one : form}`;
};

/** Shown in Photography and the tray while the photo service is unreachable. */
export const OFFLINE_NOTICE = 'Offline - showing cached photos';

/** Source value for pickers that mix photos, single wallpapers and playlists. */
export const sourceKey = (source: WallpaperSource): string =>
  source.kind === 'photo_api' || source.kind === 'none' ? source.kind
    : source.kind === 'workshop' ? `w:${source.wallpaperId}` : `p:${source.playlistId}`;
export const sourceFromKey = (key: string): WallpaperSource =>
  key === 'photo_api' ? { kind: 'photo_api' } : key === 'none' ? { kind: 'none' } : key.startsWith('w:') ? { kind: 'workshop', wallpaperId: key.slice(2) } : { kind: 'playlist', playlistId: key.slice(2) };
