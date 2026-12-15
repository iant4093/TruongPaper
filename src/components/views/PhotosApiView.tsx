// src/components/views/PhotosApiView.tsx
// View 1: "Ian's Photos API" Studio View
import React, { useEffect, useRef, useState } from 'react';
import { invoke } from '@tauri-apps/api/core';
import { open as openExternal } from '@tauri-apps/plugin-shell';
import { AnimatePresence, motion } from 'framer-motion';
import {
  BookOpen,
  ExternalLink,
  EyeOff,
  Heart,
  History,
  Plus,
  RefreshCw,
  SkipForward,
  Trash2,
  Monitor as MonitorIcon,
} from 'lucide-react';
import { compareSavedAlbums, currentWallpaperForMonitor, isApplicationWallpaperType, parseCanonicalAlbumSlug, useAppStore } from '../../store/useAppStore';
import { confirmAction, toast } from '../../store/feedback';
import { parseImportLink } from '../../lib/importLinks';
import { ALL_DISPLAYS, captionFor, captionOverrides, captionPatch, followDefaultCaptionPatch, hasOwnCaption } from '../../lib/photoCaption';
import { FIT_MODE_HINT, FIT_MODE_LABEL, GB, MB, OFFLINE_NOTICE, PHOTO_POOL_OPTIONS, PHOTO_ROTATION_INTERVALS, formatBytes, formatOfflinePhotoCount, offlinePhotosForDisplay, photoAlbumTitle, photoPreviewSrc, plural, rustTrim, safeAlbumUrl } from '../../lib/format';
import type { AppSettings, FilterMode, FitMode, MonitorInfo, PhotoCaptionParts, PhotoItem, PhotoStatus, SavedAlbum, WallpaperItem } from '../../types/ipc';
import { Badge, SectionTitle, SegmentedControl, Thumb, ToggleRow, ViewHeader, cardGrid } from '../ui';
import { Dropdown } from '../Dropdown';
import { ColorPicker, normalizeHex } from '../ColorPicker';
import { isWindowsPlatform } from '../WindowControls';
import { PhotoTransitionControls, albumsFeaturedOnlyAtSend, capturedDrawnItemId, drawnRoutingSnapshotForMonitor, endPlaybackNext, isAlbumsFeaturedWritePending, persistedAlbumsFeaturedOnly, rememberAlbumsFeaturedOnly, storedAlbumsFeaturedOnly, tryBeginPlaybackNext, useAlbumsFeaturedWritePending, usePlaybackNextPending, type DrawnRoutingSnapshot } from '../SourceDetails';
import { bumpSavingCount, isBackupImporting } from '../settingsBusy';
import { canonicalMonitorWallpaperType, isSpanEligibleMonitor, spanSourceMonitor } from './MonitorsView';
import { drawnPlaybackFor } from '../PlaybackBar';

const MIN_CACHE = 100 * MB;
const MAX_CACHE = 10 * GB;

/** New photo downloads per day; `0` is unlimited. */
const DEFAULT_PHOTO_DOWNLOADS_PER_DAY = 48;

const DOWNLOADS_PER_DAY = [
  [1, '1 a day'],
  [3, '3 a day'],
  [10, '10 a day'],
  [25, '25 a day'],
  [48, '48 a day'],
  [0, 'Unlimited'],
] as const;

/** Local-day stamp for the daily-download budget: the backend resets
 *  `downloadsToday` at local midnight, so a refill straddling midnight
 *  must compare against the post-reset count, not the pre-reset one. */
const localDayStamp = (): string => {
  const now = new Date();
  return `${now.getFullYear()}-${now.getMonth() + 1}-${now.getDate()}`;
};

const photoDims = (p: PhotoItem) =>
  p.width && p.height ? `${p.width} × ${p.height}` : 'High-quality JPEG';

/** Guarded error text: a throwing `message` getter or `toString` on the
 *  caught value must never escape the catch into the caller. */
const safeErrorText = (error: unknown): string => {
  try {
    if (error instanceof Error) {
      try {
        const message: unknown = error.message;
        if (typeof message === 'string' && message) return message;
      } catch { /* fall through to String(error) */ }
    }
  } catch { return 'Unknown error'; }
  try {
    const text = String(error);
    return text || 'Unknown error';
  } catch { return 'Unknown error'; }
};

/** Full CSS string escaping for a double-quoted attribute selector value:
 *  settle keys carry album slugs, which can carry quotes, backslashes,
 *  LF/CR/FF and other controls that the old quote/backslash-only escape
 *  left to terminate the string or throw in `querySelector`. */
const escapeCssAttributeValue = (value: unknown): string => {
  const raw = typeof value === 'string' ? value : String(value ?? '');
  try {
    const css = (globalThis as { CSS?: { escape?: unknown } }).CSS;
    if (css && typeof css.escape === 'function') return (css.escape as (v: string) => string)(raw);
  } catch { /* fall through to manual escaping */ }
  let out = '';
  for (const ch of raw) {
    if (ch === '\n') out += '\\a ';
    else if (ch === '\r') out += '\\d ';
    else if (ch === '\f') out += '\\c ';
    else if (ch === '"' || ch === '\\') out += `\\${ch}`;
    else {
      const code = ch.codePointAt(0) ?? 0;
      out += code < 0x20 || code === 0x7f ? `\\${code.toString(16)} ` : ch;
    }
  }
  return out;
};

/** Canonical key for album-slug identity (merge dedupe + tombstones): the
 *  backend canonicalizes slugs (case/whitespace/URL spellings), so both
 *  sides must be canonicalized before comparing — an exact-string match
 *  lets a load snapshot resurrect a removed album stored under a different
 *  spelling, or duplicate one the store already has. Unparseable slugs
 *  keep their raw string as the key. */
const canonicalAlbumSlugKey = (slug: unknown): string =>
  typeof slug === 'string' ? parseCanonicalAlbumSlug(slug) ?? slug : String(slug ?? '');

/** Guarded active-source snapshot (MonitorsView `guardedActiveSource` parity):
 *  `activeSource` and its kind/identity are read ONCE, whole-body guarded.
 *  A null/foreign monitor, a non-object/array source, a non-string kind, or
 *  a missing/non-string workshop/playlist identity reads as no usable source
 *  (`null` snapshot / `null` key) instead of throwing through `sourceKey`
 *  or grouping unrelated malformed displays under a bogus key. Unknown kinds
 *  keep their kind but get no key, so they can never form a routed group. */
const guardedActiveSource = (m: unknown): { kind: string; key: string | null } | null => {
  try {
    if (!m || typeof m !== 'object') return null;
    const source: unknown = (m as { activeSource?: unknown }).activeSource;
    if (!source || typeof source !== 'object' || Array.isArray(source)) return null;
    const kind: unknown = (source as { kind?: unknown }).kind;
    if (typeof kind !== 'string' || !kind) return null;
    if (kind === 'photo_api' || kind === 'none') return { kind, key: kind };
    if (kind === 'workshop') {
      const id: unknown = (source as { wallpaperId?: unknown }).wallpaperId;
      return { kind, key: typeof id === 'string' && id ? `w:${id}` : null };
    }
    if (kind === 'playlist') {
      const id: unknown = (source as { playlistId?: unknown }).playlistId;
      return { kind, key: typeof id === 'string' && id ? `p:${id}` : null };
    }
    return { kind, key: null };
  } catch { return null; }
};
const guardedSourceKeyOf = (m: unknown): string | null => guardedActiveSource(m)?.key ?? null;
const guardedSourceKindOf = (m: unknown): string | null => guardedActiveSource(m)?.kind ?? null;

/** One guarded string-field read: a throwing getter or a non-string value
 *  (object/number/array — a throwing React child) reads as ''. */
const safeStringField = (entry: unknown, field: string): string => {
  try {
    const value: unknown = (entry as Record<string, unknown> | null | undefined)?.[field];
    return typeof value === 'string' ? value : '';
  } catch { return ''; }
};

/** A monitor's display name, string-guarded: a non-string/throwing `name`
 *  reads as '' instead of rendering as a React child / option label. */
const guardedMonitorName = (m: unknown): string => safeStringField(m, 'name');

/** A monitor's id, string-guarded: a null/foreign entry, a non-string/
 *  empty id, or a throwing `monitorId` getter reads as null (no usable
 *  identity) instead of throwing a find/filter derivation. */
const guardedMonitorIdOf = (m: unknown): string | null => {
  try {
    const id: unknown = (m as { monitorId?: unknown } | null | undefined)?.monitorId;
    return typeof id === 'string' && id ? id : null;
  } catch { return null; }
};

/** One guarded boolean-field read: only literal `true` counts — a throwing
 *  getter or a non-boolean value reads as false instead of throwing render
 *  or posing as enabled. */
const guardedBooleanField = (entry: unknown, field: string): boolean => {
  try {
    const raw: unknown = (entry as Record<string, unknown> | null | undefined)?.[field];
    return raw === true;
  } catch { return false; }
};

/** One guarded finite-number read: a throwing getter, a non-number, or a
 *  non-finite value (NaN/Infinity) reads as the fallback instead of
 *  poisoning counts/comparisons with NaN. */
const guardedFiniteField = (entry: unknown, field: string, fallback = 0): number => {
  try {
    const raw: unknown = (entry as Record<string, unknown> | null | undefined)?.[field];
    return typeof raw === 'number' && Number.isFinite(raw) ? raw : fallback;
  } catch { return fallback; }
};

/** Guarded photoStatus scalar SNAPSHOT: every scalar the view renders or
 *  gates on (`filterMode`/`featuredOnly`/`offline`/`isRefilling`/
 *  `downloadsToday`/`historyCount`/`blacklistCount`) is read ONCE here,
 *  each field individually guarded (one throwing/non-finite/non-boolean
 *  field falls back without losing the others or throwing render), and
 *  every consumer below reuses these plain values instead of re-reading
 *  the live status object. */
const guardedPhotoStatusScalars = (status: unknown): {
  filterMode: string | null;
  featuredOnly: boolean;
  offline: boolean;
  isRefilling: boolean;
  downloadsToday: number;
  historyCount: number;
  blacklistCount: number;
} => ({
  filterMode: ((): string | null => {
    try {
      const raw: unknown = (status as { filterMode?: unknown } | null | undefined)?.filterMode;
      return typeof raw === 'string' ? raw : null;
    } catch { return null; }
  })(),
  featuredOnly: guardedBooleanField(status, 'featuredOnly'),
  offline: guardedBooleanField(status, 'offline'),
  isRefilling: guardedBooleanField(status, 'isRefilling'),
  downloadsToday: guardedFiniteField(status, 'downloadsToday', 0),
  historyCount: guardedFiniteField(status, 'historyCount', 0),
  blacklistCount: guardedFiniteField(status, 'blacklistCount', 0),
});

/** Live photoStatus snapshot: ONE guarded `getState().photoStatus` read,
 *  with the `isRefilling`/`cachedBytes`/`downloadsToday` scalars captured
 *  from that single status object (literal-true boolean, finite-or-NaN
 *  numbers) — a throwing getState/status/field read snapshots as
 *  not-refilling + NaN counts instead of escaping a click-time recheck or
 *  making two rechecks disagree between separate live reads. */
const livePhotoStatusSnapshot = (): { status: PhotoStatus | null; isRefilling: boolean; cachedBytes: number; downloadsToday: number } => {
  try {
    const status: unknown = useAppStore.getState().photoStatus;
    const obj = status && typeof status === 'object' ? status : null;
    return {
      status: obj as PhotoStatus | null,
      isRefilling: guardedBooleanField(obj, 'isRefilling'),
      cachedBytes: guardedFiniteField(obj, 'cachedBytes', Number.NaN),
      downloadsToday: guardedFiniteField(obj, 'downloadsToday', Number.NaN),
    };
  } catch { return { status: null, isRefilling: false, cachedBytes: Number.NaN, downloadsToday: Number.NaN }; }
};
const liveIsRefilling = (): boolean => livePhotoStatusSnapshot().isRefilling;

/** Guarded settings scalar SNAPSHOT: `multiMonitorMode`/`defaultFitMode`
 *  read once as strings (non-string/throwing reads as ''), and the boolean
 *  fields (`skipMismatchedOrientation`/`exhaustionAutoReset`, both
 *  default-true in this view) read once as booleans — a present non-boolean
 *  is not `true`, an absent/throwing read falls back to the view default.
 *  One snapshot per render, reused by every derivation below, so a getter
 *  that changes value between reads cannot make two consumers disagree. */
const guardedSettingsScalars = (settings: unknown): {
  multiMonitorMode: string;
  inSpanMode: boolean;
  skipMismatchedOrientation: boolean;
  exhaustionAutoReset: boolean;
  defaultFitMode: string;
} => {
  const boolOrFallbackTrue = (field: string): boolean => {
    try {
      const raw: unknown = (settings as Record<string, unknown> | null | undefined)?.[field];
      if (typeof raw === 'boolean') return raw;
      return raw === null || raw === undefined;
    } catch { return true; }
  };
  const multiMonitorMode = safeStringField(settings, 'multiMonitorMode');
  return {
    multiMonitorMode,
    inSpanMode: multiMonitorMode === 'span',
    skipMismatchedOrientation: boolOrFallbackTrue('skipMismatchedOrientation'),
    exhaustionAutoReset: boolOrFallbackTrue('exhaustionAutoReset'),
    defaultFitMode: safeStringField(settings, 'defaultFitMode'),
  };
};

/** Guarded caption reads (CaptionControls): a throwing `captionFor` /
 *  `hasOwnCaption` (hostile settings getters, a non-object overrides map)
 *  reads as all-false parts / no own caption instead of throwing render;
 *  part values count only literal `true` — a non-boolean part (string/
 *  number/object from a malformed settings shape) must never pose as a
 *  checked toggle, and one throwing part degrades only itself.
 *  `captionFor` constructs its result all-or-nothing (one throwing part
 *  getter aborts it, a throwing overrides getter loses the readable
 *  defaults), so the catch degrades to a DIRECT per-field snapshot:
 *  the own entry's fields when an own override is readable, else the
 *  `photoShow*` defaults — each field independently guarded. */
const guardedCaptionParts = (s: AppSettings | null, monitorId: string): PhotoCaptionParts => {
  try {
    const raw: unknown = captionFor(s, monitorId);
    if (!raw || typeof raw !== 'object') return { time: false, album: false, exif: false };
    const boolPart = (field: keyof PhotoCaptionParts): boolean => {
      try { return (raw as Record<string, unknown>)[field] === true; } catch { return false; }
    };
    return { time: boolPart('time'), album: boolPart('album'), exif: boolPart('exif') };
  } catch {
    const boolField = (read: () => unknown): boolean => {
      try { return read() === true; } catch { return false; }
    };
    let ownEntry: unknown;
    let hasOwnEntry = false;
    try {
      const raw: unknown = (s as Record<string, unknown> | null | undefined)?.photoCaptionByMonitor;
      if (raw && typeof raw === 'object' && !Array.isArray(raw)
        && typeof monitorId === 'string' && monitorId !== ALL_DISPLAYS
        && Object.hasOwn(raw as Record<string, unknown>, monitorId)) {
        hasOwnEntry = true;
        try { ownEntry = (raw as Record<string, unknown>)[monitorId]; } catch { ownEntry = undefined; }
      }
    } catch { hasOwnEntry = false; ownEntry = undefined; }
    if (hasOwnEntry) {
      if (!ownEntry || typeof ownEntry !== 'object' || Array.isArray(ownEntry)) return { time: false, album: false, exif: false };
      const entry = ownEntry as Record<string, unknown>;
      return {
        time: boolField(() => entry.time),
        album: boolField(() => entry.album),
        exif: boolField(() => entry.exif),
      };
    }
    const rec = s as Record<string, unknown> | null | undefined;
    return {
      time: boolField(() => rec?.photoShowTime),
      album: boolField(() => rec?.photoShowAlbum),
      exif: boolField(() => rec?.photoShowExif),
    };
  }
};
const guardedHasOwnCaption = (s: AppSettings | null, monitorId: string): boolean => {
  try { return hasOwnCaption(s, monitorId) === true; } catch { return false; }
};

/** Sanitized caption-overrides snapshot for the guarded patch fallbacks
 *  below: the map and each entry are read ONCE, per-field guarded (a
 *  throwing/non-`true` part degrades to false, a non-object entry to
 *  all-false parts, a throwing key/entry read drops only that entry);
 *  a hostile/absent map reads as no entries. Entries are returned as
 *  pairs so `__proto__`-style keys survive `Object.fromEntries`. */
const sanitizedCaptionOverrides = (s: AppSettings | null): Array<[string, PhotoCaptionParts]> => {
  try {
    const raw: unknown = (s as Record<string, unknown> | null | undefined)?.photoCaptionByMonitor;
    if (!raw || typeof raw !== 'object' || Array.isArray(raw)) return [];
    let keys: string[];
    try { keys = Object.keys(raw as Record<string, unknown>); } catch { return []; }
    const out: Array<[string, PhotoCaptionParts]> = [];
    for (const key of keys) {
      try {
        const entry: unknown = (raw as Record<string, unknown>)[key];
        if (!entry || typeof entry !== 'object' || Array.isArray(entry)) {
          out.push([key, { time: false, album: false, exif: false }]);
          continue;
        }
        const part = (field: keyof PhotoCaptionParts): boolean => {
          try { return (entry as Record<string, unknown>)[field] === true; } catch { return false; }
        };
        out.push([key, { time: part('time'), album: part('album'), exif: part('exif') }]);
      } catch { /* skip hostile entry */ }
    }
    return out;
  } catch { return []; }
};

/** Guarded caption patch: the lib patch verbatim on the happy path; a
 *  hostile `photoCaptionByMonitor` (throwing getter, proxy that throws
 *  on spread/keys, …) degrades to a plain patch built from the guarded
 *  rendered parts + the sanitized overrides snapshot instead of
 *  throwing the toggle. `null` only when no usable patch exists. */
const guardedCaptionPatch = (s: AppSettings | null, monitorId: string, part: keyof PhotoCaptionParts, on: boolean): Partial<AppSettings> | null => {
  try { return captionPatch(s, monitorId, part, on === true); } catch {
    try {
      if (typeof monitorId !== 'string') return null;
      if (monitorId === ALL_DISPLAYS) {
        const key = ({ time: 'photoShowTime', album: 'photoShowAlbum', exif: 'photoShowExif' } as const)[part];
        return key ? { [key]: on === true } : null;
      }
      if (!monitorId) return null;
      if (part !== 'time' && part !== 'album' && part !== 'exif') return null;
      const parts: PhotoCaptionParts = { ...guardedCaptionParts(s, monitorId), [part]: on === true };
      const entries = sanitizedCaptionOverrides(s).filter(([k]) => k !== monitorId);
      return { photoCaptionByMonitor: Object.fromEntries([...entries, [monitorId, parts]]) as AppSettings['photoCaptionByMonitor'] };
    } catch { return null; }
  }
};

/** Guarded follow-default patch: the lib patch verbatim when it does
 *  not throw; a hostile overrides map degrades to the sanitized
 *  snapshot minus this display ({} when the map is unreadable). */
const guardedFollowDefaultCaptionPatch = (s: AppSettings | null, monitorId: string): Partial<AppSettings> | null => {
  try { return followDefaultCaptionPatch(s, monitorId); } catch {
    try {
      if (typeof monitorId !== 'string') return null;
      const entries = sanitizedCaptionOverrides(s).filter(([k]) => k !== monitorId);
      return { photoCaptionByMonitor: Object.fromEntries(entries) as AppSettings['photoCaptionByMonitor'] };
    } catch { return null; }
  }
};

/** Plain-record shape probe (format.ts `isPlainPhotoEntry` parity): a
 *  non-null, non-array object whose prototype is `Object.prototype` or
 *  `null`. Class instances, arrays and hostile proxies (throwing probe)
 *  are not plain rows. */
const isPlainEntryObject = (entry: unknown): entry is Record<string, unknown> => {
  try {
    if (!entry || typeof entry !== 'object' || Array.isArray(entry)) return false;
    const proto: unknown = Object.getPrototypeOf(entry);
    return proto === Object.prototype || proto === null;
  } catch { return false; }
};

/** Saved-album completeness snapshot: a plain record whose consumed fields
 *  each read ONCE, guarded — string `albumSlug` (non-empty) + `displayName`,
 *  string-or-null/absent `coverThumbnailUrl`, finite-number-or-null/absent
 *  `imageCount`, boolean `isEnabled` (the optional cover/count fields are
 *  nullable in the wire type, so null/absent passes but a wrong-typed value
 *  does not). Returns a plain COPY carrying the captured fields (never the
 *  live row, whose getters could throw/change on a later read); anything
 *  incomplete reads as null and is skipped per entry. */
const completeSavedAlbum = (entry: unknown): SavedAlbum | null => {
  try {
    if (!isPlainEntryObject(entry)) return null;
    const record = entry;
    const albumSlug: unknown = record.albumSlug;
    const displayName: unknown = record.displayName;
    const coverThumbnailUrl: unknown = record.coverThumbnailUrl;
    const imageCount: unknown = record.imageCount;
    const isEnabled: unknown = record.isEnabled;
    const albumUrl: unknown = record.albumUrl;
    const addedAt: unknown = record.addedAt;
    if (typeof albumSlug !== 'string' || !albumSlug) return null;
    if (typeof displayName !== 'string') return null;
    if (coverThumbnailUrl !== undefined && coverThumbnailUrl !== null && typeof coverThumbnailUrl !== 'string') return null;
    if (imageCount !== undefined && imageCount !== null && (typeof imageCount !== 'number' || !Number.isFinite(imageCount))) return null;
    if (typeof isEnabled !== 'boolean') return null;
    return {
      albumSlug,
      displayName,
      albumUrl: typeof albumUrl === 'string' ? albumUrl : '',
      isEnabled,
      coverThumbnailUrl: typeof coverThumbnailUrl === 'string' ? coverThumbnailUrl : null,
      imageCount: typeof imageCount === 'number' ? imageCount : null,
      addedAt: typeof addedAt === 'number' && Number.isFinite(addedAt) ? addedAt : 0,
    };
  } catch { return null; }
};

/** Sanitized saved-albums snapshot: a non-array list reads as [], and each
 *  entry must be complete (see above) — hostile/incomplete rows are skipped
 *  individually instead of throwing the grid/count derivations. */
const sanitizedSavedAlbumsList = (list: unknown): SavedAlbum[] => {
  try {
    if (!Array.isArray(list)) return [];
    const out: SavedAlbum[] = [];
    for (const entry of list) {
      const valid = completeSavedAlbum(entry);
      if (valid) out.push(valid);
    }
    return out;
  } catch { return []; }
};

/** Photo-entry completeness for queue/favorite tiles: a plain non-array
 *  object with a usable string `id`, `filePath` (dereferenced by
 *  `photoPreviewSrc`) and `albumSlug` (dereferenced by `photoAlbumTitle`),
 *  whose rendered dimension/byte fields also read without throwing (the
 *  orientation filter and tile meta re-read them). Anything else is
 *  excluded per entry instead of throwing the section render. */
const completePhotoEntry = (entry: unknown): PhotoItem | null => {
  try {
    if (!entry || typeof entry !== 'object' || Array.isArray(entry)) return null;
    const record = entry as Record<string, unknown>;
    // Capture EVERY field a consumer re-reads ONCE (tile badges/meta/preview,
    // favorite state, current-photo actions, album link, span latest-wins):
    // featured (PhotoBadges), downloadedAt (preview cache-buster + tile
    // memo), isFavorite (current-photo favorite toggle), width/height
    // (dims + orientation filter), bytes (tile meta), albumUrl
    // (safeAlbumUrl), lastShownAt (latest-wins comparison). A throwing
    // getter on any of them excludes the entry now instead of throwing
    // mid-render (id/filePath/albumSlug are type-checked above).
    const id: unknown = record.id;
    const filePath: unknown = record.filePath;
    const albumSlug: unknown = record.albumSlug;
    const featured: unknown = record.featured;
    const downloadedAt: unknown = record.downloadedAt;
    const isFavorite: unknown = record.isFavorite;
    const width: unknown = record.width;
    const height: unknown = record.height;
    const bytes: unknown = record.bytes;
    const albumUrl: unknown = record.albumUrl;
    const lastShownAt: unknown = record.lastShownAt;
    if (typeof id !== 'string' || !id || typeof filePath !== 'string' || typeof albumSlug !== 'string') return null;
    // PLAIN snapshot copy with typed fields — never the live row, whose
    // getters could throw/change on a later read by a tile/action. Each
    // captured field is type-checked/coerced to its PhotoItem type here:
    // strings stay strings (albumUrl falls back to ''), booleans count
    // only literal true, numbers must be finite (null/0 fallbacks).
    return {
      id,
      filePath,
      albumSlug,
      albumUrl: typeof albumUrl === 'string' ? albumUrl : '',
      width: typeof width === 'number' && Number.isFinite(width) ? width : null,
      height: typeof height === 'number' && Number.isFinite(height) ? height : null,
      bytes: typeof bytes === 'number' && Number.isFinite(bytes) ? bytes : 0,
      featured: featured === true,
      isFavorite: isFavorite === true,
      downloadedAt: typeof downloadedAt === 'number' && Number.isFinite(downloadedAt) ? downloadedAt : 0,
      lastShownAt: typeof lastShownAt === 'number' && Number.isFinite(lastShownAt) ? lastShownAt : null,
    };
  } catch { return null; }
};

/** Sanitized photo-list snapshot: a non-array list reads as [], and each
 *  entry must be complete (see above) — hostile entries are skipped
 *  individually. */
const sanitizedPhotoList = (list: unknown): PhotoItem[] => {
  try {
    if (!Array.isArray(list)) return [];
    const out: PhotoItem[] = [];
    for (const entry of list) {
      const valid = completePhotoEntry(entry);
      if (valid) out.push(valid);
    }
    return out;
  } catch { return []; }
};

/** Album titles from the latest photo status (read where a tile renders).
 *  Guarded read: a throwing getState/photoStatus/albumTitles getter reads
 *  as no titles (the readable-slug fallback inside photoAlbumTitle)
 *  instead of throwing the tile render; the title lookup itself is
 *  likewise guarded so a hostile slug/title shape reads as ''. */
const photoAlbumName = (photo: PhotoItem): string => {
  let titles: Record<string, string> | undefined;
  try {
    titles = useAppStore.getState().photoStatus?.albumTitles;
  } catch { titles = undefined; }
  try { return photoAlbumTitle(photo, titles); } catch { return ''; }
};

const PhotoBadges: React.FC<{ photo: PhotoItem; title?: string }> = ({ photo, title }) => (
  <div className="photo-badges" title={title ?? photoAlbumName(photo)}>
    <Badge>{title ?? photoAlbumName(photo)}</Badge>
    {photo.featured && <Badge tone="warn">Featured</Badge>}
  </div>
);

/** Photo status events replace every photo object, so compare by what the tile shows —
 *  including dimensions, file and the resolved album title. */
const PhotoTileMedia = React.memo(
  ({ photo, albumTitle }: { photo: PhotoItem; albumTitle: string }) => (
    <>
      <Thumb src={photoPreviewSrc(photo)} alt={albumTitle} height={112} lazy contain />
      <PhotoBadges photo={photo} title={albumTitle} />
      <div className="photo-meta">{photoDims(photo)} · {formatBytes(photo.bytes)}</div>
    </>
  ),
  (a, b) =>
    a.photo.id === b.photo.id &&
    a.photo.featured === b.photo.featured &&
    a.photo.isFavorite === b.photo.isFavorite &&
    a.photo.bytes === b.photo.bytes &&
    a.photo.albumSlug === b.photo.albumSlug &&
    a.photo.albumUrl === b.photo.albumUrl &&
    a.photo.width === b.photo.width &&
    a.photo.height === b.photo.height &&
    a.photo.downloadedAt === b.photo.downloadedAt &&
    a.photo.filePath === b.photo.filePath &&
    a.albumTitle === b.albumTitle,
);

const PhotoTile: React.FC<{ photo: PhotoItem; children: React.ReactNode }> = ({ photo, children }) => (
  <article className="card photo-tile">
    <PhotoTileMedia photo={photo} albumTitle={photoAlbumName(photo)} />
    <div className="photo-actions">{children}</div>
  </article>
);

/** "On the wallpaper": the caption parts, for every display or one display at a time. */
export const CaptionControls: React.FC<{
  settings: AppSettings | null;
  monitors: MonitorInfo[];
  onChange: (patch: Partial<AppSettings>) => void;
  // Records the "Use All displays setting" activation in the host view's
  // settle-focus machinery (its settings save is a pending photo action):
  // the button unmounts when the landed patch clears the override, which
  // would otherwise strand its focus on <body>.
  onUseAllDisplaysActivate?: () => void;
  // Clears that host record when onChange itself throws synchronously,
  // so neither focus record outlives a refused activation.
  onUseAllDisplaysAbort?: () => void;
}> = ({ settings, monitors, onChange, onUseAllDisplaysActivate, onUseAllDisplaysAbort }) => {
  const [scope, setScope] = useState<string>(ALL_DISPLAYS);
  // Monitors snapshot guards: a non-array monitors prop (or null/foreign
  // entries, entries without a usable string monitorId, throwing getters)
  // reads as no usable displays instead of throwing the length/find/map
  // derivations below; every read keys off this snapshot + guarded ids.
  const safeMonitors: MonitorInfo[] = ((): MonitorInfo[] => {
    try {
      if (!Array.isArray(monitors)) return [];
      const out: MonitorInfo[] = [];
      for (const m of monitors) {
        try {
          if (!m || typeof m !== 'object' || Array.isArray(m)) continue;
          if (guardedMonitorIdOf(m) === null) continue;
          out.push(m);
        } catch { continue; }
      }
      return out;
    } catch { return []; }
  })();
  // With exactly one display there is no picker: scope to that display
  // only while it HAS its own override (patching the All-displays default
  // would leave the override shadowing the change on the only display that
  // exists); with no override, edits go to the All-displays default it
  // follows instead of minting a shadowing per-display override. With
  // several displays, an unplugged selection falls back to "All displays".
  const firstMonitorId = safeMonitors.length === 1 ? guardedMonitorIdOf(safeMonitors[0]) : null;
  const current = safeMonitors.length === 1 && firstMonitorId
    ? (guardedHasOwnCaption(settings, firstMonitorId) ? firstMonitorId : ALL_DISPLAYS)
    : safeMonitors.some((m) => guardedMonitorIdOf(m) === scope) ? scope : ALL_DISPLAYS;
  const parts = guardedCaptionParts(settings, current);
  const own = guardedHasOwnCaption(settings, current);
  const nameOf = (id: string) => {
    try {
      const found = safeMonitors.find((m) => guardedMonitorIdOf(m) === id);
      const name = found ? guardedMonitorName(found) : '';
      return name || undefined;
    } catch { return undefined; }
  };
  // Deduped by display NAME (two displays can share one name): the hint
  // below reads "X has its own caption", never "DELL, DELL have theirs".
  // The whole derivation is guarded: a throwing captionOverrides read (or
  // a non-object overrides map) reads as no overrides.
  const withOwn = ((): string[] => {
    try {
      const overrides: unknown = captionOverrides(settings);
      if (!overrides || typeof overrides !== 'object' || Array.isArray(overrides)) return [];
      const names = Object.keys(overrides).map(nameOf).filter((n): n is string => !!n);
      return [...new Set(names)];
    } catch { return []; }
  })();
  const toggle = (part: keyof PhotoCaptionParts, label: string, description?: string) => (
    <ToggleRow
      label={label}
      description={description}
      checked={parts[part]}
      disabled={settings === null}
      onChange={(next) => {
        const patch = guardedCaptionPatch(settings, current, part, next);
        if (!patch) return;
        try { onChange(patch); } catch { /* guarded: a throwing host must not escape the toggle */ }
      }}
    />
  );
  // "Use All displays setting" unmounts on activation (the landed patch
  // clears this display's own override): without a settle record its focus
  // strands on <body>. The host view records the activation too (its save
  // is a pending action whose settle lands on the heading); this local
  // record mirrors the view's unmount-on-activation rescue so the controls
  // also settle standalone — consumed on the first commit after the click,
  // only from the stranded-<body> state.
  const useAllDisplaysFocusKeyRef = useRef<string | null>(null);
  useEffect(() => {
    const key = useAllDisplaysFocusKeyRef.current;
    if (!key) return;
    useAllDisplaysFocusKeyRef.current = null;
    // Guarded reads/focus: a throwing activeElement/querySelector/focus
    // must not escape the rescue effect (the ref is already consumed).
    try {
      let stranded = false;
      try { stranded = document.activeElement === document.body; } catch { stranded = false; }
      if (!stranded) return;
      let el: HTMLElement | null = null;
      try { el = document.querySelector<HTMLElement>(`[data-settle-key="${key}"]`); } catch { el = null; }
      let focused = false;
      try {
        if (el && !('disabled' in el && (el as HTMLButtonElement).disabled)) { el.focus(); focused = true; }
      } catch { focused = false; }
      if (focused) return;
      let heading: HTMLElement | null = null;
      try { heading = document.querySelector<HTMLElement>('h2[tabindex="-1"]'); } catch { heading = null; }
      if (heading) {
        try { heading.focus(); } catch { /* guarded */ }
        return;
      }
      try { document.querySelector<HTMLElement>('input[type="checkbox"]:not(:disabled)')?.focus(); } catch { /* guarded */ }
    } catch { /* guarded */ }
  });
  const useAllDisplays = () => {
    // Patch FIRST (a hostile map failing here leaves both focus records
    // untouched), then records BEFORE onChange: the host's synchronous
    // backup-gate refusal clears the settle record itself, so it must
    // already be standing when onChange runs. A synchronously throwing
    // onChange aborts BOTH records instead of orphaning them.
    const patch = guardedFollowDefaultCaptionPatch(settings, current);
    if (!patch) return;
    useAllDisplaysFocusKeyRef.current = 'use-all-displays';
    try { onUseAllDisplaysActivate?.(); } catch { /* guarded: the local rescue record stands */ }
    try { onChange(patch); } catch {
      useAllDisplaysFocusKeyRef.current = null;
      try { onUseAllDisplaysAbort?.(); } catch { /* guarded */ }
    }
  };
  return (
    <>
      <div style={{ fontSize: 13, fontWeight: 600, margin: '14px 0 4px' }}>On the wallpaper</div>
      {safeMonitors.length > 1 && (
        <div className="settings-field" style={{ marginBottom: 4 }}>
          <span>Display</span>
          <Dropdown<string>
            label="Caption display"
            value={current}
            options={[[ALL_DISPLAYS, 'All displays'] as const, ...safeMonitors.map((m) => [guardedMonitorIdOf(m) ?? '', guardedMonitorName(m) || guardedMonitorIdOf(m) || ''] as const)]}
            onChange={setScope}
          />
          <span className="view-subtitle">
            {current === ALL_DISPLAYS
              ? withOwn.length > 0
                ? `${withOwn.join(', ')} ${withOwn.length === 1 ? 'has its' : 'have their'} own caption.`
                : 'Every display shows the same caption. Pick a display to change only that one.'
              : own
                ? 'This display has its own caption.'
                : 'This display follows All displays until you change something here.'}
          </span>
          {own && (
            <div>
              <button type="button" className="button" style={{ marginTop: 6 }} data-settle-key="use-all-displays"
                onClick={useAllDisplays}>
                Use All displays setting
              </button>
            </div>
          )}
        </div>
      )}
      {safeMonitors.length === 1 && own && (
        <div>
          <button type="button" className="button" style={{ marginTop: 6 }} data-settle-key="use-all-displays"
            onClick={useAllDisplays}>
            Use All displays setting
          </button>
        </div>
      )}
      {toggle('time', 'Time and date')}
      {toggle('album', 'Album name')}
      {toggle('exif', 'Camera settings', "Camera, lens, aperture, shutter and ISO from the photo's EXIF.")}
    </>
  );
};

/** Starting color when "Custom color" is picked (the Windows default blue). */
const DEFAULT_PHOTO_SCHEME_COLOR = '#0078D4';

/** Windows: the accent color while the primary display shows photos (they have no scheme color). */
export const PhotoSchemeColorControls: React.FC<{
  settings: AppSettings | null;
  onChange: (patch: Partial<AppSettings>) => void;
}> = ({ settings, onChange }) => {
  // String guard BEFORE normalizeHex/rustTrim (both dereference string
  // methods): a non-string stored color (or a throwing getter) reads as
  // unset ('') instead of throwing the controls render.
  const raw = ((): string => {
    try {
      const value: unknown = settings?.photoSchemeColor;
      return typeof value === 'string' ? value : '';
    } catch { return ''; }
  })();
  const custom = normalizeHex(raw);
  // Mirror the backend parse: 'auto' is trimmed/case-folded, and only a
  // 6-digit hex is a stored custom color ('#abc' reads as Unchanged — the
  // 3-digit expansion normalizeHex offers for picker input must not pose
  // as a stored fixed color here).
  const trimmed = rustTrim(raw);
  const isSixDigitHex = /^#?[0-9a-f]{6}$/i.test(trimmed);
  const mode = trimmed.toLowerCase() === 'auto' ? 'auto' : isSixDigitHex ? 'custom' : '';
  // Guarded read: a throwing/non-boolean adjustWindowsColor reads as not
  // explicitly turned off instead of throwing the controls render.
  const turnedOff = ((): boolean => {
    try { return settings?.adjustWindowsColor === false; } catch { return false; }
  })();
  return (
    <div className="settings-field" style={{ marginTop: 12 }}>
      <span>Windows color</span>
      {/* Settings not loaded yet: show a loading placeholder (value absent
          from the options) and disable, instead of posing as "Don't change". */}
      <Dropdown<string> label="Windows color for photos" value={settings === null ? '__loading_settings__' : mode}
        placeholder={settings === null ? 'Loading settings…' : undefined} disabled={settings === null}
        options={[['', 'Don’t change'], ['auto', 'Match each photo'], ['custom', 'Custom color']]}
        onChange={(next) => onChange({ photoSchemeColor: next === 'custom' ? (isSixDigitHex ? custom ?? DEFAULT_PHOTO_SCHEME_COLOR : DEFAULT_PHOTO_SCHEME_COLOR) : next })} />
      {mode === 'custom' && (
        <ColorPicker label="Color" value={custom ?? DEFAULT_PHOTO_SCHEME_COLOR}
          onChange={(hex) => onChange({ photoSchemeColor: hex })} />
      )}
      <span className="view-subtitle">
        {settings === null
          ? 'Loading settings…'
          : turnedOff
            ? 'Turned off in Settings › Windows color.'
            : 'The accent color Windows uses while the main display shows photos.'}
      </span>
    </div>
  );
};

/** Long lists show this many tiles first. */
const TILE_PAGE = 60;

const ShowMore: React.FC<{ shown: number; total: number; onMore: () => void; settleKey: string }> = ({ shown, total, onMore, settleKey }) =>
  total > shown ? (
    <div style={{ marginTop: 10 }}>
      <button type="button" className="button" data-settle-key={settleKey} onClick={onMore}>Show more ({total - shown})</button>
    </div>
  ) : null;

export const PhotosApiView: React.FC = () => {
  const photoStatus = useAppStore((s) => s.photoStatus);
  const settings = useAppStore((s) => s.settings);
  const savedAlbums = useAppStore((s) => s.savedAlbums);
  const publicCatalog = useAppStore((s) => s.publicCatalog);
  const monitors = useAppStore((s) => s.monitors);
  const wallpapers = useAppStore((s) => s.wallpapers);
  const selectedMonitorId = useAppStore((s) => s.selectedMonitorId);
  const setPhotoFilter = useAppStore((s) => s.setPhotoFilter);
  const fetchPublicCatalog = useAppStore((s) => s.fetchPublicCatalog);
  const addAlbum = useAppStore((s) => s.addAlbum);
  const toggleAlbum = useAppStore((s) => s.toggleAlbum);
  const removeAlbum = useAppStore((s) => s.removeAlbum);
  const rotateNextPhoto = useAppStore((s) => s.rotateNextPhoto);
  const setPhotoFavorite = useAppStore((s) => s.setPhotoFavorite);
  const applyFavoritePhoto = useAppStore((s) => s.applyFavoritePhoto);
  const blacklistAndSkipPhoto = useAppStore((s) => s.blacklistAndSkipPhoto);
  const setCacheLimit = useAppStore((s) => s.setCacheLimit);
  const clearPhotoCache = useAppStore((s) => s.clearPhotoCache);
  const resetPhotoHistory = useAppStore((s) => s.resetPhotoHistory);
  const triggerPhotoRefill = useAppStore((s) => s.triggerPhotoRefill);
  const updateSettings = useAppStore((s) => s.updateSettings);
  const applyMonitorSource = useAppStore((s) => s.applyMonitorSource);
  const retryPhotoNow = useAppStore((s) => s.retryPhotoNow);
  const refreshLive = useAppStore((s) => s.refreshLive);

  const [catalogOpen, setCatalogOpen] = useState(false);
  const [catalogError, setCatalogError] = useState<string | null>(null);
  const [albumInput, setAlbumInput] = useState('');
  const [albumMsg, setAlbumMsg] = useState<string | null>(null);
  const [cacheDraft, setCacheDraft] = useState<number | null>(null);
  // A counter, so the first action to finish does not re-enable buttons while another still runs.
  const [pendingActions, setPendingActions] = useState(0);
  const photoActionPending = pendingActions > 0;
  // Synchronous mirror for async rechecks (post-confirm gates, reloads):
  // the state counter lags a render behind a just-started mutation.
  const pendingActionsRef = useRef(0);
  // Settle refocus for pending-disabled controls (ToggleRow pattern): the
  // current-photo Next/Hide buttons, the queue Show-next/Hide buttons, the
  // raw album checkboxes, the storage slider and Get-new-photos all disable
  // while a photo action is in flight, dropping a focused control's focus
  // to <body>. Record the initiating control (focus capture, plus the
  // click itself for engines where a mouse click never focuses) and hand
  // focus back on settle — only from the stranded-<body> state, and to the
  // view heading when the recorded control unmounted (a hidden photo's
  // tile) or stayed disabled. A move away during the flight (away
  // listeners below) ends the record.
  const photosRootRef = useRef<HTMLDivElement>(null);
  const settleFocusKeyRef = useRef<string | null>(null);
  const newPhotosDropdownRef = useRef<HTMLDivElement>(null);
  // Set when a New-photos dropdown close-without-action clears its key:
  // the close's own refocus of the trigger (choose/toggle) fires a focusin
  // that would immediately re-record the just-cleared key. The next
  // focusin for that key consumes the suppression instead of recording.
  const newPhotosDropdownSuppressRef = useRef(false);
  // An inert/hidden candidate can never take focus (the browser silently
  // drops the focus() call, stranding focus on <body>): inert property or
  // inert ancestor, the hidden attribute/property, aria-hidden ancestry, or
  // a computed display:none / visibility:hidden all disqualify it. Every
  // probe is individually guarded — a throwing probe reads as "not hidden
  // by THAT signal" so a hostile DOM cannot disqualify every candidate.
  const isSettleCandidateUsable = (el: HTMLElement): boolean => {
    try {
      let inert: unknown;
      try { inert = (el as unknown as { inert?: unknown }).inert; } catch { inert = undefined; }
      if (inert === true) return false;
      try { if (el.closest?.('[inert]')) return false; } catch { /* probe skipped */ }
      try { if (el.closest?.('[aria-hidden="true"]')) return false; } catch { /* probe skipped */ }
      try {
        if ((el as HTMLElement).hidden) return false;
        if (el.getAttribute?.('hidden') !== null && el.getAttribute?.('hidden') !== undefined) return false;
      } catch { /* probe skipped */ }
      try {
        const cs = window.getComputedStyle(el);
        if (cs.display === 'none' || cs.visibility === 'hidden' || cs.visibility === 'collapse') return false;
      } catch { /* probe skipped */ }
      return true;
    } catch { return true; }
  };
  const settleElForKey = (key: string): HTMLElement | null => {
    const root = photosRootRef.current;
    if (!root) return null;
    // Safe scan: a selector built from an exotic key must read as "no
    // match", never throw into the settle machinery; the attribute scan
    // needs no selector parsing. Candidates are SKIPPED when inert/hidden
    // (a later usable element with the same key may still win) instead of
    // returning the first inert/hidden match whose focus() would no-op.
    let candidates: HTMLElement[] = [];
    try {
      candidates = [...root.querySelectorAll<HTMLElement>('[data-settle-key]')]
        .filter((candidate) => {
          try { return candidate.getAttribute('data-settle-key') === key; } catch { return false; }
        });
    } catch { candidates = []; }
    if (candidates.length === 0) {
      try {
        const hit = root.querySelector<HTMLElement>(`[data-settle-key="${escapeCssAttributeValue(key)}"]`) ?? null;
        if (hit) candidates = [hit];
      } catch { candidates = []; }
    }
    for (const el of candidates) {
      // A key on a wrapper (the New photos Dropdown, whose trigger button
      // carries no key of its own) resolves to the actual focusable control
      // inside it — focusing the wrapper would not restore the control.
      // The first USABLE (not disabled/inert/hidden) descendant wins.
      if (!/^(BUTTON|INPUT|SELECT|TEXTAREA)$/.test(el.tagName)) {
        try {
          const descendants = [...el.querySelectorAll<HTMLElement>('button, input, select, textarea')];
          const usable = descendants.find((d) => {
            try { return !('disabled' in d && (d as HTMLButtonElement).disabled) && isSettleCandidateUsable(d); }
            catch { return false; }
          });
          const resolved = usable ?? descendants[0] ?? el;
          if (isSettleCandidateUsable(resolved)) return resolved;
          continue;
        } catch {
          if (isSettleCandidateUsable(el)) return el;
          continue;
        }
      }
      if (isSettleCandidateUsable(el)) return el;
    }
    return null;
  };
  // Consume-or-clear for exit paths that never start a pending action
  // (confirm cancels, post-confirm aborts, invalid submits): the away
  // listeners only run while pending, so a key recorded before such an
  // exit would otherwise survive and let a LATER settle steal focus to
  // the stale control. Only the matching key is cleared — a record a
  // newer initiation replaced belongs to that initiation.
  const clearSettleFocusKey = (key: string) => {
    if (settleFocusKeyRef.current === key) settleFocusKeyRef.current = null;
  };
  const focusPhotosHeading = () => photosRootRef.current?.querySelector<HTMLElement>('h2[tabindex="-1"]')?.focus();
  // Controls disabled solely by a refill (isRefilling) drop focus the same
  // way pending-disabled ones do, so the settle watch and the away
  // listeners must treat a refill as pending too — otherwise a refill-only
  // disable strands focus on <body> and is never restored.
  // Shared playback-Next claim, keyed by the DRAWN monitor (PlaybackBar
  // parity via drawnPlaybackFor): a Next in flight from the bar/drawer/menu
  // for the display this view actually draws disables Next/Show-next here,
  // and this view's Next takes the same claim so no surface double-advances.
  // Declared here (before the settle watch) so a shared-Next disable drops
  // focus the same way a local pending disable does: settlePending below
  // includes it, so the stranded focus is handed back when the shared claim
  // releases (item landed / failsafe), not while the button stays disabled.
  // Shared drawn-Next key (PlaybackBar `drawnPlaybackFor` parity): the
  // pending gate below AND the claim in runSharedNextPhoto key off this one
  // resolution, whose routed-group recount counts only span-ELIGIBLE
  // members — keying one off drawnPlaybackFor and the other off a snapshot
  // with an eligibility-blind recount let an ineligible span source split
  // the claim from the gate (double-advance / never-disabled Next).
  const drawnPlaybackNextMonitorIdFor = (monitorId: string): string => {
    try {
      const drawnId: unknown = drawnPlaybackFor(useAppStore.getState(), monitorId).monitor?.monitorId;
      return typeof drawnId === 'string' && drawnId ? drawnId : monitorId;
    } catch { return monitorId; }
  };
  const drawnPlaybackNextInfoFor = (monitorId: string): { monitorId: string; drawsSpan: boolean; itemId: string | null } | null => {
    try {
      const drawn = drawnPlaybackFor(useAppStore.getState(), monitorId);
      let drawnId: unknown;
      try { drawnId = drawn.monitor?.monitorId; } catch { drawnId = undefined; }
      if (typeof drawnId !== 'string' || !drawnId) return null;
      // Item-id normalization parity with `capturedDrawnItemId`
      // (SourceDetails, the clearance this snapshot is compared against,
      // round-54): only a NON-BLANK string is an identity — a blank
      // ('')/whitespace-only/non-string activeWallpaperId reads as ABSENT
      // and falls through to the photo id (likewise non-blank-only), exactly
      // as the clearance re-read normalizes it. Capturing a blank/non-string
      // active id verbatim (the pre-R54 read) made the snapshot disagree
      // with every later clearance read for those shapes, so an unrelated
      // store emission falsely released the Next claim.
      const nonBlankItemId = (value: unknown): string | null => {
        try { return typeof value === 'string' && rustTrim(value) !== '' ? value : null; } catch { return null; }
      };
      let itemId: string | null = null;
      try {
        itemId = nonBlankItemId(drawn.monitor?.activeWallpaperId);
      } catch { itemId = null; }
      if (itemId === null) {
        try {
          itemId = nonBlankItemId(drawn.photo?.id);
        } catch { /* no photo identity */ }
      }
      let drawsSpan = false;
      try { drawsSpan = drawn.drawsSpan === true; } catch { drawsSpan = false; }
      return { monitorId: drawnId, drawsSpan, itemId };
    } catch { return null; }
  };
  const drawnNextMonitorId = ((): string | null => {
    let activeId: string | null = null;
    try {
      if (Array.isArray(monitors)) {
        // Guarded derivation: per-entry guarded ids (a null/throwing entry
        // is skipped, never aborts the find for the remaining entries).
        let firstId: string | null = null;
        for (const monitor of monitors) {
          const id = guardedMonitorIdOf(monitor);
          if (id === null) continue;
          if (firstId === null) firstId = id;
          if (id === selectedMonitorId) { activeId = id; break; }
        }
        if (activeId === null) activeId = firstId;
      }
    } catch { activeId = null; }
    if (!activeId) return null;
    return drawnPlaybackNextMonitorIdFor(activeId);
  })();
  const sharedNextPending = usePlaybackNextPending(drawnNextMonitorId);
  // Guarded scalar snapshots (see helpers above): one guarded read per
  // field per render, reused by every derivation/JSX gate below — a
  // throwing/non-finite/non-boolean status or settings field can neither
  // throw render nor make two consumers disagree between reads.
  const photoStatusScalars = guardedPhotoStatusScalars(photoStatus);
  const settingsScalars = guardedSettingsScalars(settings);
  const isRefilling = photoStatusScalars.isRefilling;
  const settlePending = photoActionPending || isRefilling || sharedNextPending;
  const settlePendingRef = useRef(settlePending);
  settlePendingRef.current = settlePending;
  // Clear the New-photos dropdown's settle key on a close/cancel that
  // started no pending action: the away listeners only clear while an
  // action is pending, so a key recorded by the dropdown's
  // pointerdown/focus would otherwise survive the cancel and let a later
  // unrelated settle steal focus to the stale trigger.
  const clearNewPhotosDropdownKeyIfIdle = () => {
    if (settlePendingRef.current || pendingActionsRef.current > 0) return;
    clearSettleFocusKey('new-photos-downloads-per-day');
  };
  // Document-level half of the dropdown cancel clear: an outside press
  // (including one landing outside this view's root, where the root's
  // React capture handlers never fire) dismisses the menu, and Escape
  // closes it from the document handler — both without an action, so
  // the recorded key must not survive for a later settle to consume.
  // Pending-gated like the away listeners: a close caused by a refill
  // disabling the dropdown keeps its key for the settle recovery.
  useEffect(() => {
    const idle = () => !settlePendingRef.current && pendingActionsRef.current === 0;
    const onKeyDown = (event: KeyboardEvent) => {
      if (event.key !== 'Escape') return;
      if (settleFocusKeyRef.current !== 'new-photos-downloads-per-day' || !idle()) return;
      const wrapper = newPhotosDropdownRef.current;
      if (wrapper?.querySelector('button[aria-expanded="true"]')
        || (document.activeElement instanceof Node && !!wrapper?.contains(document.activeElement))) {
        clearSettleFocusKey('new-photos-downloads-per-day');
      }
    };
    const onPointerDown = (event: PointerEvent) => {
      if (settleFocusKeyRef.current !== 'new-photos-downloads-per-day' || !idle()) return;
      const target = event.target;
      if (target instanceof Element && target.closest?.('.dropdown-menu')) return;
      if (target instanceof Node && newPhotosDropdownRef.current?.contains(target)) return;
      clearSettleFocusKey('new-photos-downloads-per-day');
    };
    document.addEventListener('keydown', onKeyDown, true);
    document.addEventListener('pointerdown', onPointerDown, true);
    return () => {
      document.removeEventListener('keydown', onKeyDown, true);
      document.removeEventListener('pointerdown', onPointerDown, true);
    };
  }, []);
  const prevPhotoPendingRef = useRef(settlePending);
  useEffect(() => {
    const was = prevPhotoPendingRef.current;
    prevPhotoPendingRef.current = settlePending;
    if (!was || settlePending) return;
    const key = settleFocusKeyRef.current;
    settleFocusKeyRef.current = null;
    if (!key || document.activeElement !== document.body) return;
    const el = settleElForKey(key);
    // Verify the focus actually LANDED after the attempt: an inert/hidden
    // (or otherwise unfocusable) candidate silently drops focus(), leaving
    // activeElement on <body> — fall back to the heading instead of
    // stranding there believing the restore worked.
    let landed = false;
    if (el && !('disabled' in el && (el as HTMLButtonElement).disabled)) {
      try { el.focus(); landed = document.activeElement === el; } catch { landed = false; }
    }
    if (!landed) focusPhotosHeading();
  }, [settlePending]);
  // Buttons that unmount ON ACTIVATION (Show more on its final page, the
  // albums/catalog Retry buttons whose error blocks clear on click) never
  // start a pending action, so the settle watch above cannot rescue their
  // focus. Their clicks record a key here; the first commit after the
  // click consumes it — landing on the heading when the button unmounted
  // (focus stranded on <body>), refocusing it when it stayed mounted but
  // the click never focused it (WKWebView), and leaving any real focus
  // placement alone.
  const unmountFocusKeyRef = useRef<string | null>(null);
  useEffect(() => {
    const key = unmountFocusKeyRef.current;
    if (!key) return;
    unmountFocusKeyRef.current = null;
    if (settleFocusKeyRef.current === key) settleFocusKeyRef.current = null;
    if (document.activeElement !== document.body) return;
    const el = settleElForKey(key);
    let landed = false;
    if (el && !('disabled' in el && (el as HTMLButtonElement).disabled)) {
      try { el.focus(); landed = document.activeElement === el; } catch { landed = false; }
    }
    if (!landed) focusPhotosHeading();
  });
  useEffect(() => {
    const insideRecorded = (target: EventTarget | null): boolean => {
      const key = settleFocusKeyRef.current;
      if (!key || !(target instanceof Node)) return false;
      return !!settleElForKey(key)?.contains(target);
    };
    const clearIfOutside = (event: Event) => {
      if (!settlePendingRef.current) return;
      if (!insideRecorded(event.target)) settleFocusKeyRef.current = null;
    };
    const clearAny = () => {
      if (settlePendingRef.current) settleFocusKeyRef.current = null;
    };
    const onKeyDown = (event: Event) => {
      const key = (event as KeyboardEvent).key;
      if (key !== 'ArrowLeft' && key !== 'ArrowRight' && key !== 'ArrowUp' && key !== 'ArrowDown'
        && key !== 'PageDown' && key !== 'PageUp' && key !== 'Home' && key !== 'End' && key !== ' ' && key !== 'Spacebar') return;
      clearIfOutside(event);
    };
    document.addEventListener('pointerdown', clearIfOutside, true);
    document.addEventListener('focusin', clearIfOutside, true);
    document.addEventListener('wheel', clearAny, true);
    document.addEventListener('touchmove', clearAny, true);
    document.addEventListener('scroll', clearAny, true);
    document.addEventListener('keydown', onKeyDown, true);
    return () => {
      document.removeEventListener('pointerdown', clearIfOutside, true);
      document.removeEventListener('focusin', clearIfOutside, true);
      document.removeEventListener('wheel', clearAny, true);
      document.removeEventListener('touchmove', clearAny, true);
      document.removeEventListener('scroll', clearAny, true);
      document.removeEventListener('keydown', onKeyDown, true);
    };
  }, []);
  const [favoritesShown, setFavoritesShown] = useState(TILE_PAGE);
  const [queueShown, setQueueShown] = useState(TILE_PAGE);
  const favoritesSection = useRef<HTMLElement>(null);
  const catalogSection = useRef<HTMLDivElement>(null);
  const catalogToggleRef = useRef<HTMLButtonElement>(null);
  const catalogDrawerRef = useRef<HTMLDivElement>(null);
  // A catalog close initiated while keyboard focus sat inside the drawer:
  // the close must land focus on the heading instead of stranding it on
  // <body> when the drawer unmounts after its exit animation.
  const catalogCloseFocusRef = useRef(false);
  // Whether the CURRENT toggle press minted the close-focus records above
  // (pointerdown while focus sat inside the drawer). A press that ends
  // without a click — dragged off the toggle, released outside it, or
  // cancelled — must clear that mint again: the records would otherwise
  // survive and force the inside-drawer close path on a LATER, unrelated
  // close (e.g. a keyboard toggle pressed while focus is elsewhere).
  const catalogTogglePressMintedRef = useRef(false);
  const clearCatalogTogglePressRecord = () => {
    if (!catalogTogglePressMintedRef.current) return;
    catalogTogglePressMintedRef.current = false;
    catalogCloseFocusRef.current = false;
    if (unmountFocusKeyRef.current === 'catalog-toggle') unmountFocusKeyRef.current = null;
  };
  useEffect(() => {
    // Release outside the toggle fires no click on it (and, for a mouse
    // press without implicit capture, no pointerup on it either), so watch
    // the window: a pointerup whose target is outside the toggle while a
    // minting press is still down ends that press without a click. A
    // release INSIDE the toggle keeps the mint — the click that follows
    // consumes it via openCatalog.
    const onPointerUp = (event: PointerEvent) => {
      if (!catalogTogglePressMintedRef.current) return;
      const toggle = catalogToggleRef.current;
      if (toggle && event.target instanceof Node && toggle.contains(event.target)) return;
      clearCatalogTogglePressRecord();
    };
    const onPointerCancel = () => clearCatalogTogglePressRecord();
    window.addEventListener('pointerup', onPointerUp, true);
    window.addEventListener('pointercancel', onPointerCancel, true);
    return () => {
      window.removeEventListener('pointerup', onPointerUp, true);
      window.removeEventListener('pointercancel', onPointerCancel, true);
    };
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, []);
  // The albums-mode "featured only" preference, remembered while the derived status flag
  // (forced false in All mode, true in Featured mode) must not overwrite it.
  // Seeded from the persisted, mode-independent preference (see SourceDetails),
  // not from a hardcoded false or the mode-derived status flag.
  const [albumsFeaturedOnly, setAlbumsFeaturedOnly] = useState<boolean>(() => storedAlbumsFeaturedOnly() ?? false);
  // While a featured-only toggle write is in flight, the optimistic value
  // is authoritative: a status event landing before the backend reflects
  // the change must not re-sync (and snap the toggle back) from the
  // not-yet-updated derived/persisted flags.
  const albumsFeaturedOnlyFlightRef = useRef(0);
  // Shared albums-featured write tracker (SourceDetails): a drawer pick
  // in flight must gate this view's segmented/Featured writes too, or
  // they re-send the stale persisted preference over the drawer's
  // optimistic toggle value.
  const albumsFeaturedWritePending = useAlbumsFeaturedWritePending();
  const [albumSubmitting, setAlbumSubmitting] = useState(false);
  const catalogSeq = useRef(0);
  const pendingCacheWrite = useRef<number | null>(null);
  // 'ready' only after photo_list_albums succeeds: an empty list from a failed soft load
  // must not be presented as "no saved albums".
  const [albumsLoadState, setAlbumsLoadState] = useState<'unknown' | 'ready' | 'failed'>('unknown');
  // Render-mirrored load state for async mutation settles (their closures
  // would otherwise judge by the render that started the mutation).
  const albumsLoadStateRef = useRef(albumsLoadState);
  albumsLoadStateRef.current = albumsLoadState;
  const [albumsRetry, setAlbumsRetry] = useState(0);
  // Sequenced against add/toggle/remove below: a load that started before a mutation
  // must not publish over it (the mutation bumps this sequence, discarding the load).
  const albumsSeq = useRef(0);
  // Albums removed while a load is in flight: the load's snapshot may still contain
  // them, and the merge below must not resurrect a slug removed during the flight.
  const tombstonedAlbumsRef = useRef<Set<string>>(new Set());
  // Whether a photo_list_albums load is currently in flight (and would be
  // discarded by a mutation's seq bump): a failed mutation must still take
  // the load state out of 'unknown', or the view shows "Loading…" forever.
  const albumsLoadInFlightRef = useRef(false);
  useEffect(() => {
    let alive = true;
    const seq = ++albumsSeq.current;
    albumsLoadInFlightRef.current = true;
    // Preserve tombstones across a reload while mutations are pending: a
    // snapshot read before a pending remove lands still contains the
    // removed slug, and resetting here would resurrect it in the merge.
    if (pendingActionsRef.current === 0) tombstonedAlbumsRef.current = new Set();
    // Promise-normalize the invoke: a synchronous throw (bridge down) must
    // land in the catch below (failed + Retry, in-flight cleared) instead
    // of escaping the effect and stranding the load state on 'unknown'.
    let albumsPromise: Promise<SavedAlbum[]>;
    try { albumsPromise = Promise.resolve(invoke<SavedAlbum[]>('photo_list_albums')); }
    catch (err) { albumsPromise = Promise.reject(err); }
    albumsPromise
      .then((list) => {
        if (!alive || seq !== albumsSeq.current) return;
        albumsLoadInFlightRef.current = false;
        // A non-array response is a FAILED load, not an empty list:
        // soft-fail to the Retry banner instead of marking 'ready'
        // (which would present "No saved albums yet" over a load that
        // never actually landed).
        const listIsArray = ((): boolean => { try { return Array.isArray(list); } catch { return false; } })();
        if (!listIsArray) { setAlbumsLoadState('failed'); return; }
        // Functional merge: entries already in the store win (they may be newer than
        // this snapshot); only albums the store doesn't have yet (and that were not
        // removed during this flight) are added from it.
        useAppStore.setState((state) => {
          // Canonicalize BOTH sides (store rows, snapshot rows and the
          // tombstone set): a removed album stored as e.g. "Nature" must
          // still match a snapshot slug "nature" (and vice versa), or the
          // merge resurrects/duplicates it.
          // Per-entry GUARDED slug reads (store rows AND snapshot rows): a
          // hostile row (throwing albumSlug getter, null/foreign entry,
          // non-string slug) is SKIPPED for the key sets instead of throwing
          // the whole setState — one poisoned row must not fail the load
          // (ready + Retry semantics) or resurrect via a thrown merge.
          const existing: unknown[] = ((): unknown[] => {
            try { return Array.isArray(state.savedAlbums) ? state.savedAlbums : []; } catch { return []; }
          })();
          const guardedSlugKeyOf = (row: unknown): string | null => {
            try {
              if (!row || typeof row !== 'object') return null;
              const slug: unknown = (row as { albumSlug?: unknown }).albumSlug;
              if (typeof slug !== 'string') return null;
              return canonicalAlbumSlugKey(slug);
            } catch { return null; }
          };
          const have = new Set<string>();
          for (const row of existing) {
            const key = guardedSlugKeyOf(row);
            if (key !== null) have.add(key);
          }
          const tombstoned = new Set<string>();
          try {
            for (const slug of tombstonedAlbumsRef.current) {
              try { tombstoned.add(canonicalAlbumSlugKey(slug)); } catch { /* skip hostile tombstone */ }
            }
          } catch { /* tombstone set unreadable: no exclusions */ }
          // Merge result in BACKEND order (addedAt, slug code-unit): newly
          // appended albums must slot into place and existing entries
          // reorder accordingly, not sit after them until the next reload.
          // Add each accepted canonical key to `have` as it is accepted, so
          // canonically-equal snapshot rows (same slug, different spelling)
          // dedupe against each other, not only against the store rows.
          const accepted: SavedAlbum[] = [];
          const snapshotRows: unknown[] = Array.isArray(list) ? (list as unknown[]) : [];
          for (const a of snapshotRows) {
            const key = guardedSlugKeyOf(a);
            if (key === null || have.has(key) || tombstoned.has(key)) continue;
            // Snapshot COPY via completeSavedAlbum (never the live row,
            // whose getters could throw/change on a later read); an
            // incomplete row is skipped per entry.
            const valid = completeSavedAlbum(a);
            if (!valid) continue;
            have.add(key);
            accepted.push(valid);
          }
          const merged = [...(existing as SavedAlbum[]), ...accepted];
          // Guarded sort: a hostile row already in the store (kept verbatim)
          // can make the comparator throw — keep the merged order instead
          // of poisoning the load after the merge already landed.
          try { merged.sort(compareSavedAlbums); } catch { /* keep merged order */ }
          return { savedAlbums: merged };
        });
        setAlbumsLoadState('ready');
      })
      .catch(() => {
        if (!alive || seq !== albumsSeq.current) return;
        albumsLoadInFlightRef.current = false;
        setAlbumsLoadState('failed');
      });
    return () => { alive = false; };
  }, [albumsRetry]);

  // Unknown/legacy enum values fall back to a choice that exists, so pickers never look empty.
  // While photoStatus is still null the mode is UNKNOWN: use a loading
  // sentinel (SourceDetails parity) that matches no option, so no segment
  // poses as selected ('all') before the status lands.
  const mode: FilterMode = photoStatus === null
    ? '__loading_photo_status__' as FilterMode
    : PHOTO_POOL_OPTIONS.some(([key]) => key === photoStatusScalars.filterMode) ? photoStatusScalars.filterMode as FilterMode : 'all';
  // Finite-guarded scalars: a non-number/NaN/Infinity/throwing rotation or
  // downloads value reads as the default instead of minting a bogus picker
  // option (`NaNs`) or comparison; finite values clamp at 0.
  const rotationSeconds = ((): number => {
    try {
      const raw: unknown = settings?.rotationIntervalSeconds;
      return typeof raw === 'number' && Number.isFinite(raw) ? Math.max(0, raw) : 1800;
    } catch { return 1800; }
  })();
  const rotationOptions = PHOTO_ROTATION_INTERVALS.some((r) => r.seconds === rotationSeconds)
    ? PHOTO_ROTATION_INTERVALS.map((r) => [r.seconds, r.label] as const)
    : [...PHOTO_ROTATION_INTERVALS.map((r) => [r.seconds, r.label] as const), [rotationSeconds, `${rotationSeconds}s`] as const];
  // hasOwn, not truthiness: a prototype key ('toString', 'constructor', …)
  // stored as defaultFitMode would otherwise pass the label lookup and pose
  // as a known fit mode in the picker.
  const fitMode = settingsScalars.defaultFitMode && Object.hasOwn(FIT_MODE_LABEL, settingsScalars.defaultFitMode) ? settingsScalars.defaultFitMode as FitMode : 'fill';
  const downloadsPerDay = ((): number => {
    try {
      const raw: unknown = settings?.photoDownloadsPerDay;
      return typeof raw === 'number' && Number.isFinite(raw) ? Math.max(0, raw) : DEFAULT_PHOTO_DOWNLOADS_PER_DAY;
    } catch { return DEFAULT_PHOTO_DOWNLOADS_PER_DAY; }
  })();
  const downloadsOptions = DOWNLOADS_PER_DAY.some(([value]) => value === downloadsPerDay)
    ? DOWNLOADS_PER_DAY
    : [...DOWNLOADS_PER_DAY, [downloadsPerDay, downloadsPerDay === 0 ? 'Unlimited' : `${downloadsPerDay} a day`] as const];
  const featuredOnly = photoStatusScalars.featuredOnly;
  const persistedFeaturedOnly = persistedAlbumsFeaturedOnly(photoStatus);
  // Sync only while already in albums mode: entering albums from All/Featured must not
  // overwrite the remembered preference with that mode's derived flag.
  const prevModeRef = useRef(mode);
  const seenStatusRef = useRef(false);
  useEffect(() => {
    if (albumsFeaturedOnlyFlightRef.current > 0) {
      prevModeRef.current = mode;
      return;
    }
    if (persistedFeaturedOnly !== null) {
      // The persisted field wins over the mirror in every mode: seed from
      // it and reconcile the mirror to it when the status arrives.
      rememberAlbumsFeaturedOnly(persistedFeaturedOnly);
      seenStatusRef.current = true;
      setAlbumsFeaturedOnly(persistedFeaturedOnly);
    } else if (mode === 'albums') {
      // In albums mode the derived flag is the persisted preference: remember it.
      if (photoStatus) rememberAlbumsFeaturedOnly(featuredOnly);
      // Status arriving after mount (mode was the 'all' fallback until then): seed
      // the remembered preference from it when we first land in albums mode.
      if (photoStatus && !seenStatusRef.current) {
        seenStatusRef.current = true;
        setAlbumsFeaturedOnly(featuredOnly);
      }
      if (prevModeRef.current === 'albums') setAlbumsFeaturedOnly(featuredOnly);
    } else if (photoStatus) {
      // Outside albums mode only a mode-independent stored preference may seed.
      const stored = storedAlbumsFeaturedOnly();
      if (stored !== null) setAlbumsFeaturedOnly(stored);
    }
    prevModeRef.current = mode;
  }, [mode, featuredOnly, photoStatus, persistedFeaturedOnly]);
  // Finite-guarded cache scalars: NaN/Infinity/non-number/throwing reads
  // fall through the chain to the defaults instead of poisoning the
  // effective-limit clamp (NaN slider/percent) or the cached figure.
  const maxCache = ((): number => {
    try {
      const raw: unknown = (photoStatus as { maxCacheBytes?: unknown } | null)?.maxCacheBytes;
      if (typeof raw === 'number' && Number.isFinite(raw)) return raw;
    } catch { /* fall through to settings */ }
    try {
      const raw: unknown = (settings as { maxPhotoCacheBytes?: unknown } | null)?.maxPhotoCacheBytes;
      if (typeof raw === 'number' && Number.isFinite(raw)) return raw;
    } catch { /* fall through to default */ }
    return 250 * MB;
  })();
  const cached = ((): number => {
    try {
      const raw: unknown = (photoStatus as { cachedBytes?: unknown } | null)?.cachedBytes;
      return typeof raw === 'number' && Number.isFinite(raw) && raw > 0 ? raw : 0;
    } catch { return 0; }
  })();
  // Storage is only presentable once BOTH settings and photo status have
  // loaded: before that, the fallbacks above pose a fictitious 250 MB
  // limit with 0 cached (and Clear would confirm "Clear 0 MB").
  const storageLoading = settings === null || photoStatus === null;
  // Guarded main-monitor derivation: a non-array monitors list reads as no
  // monitor (never a throw in render); the match and the fallback both use
  // per-entry guarded ids/objects (null/foreign/throwing entries skipped),
  // and activeMonitorId is the captured guarded string snapshot.
  const activeMonitor = ((): MonitorInfo | undefined => {
    try {
      if (!Array.isArray(monitors)) return undefined;
      let firstUsable: MonitorInfo | undefined;
      for (const m of monitors) {
        try {
          if (!m || typeof m !== 'object') continue;
          if (firstUsable === undefined) firstUsable = m as MonitorInfo;
          const id = guardedMonitorIdOf(m);
          if (id !== null && id === selectedMonitorId) return m as MonitorInfo;
        } catch { continue; }
      }
      return firstUsable;
    } catch { return undefined; }
  })();
  const activeMonitorId = guardedMonitorIdOf(activeMonitor) ?? undefined;
  // String-guarded display name for the heading below: a non-string or
  // throwing `name` falls back to a generic label instead of rendering
  // as a React child.
  const activeMonitorName = guardedMonitorName(activeMonitor) || 'This display';
  // Own-entry reads only: a monitor id like '__proto__'/'constructor'/
  // 'toString' must not resolve through Object.prototype to a non-photo
  // inherited member.
  const ownCurrentPhotoFor = (monitorId: string): PhotoItem | null => {
    // Object-map + non-empty-id + whole-body guards (MonitorsView
    // `ownPhotoFor` parity): a throwing photoStatus/map/monitorId read, a
    // non-object/array map, or an empty/non-string id reads as no direct
    // entry instead of throwing render or resolving a prototype member.
    try {
      const byMonitor: unknown = photoStatus?.currentPhotoByMonitor;
      if (!byMonitor || typeof byMonitor !== 'object' || Array.isArray(byMonitor)) return null;
      if (typeof monitorId !== 'string' || !monitorId) return null;
      if (!Object.hasOwn(byMonitor as Record<string, unknown>, monitorId)) return null;
      const entry: unknown = (byMonitor as Record<string, unknown>)[monitorId];
      // FULL completeness (completePhotoEntry parity): a usable string id +
      // filePath + albumSlug AND every other consumed field touchable
      // without throwing (featured/downloadedAt/isFavorite/dims/bytes/
      // albumUrl) — an incomplete/hostile entry reads as no direct entry
      // instead of throwing a later tile/action render.
      return completePhotoEntry(entry);
    } catch { return null; }
  };
  const directCurrentPhoto =
    (activeMonitorId ? ownCurrentPhotoFor(activeMonitorId) : null) ?? null;
  // Span routing: a photo/playlist applied via a secondary carrier lands its
  // runtime on the span source, but its photoStatus assignment stays keyed by
  // that carrier — selecting the span source then misses the on-screen photo
  // with a selected-monitor-only lookup. Fall back across span partners via
  // the same routed resolution MonitorsView uses: exact-source partners
  // first (resolved photo or direct entry, newest shown wins), then, in span
  // mode, any non-pinned partner carrying a photo.
  const currentPhoto: PhotoItem | null = (() => {
    if (!activeMonitor || !photoStatus) return directCurrentPhoto;
    const latestPhoto = (photos: Array<PhotoItem | null>): PhotoItem | null => {
      let best: PhotoItem | null = null;
      let bestTime = -Infinity;
      for (const photo of photos) {
        if (!photo) continue;
        // Per-photo guarded timestamp: a throwing getter, a non-number, or
        // a non-finite value (NaN/Infinity) reads as -Infinity — still a
        // candidate (it wins when every candidate is undated, latest in
        // list order) instead of poisoning the comparison with NaN or
        // posing as newest-forever with Infinity.
        let time = -Infinity;
        try {
          const raw: unknown = (photo as { lastShownAt?: unknown }).lastShownAt;
          time = typeof raw === 'number' && Number.isFinite(raw) ? raw : -Infinity;
        } catch { time = -Infinity; }
        if (time >= bestTime) { best = photo; bestTime = time; }
      }
      return best;
    };
    const isPhotoSource = (m: MonitorInfo) => {
      const kind = guardedSourceKindOf(m);
      return kind === 'playlist' || kind === 'photo_api';
    };
    // Drawn-item gate, mirroring the generic span fallback below: a display
    // whose drawn item is a workshop item (a workshop source, or a playlist
    // currently showing a workshop item) is not showing a photo, whatever
    // stale photoStatus entry it still carries.
    const drawnIsNonPhoto = (m: MonitorInfo): boolean => {
      const item = currentWallpaperForMonitor(m, wallpapers, photoStatus).wallpaper;
      if (!item) return false;
      let itemType: unknown;
      try { itemType = (item as { type?: unknown }).type; } catch { itemType = undefined; }
      if (canonicalMonitorWallpaperType(itemType) !== 'photo') return true;
      // A static-photo library item (workshop/local) drawn by a playlist is
      // still library content on screen, not a photo_api draw: its 'photo'
      // type must not let a retained API assignment pose as current (Hide
      // would blacklist that stale photo). Only a bare photo item with no
      // library identity passes. Item identity fields and the source kind
      // are each read guarded once (a throwing/non-string read degrades
      // that one signal instead of throwing the gate).
      let itemWorkshopId: unknown;
      try { itemWorkshopId = (item as { workshopId?: unknown }).workshopId; } catch { itemWorkshopId = undefined; }
      let itemWallpaperId: unknown;
      try { itemWallpaperId = (item as { wallpaperId?: unknown }).wallpaperId; } catch { itemWallpaperId = undefined; }
      return !!itemWorkshopId
        || (typeof itemWallpaperId === 'string' && (itemWallpaperId.startsWith('workshop:') || itemWallpaperId.startsWith('local:')))
        || guardedSourceKindOf(m) === 'workshop';
    };
    // Span source from routed evidence, not bare primary: the backend's
    // span source is the geometry-origin monitor, which need not be the
    // primary — and while it is span-eligible it reports its drawn source
    // on every spanned display, so the routed group identifies it.
    const inSpanMode = settingsScalars.inSpanMode;
    // The routed span source is kept DISTINCT from its fallback: a null
    // routed source means no display is known to draw a span, so it must
    // never make this display's own runtime read as 'spanning' (the old
    // `?? activeMonitor` fallback made every secondary the span source).
    const routedSpanSource = spanSourceMonitor(monitors, wallpapers, photoStatus, inSpanMode);
    const spanSource = routedSpanSource ?? activeMonitor;
    const activeIsSpanSource = routedSpanSource !== null && activeMonitorId !== undefined && guardedMonitorIdOf(routedSpanSource) === activeMonitorId;
    // Span-eligibility gate (useHere / MonitorsView landed checks): only an
    // ELIGIBLE span source is what a secondary draws. When the primary is
    // not span-eligible (video/web/application/none, or a playlist drawing
    // such an item — it cannot be drawn spanned), a secondary keeps its
    // own runtime, so drawn-source resolution must fall back to the
    // secondary itself and its OWN entry
    // is authoritative — treating it as drawing the primary hid its photo
    // behind the primary's gates and routed fallbacks.
    const secondaryDrawsSpan = routedSpanSource !== null && inSpanMode && !activeIsSpanSource
      && isSpanEligibleMonitor(spanSource, monitors, wallpapers, photoStatus);
    // This display draws the span picture only when a routed span source
    // exists AND it equals the DRAWN monitor (the eligible span source
    // for a spanned secondary, this display itself otherwise): a null
    // routed source, or an ineligible source this display does not draw,
    // is never 'spanning' — the display keeps its own runtime.
    const drawnMonitor = secondaryDrawsSpan ? spanSource : activeMonitor;
    const drawingSpan = inSpanMode && routedSpanSource !== null && guardedMonitorIdOf(routedSpanSource) !== null && guardedMonitorIdOf(routedSpanSource) === guardedMonitorIdOf(drawnMonitor);
    // For a spanned secondary the DRAWN source is the span source, so the
    // same source-kind + drawn-item gates the generic fallback applies to
    // the span source (:649) and to this display (:657) must also gate the
    // direct and exact-source branches — otherwise a stale carrier entry
    // is presented as current (and Hide blacklists it) after the drawn
    // source switched to workshop/none/a workshop-showing playlist. For
    // the span source itself (or in independent mode) the drawn source is
    // this display, so only its own drawn item gates.
    const drawnGateBlocks = secondaryDrawsSpan
      ? !isPhotoSource(spanSource) || drawnIsNonPhoto(spanSource) || drawnIsNonPhoto(activeMonitor)
      : drawnIsNonPhoto(activeMonitor);
    // A partner's direct photoStatus entry is a routed entry only when that
    // partner's own source is a photo/playlist source AND that partner is
    // not drawing a workshop item: a workshop/none partner's direct entry
    // (or a playlist partner currently showing a workshop item) is the
    // stale leftover of a source it has since switched away from, and
    // surfacing it would present another display's old photo as this
    // display's current one (Hide would blacklist it).
    // hasOwn-guarded resolved photo: `currentWallpaperForMonitor` indexes
    // `currentPhotoByMonitor` directly, so a monitor id that collides with
    // an Object.prototype member ('__proto__', 'toString', …) would resolve
    // to an inherited non-photo. Accept its photo only when the OWN entry
    // for that monitor exists (via ownCurrentPhotoFor, the hasOwn helper).
    const guardedResolvedPhotoFor = (m: MonitorInfo): PhotoItem | null => {
      const resolved = currentWallpaperForMonitor(m, wallpapers, photoStatus).photo ?? null;
      if (!resolved) return null;
      if (!ownCurrentPhotoFor(guardedMonitorIdOf(m) ?? '')) return null;
      // Plain COPY, never the live resolved row: later consumers (tile
      // badges/meta, Hide/Favorite actions) re-read its fields, and a
      // throwing/changing getter on the live object must not escape those
      // reads. The completeness snapshot is the copy when the row is
      // complete; an incomplete-but-identified row still snapshots
      // per-field guarded (each field read once, type-coerced) so a usable
      // string id survives with safe defaults instead of the live row.
      const plain = completePhotoEntry(resolved);
      if (plain) return plain;
      try {
        const record = resolved as unknown as Record<string, unknown>;
        const read = (field: string): unknown => { try { return record[field]; } catch { return undefined; } };
        const pid: unknown = read('id');
        if (typeof pid !== 'string' || !pid) return null;
        const strField = (field: string): string => { const v: unknown = read(field); return typeof v === 'string' ? v : ''; };
        const numOrNull = (field: string): number | null => { const v: unknown = read(field); return typeof v === 'number' && Number.isFinite(v) ? v : null; };
        const numOrZero = (field: string): number => { const v: unknown = read(field); return typeof v === 'number' && Number.isFinite(v) ? v : 0; };
        return {
          id: pid,
          filePath: strField('filePath'),
          albumSlug: strField('albumSlug'),
          albumUrl: strField('albumUrl'),
          width: numOrNull('width'),
          height: numOrNull('height'),
          bytes: numOrZero('bytes'),
          featured: read('featured') === true,
          isFavorite: read('isFavorite') === true,
          downloadedAt: numOrZero('downloadedAt'),
          lastShownAt: numOrNull('lastShownAt'),
        };
      } catch { return null; }
    };
    const partnerPhotos = (partners: MonitorInfo[]): Array<PhotoItem | null> => partners.flatMap((partner) => [
      guardedResolvedPhotoFor(partner),
      isPhotoSource(partner) && !drawnIsNonPhoto(partner) ? ownCurrentPhotoFor(guardedMonitorIdOf(partner) ?? '') : null,
    ]);
    // Guarded others derivation: a non-array list reads as no partners;
    // entries without a usable guarded id are skipped (they can never be
    // routed partners), the rest compare by captured guarded ids.
    const others = (Array.isArray(monitors) ? monitors : []).filter((m) => {
      const id = guardedMonitorIdOf(m);
      return id !== null && id !== activeMonitorId;
    });
    // Direct branch, under the same gates: the entry keyed by THIS display
    // counts only when this display's own source is a photo/playlist
    // source (or, for a spanned secondary drawn from the span source, that
    // drawn source is) and neither drawn item is a workshop item. A gated
    // direct entry falls through to the routed fallbacks below (which can
    // still surface the span source's genuine routed photo) instead of
    // being presented unconditionally.
    const directSourceOk = isPhotoSource(activeMonitor)
      || (secondaryDrawsSpan && isPhotoSource(spanSource));
    if (directCurrentPhoto && directSourceOk && !drawnGateBlocks) {
      // Span latest-wins BEFORE the direct return: a routed apply assigns
      // only its carrier, so another exact-source display's carrier
      // assignment is the photo actually on the span source — this
      // display's direct entry may be a superseded assignment (presenting
      // it would make Hide blacklist an off-screen photo). When an
      // exact-source group is present, the latest shown across the whole
      // group is authoritative: this entry included, partners after it so
      // a tie goes to the carrier. The group is keyed to the DRAWN span
      // source (the source monitor), not this display's own retained
      // source: a secondary retaining an older source still draws the
      // span source, so its direct entry is stale next to the span
      // source's routed entry — keying the group (and its gate) to the
      // secondary's own source found no exact partners and presented
      // that stale entry as current.
      const drawnSource = secondaryDrawsSpan ? spanSource : activeMonitor;
      const drawnSourceKey = guardedSourceKeyOf(drawnSource);
      if (drawingSpan && isPhotoSource(drawnSource) && drawnSourceKey) {
        const exact = others.filter((m) => guardedSourceKeyOf(m) === drawnSourceKey);
        if (exact.length > 0) {
          return latestPhoto([directCurrentPhoto, ...partnerPhotos(exact)]) ?? directCurrentPhoto;
        }
      }
      return directCurrentPhoto;
    }
    // Exact-source routing only applies in span mode: in independent mode a
    // same-source partner's photo is that partner's own picture, not this
    // display's, however identical the source. The drawn gates apply here
    // too, for the same stale-carrier reason as the direct branch.
    if (drawingSpan && !drawnGateBlocks) {
      // Keyed to the drawn span source like the direct branch above: a
      // spanned secondary's routed entry belongs to the span source's
      // exact-source group, not to its own retained source. An ineligible
      // primary means no span drawing, so no exact routing at all — the
      // secondary's own entry (handled above) is authoritative.
      const drawnSource = secondaryDrawsSpan ? spanSource : activeMonitor;
      const drawnSourceKey = guardedSourceKeyOf(drawnSource);
      if (isPhotoSource(drawnSource) && drawnSourceKey) {
        const exact = others.filter((m) => guardedSourceKeyOf(m) === drawnSourceKey);
        const routed = latestPhoto(partnerPhotos(exact));
        if (routed) return routed;
      }
    }
    if (!settingsScalars.inSpanMode) return null;
    // Not drawing the span (ineligible primary): the primary's routed
    // photo is another display's picture, never this one's.
    if (!drawingSpan) return null;
    // Generic span fallback: this display is drawn from the span source
    // (the primary), so only fall back when the drawn source itself is a
    // photo/playlist-photo routed entry for that source monitor. A null/
    // photo item type alone proves nothing — a workshop/none source also
    // yields one — and a secondary's stale direct entry must not be
    // presented as current after the source switched away from photos.
    if (drawnIsNonPhoto(spanSource)) return null;
    const spanSourceKey = guardedSourceKeyOf(spanSource);
    const spanRoutedPhoto = latestPhoto([
      guardedResolvedPhotoFor(spanSource),
      isPhotoSource(spanSource) ? ownCurrentPhotoFor(guardedMonitorIdOf(spanSource) ?? '') : null,
      ...partnerPhotos(others.filter((m) => guardedMonitorIdOf(m) !== guardedMonitorIdOf(spanSource) && !!spanSourceKey && guardedSourceKeyOf(m) === spanSourceKey)),
    ]);
    if (!spanRoutedPhoto) return null;
    if (drawnIsNonPhoto(activeMonitor)) return null;
    // Return ONLY the span source's routed candidates (exact-source
    // partners + the span source itself — the pool spanRoutedPhoto was
    // built from): re-running latest-wins over ALL partners let a
    // non-exact partner's stale-but-newest entry outrank the photo the
    // span source is actually showing.
    return spanRoutedPhoto;
  })();
  // Sanitized snapshots: a non-array unusedQueue/favoritePhotos (or a
  // throwing list getter) reads as [], and each entry must be complete
  // (see completePhotoEntry) before the orientation filter / tiles see
  // it — a hostile list or entry can neither throw or wedge the filter
  // nor feed a non-string id/filePath/albumSlug into a tile.
  const queue = ((): PhotoItem[] => {
    let statusForQueue: PhotoStatus | null = null;
    try {
      const rawQueue: unknown = (photoStatus as { unusedQueue?: unknown } | null | undefined)?.unusedQueue;
      statusForQueue = { unusedQueue: sanitizedPhotoList(rawQueue) } as PhotoStatus;
    } catch { statusForQueue = null; }
    try {
      return offlinePhotosForDisplay(statusForQueue, activeMonitor, settingsScalars.skipMismatchedOrientation);
    } catch { return sanitizedPhotoList(statusForQueue?.unusedQueue); }
  })();
  const favorites = ((): PhotoItem[] => {
    try {
      const rawFavorites: unknown = (photoStatus as { favoritePhotos?: unknown } | null | undefined)?.favoritePhotos;
      return sanitizedPhotoList(rawFavorites);
    } catch { return []; }
  })();

  // Gate-refusal settle-key clear, conditioned (never blind): only when
  // this initiation was the SOLE pending action and no settle transition
  // is already owed (settlePendingRef false — no refill/shared-claim/other
  // rendered pending) does the same-tick increment/decrement batch away
  // with no settle effect to consume the record, so the record this
  // initiation just made is cleared here. When a settle IS owed, the
  // record belongs to that pending settle and must survive this refusal.
  const clearSettleFocusKeyOnGateRefusal = (wasSolePending: boolean) => {
    try {
      if (wasSolePending && !settlePendingRef.current) settleFocusKeyRef.current = null;
    } catch { /* guarded */ }
  };
  const runPhotoAction = async (action: () => Promise<void>, done?: string): Promise<boolean> => {
    const wasSolePending = pendingActionsRef.current === 0;
    pendingActionsRef.current += 1;
    setPendingActions((n) => n + 1);
    try {
      // Backup-restore gate for ALL photo mutations (filter, albums,
      // favorites, cache/history writes, applies): a restore replaces
      // settings/albums wholesale, so a mutation landing mid-restore would
      // be silently overwritten (and a remove would falsely toast Removed
      // when the restore re-inserts the album). Throwing here routes the
      // reason through this action's error toast, like saveSettings.
      if (isBackupImporting()) {
        clearSettleFocusKeyOnGateRefusal(wasSolePending);
        throw new Error('A backup is being restored — wait for it to finish before changing photos');
      }
      await action();
      if (done) toast.success(done);
      return true;
    } catch (error) {
      toast.error(error);
      return false;
    } finally {
      pendingActionsRef.current = Math.max(0, pendingActionsRef.current - 1);
      setPendingActions((n) => n - 1);
    }
  };

  // Next/Show-next through the shared per-monitor claim (see
  // tryBeginPlaybackNext), keyed by the DRAWN monitor at click time like
  // PlaybackBar: a claim already held for the drawn display refuses the
  // click instead of double-advancing with another surface's Next. The
  // claim is HELD until the drawn item's identity actually changes (the
  // store subscription below, PlaybackBar's snapshot clearance), NOT until
  // the rotate invoke settles — a fast ack would re-enable Next before the
  // next photo lands and invite a double-advance. An 8s failsafe releases
  // it so a hung rotate (or a rotate that never changes the item) cannot
  // wedge it for the session.
  type SharedNextClaim = { monitorId: string; token: number; snap: DrawnRoutingSnapshot; timer: number | null };
  const sharedNextClaimsRef = useRef(new Map<string, SharedNextClaim>());
  const releaseSharedNextClaim = (claimMonitorId: string, token?: number) => {
    const held = sharedNextClaimsRef.current.get(claimMonitorId);
    if (!held) return;
    if (token !== undefined && held.token !== token) return;
    sharedNextClaimsRef.current.delete(claimMonitorId);
    if (held.timer) window.clearTimeout(held.timer);
    endPlaybackNext(claimMonitorId, held.token);
  };
  useEffect(() => useAppStore.subscribe((state) => {
    for (const claim of [...sharedNextClaimsRef.current.values()]) {
      try {
        if (!Array.isArray(state.monitors)) continue;
        const drawnId = claim.snap.drawnMonitorId;
        if (drawnId) {
          let drawnPresent = false;
          try { drawnPresent = state.monitors.some((x) => { try { return !!x && x.monitorId === drawnId; } catch { return false; } }); }
          catch { continue; }
          // Conclusively gone = disconnected (PlaybackBar parity): release
          // now instead of stranding the claim until the failsafe.
          if (!drawnPresent) { releaseSharedNextClaim(claim.monitorId, claim.token); continue; }
        }
        // Captured-routing identity only: the drawn entry captured at click
        // time, never recomputed routing — a flip cannot falsely clear.
        if (capturedDrawnItemId(state, claim.snap) !== claim.snap.itemId) {
          releaseSharedNextClaim(claim.monitorId, claim.token);
        }
      } catch { /* unreadable state: keep the claim held until a readable one / failsafe */ }
    }
  }), []);
  useEffect(() => () => {
    for (const claim of [...sharedNextClaimsRef.current.values()]) {
      if (claim.timer) window.clearTimeout(claim.timer);
      endPlaybackNext(claim.monitorId, claim.token);
    }
    sharedNextClaimsRef.current.clear();
  }, []);
  const clearSharedNextCallerSettleKey = () => {
    if (settleFocusKeyRef.current === 'next-photo' || settleFocusKeyRef.current === 'show-next-photo') {
      settleFocusKeyRef.current = null;
    }
  };
  const runSharedNextPhoto = (clickedMonitorId: string | undefined) => {
    if (!clickedMonitorId) { clearSharedNextCallerSettleKey(); return; }
    // Backup-import gate BEFORE acquiring the shared Next claim: a claim
    // taken here and then refused by runPhotoAction's gate would stay
    // held until the drawn item changes (never — nothing rotated) or the
    // 8s failsafe, wedging Next for every surface. Refuse up front,
    // clearing only this caller's next/show-next settle record.
    const importingNow = ((): boolean => { try { return isBackupImporting(); } catch { return false; } })();
    if (importingNow) {
      clearSharedNextCallerSettleKey();
      toast.error(new Error('A backup is being restored — wait for it to finish before changing photos'));
      return;
    }
    let routingSnap: DrawnRoutingSnapshot;
    try {
      routingSnap = drawnRoutingSnapshotForMonitor(useAppStore.getState(), clickedMonitorId);
    } catch {
      routingSnap = { drawnMonitorId: clickedMonitorId, drawsSpan: false, routingEpoch: `${clickedMonitorId}:?`, itemId: null };
    }
    // Claim key via the SAME drawnPlaybackFor eligibility resolution the
    // pending gate uses (shared helper above), not the routing snapshot's
    // own recount: where the snapshot counts a routed group without the
    // span-eligibility gate, an ineligible span source split the claim key
    // from the gate key (double-advance, or a Next never disabled by the
    // other surface's claim). Align the clearance snapshot to that same
    // drawn entry so its captured-drawn identity tracks the claimed entry.
    const drawnInfo = drawnPlaybackNextInfoFor(clickedMonitorId);
    if (drawnInfo) {
      routingSnap = {
        drawnMonitorId: drawnInfo.monitorId,
        drawsSpan: drawnInfo.drawsSpan,
        routingEpoch: `${drawnInfo.monitorId}:?`,
        itemId: drawnInfo.itemId,
      };
    }
    const claimMonitorId = routingSnap.drawnMonitorId ?? clickedMonitorId;
    const claim = tryBeginPlaybackNext(claimMonitorId);
    if (claim === null) { clearSharedNextCallerSettleKey(); return; }
    const held: SharedNextClaim = { monitorId: claimMonitorId, token: claim, snap: routingSnap, timer: null };
    sharedNextClaimsRef.current.set(claimMonitorId, held);
    held.timer = window.setTimeout(() => releaseSharedNextClaim(claimMonitorId, claim), 8000);
    void runPhotoAction(() => rotateNextPhoto(clickedMonitorId)).then((ok) => {
      // Belt-and-braces for a gate refusal racing the pre-check above
      // (an import claimed between the check and the action): release
      // the claim immediately instead of holding it to the failsafe.
      if (ok) return;
      let importing = false;
      try { importing = isBackupImporting(); } catch { importing = false; }
      if (importing) releaseSharedNextClaim(claimMonitorId, claim);
    });
  };

  // Settings writes go through the same backup-import gate as SettingsView:
  // a backup restore replaces settings wholesale, so a change made mid-import
  // must reject (runPhotoAction toasts the reason) instead of reporting
  // "Saved" and then being overwritten by the restore. Also bumps the shared
  // saving counter around the write, like SettingsView, so a tab switch
  // mid-save keeps controls gated on return.
  const saveSettings = async (patch: Partial<AppSettings>): Promise<void> => {
    if (isBackupImporting()) {
      throw new Error('A backup is being restored — wait for it to finish before changing settings');
    }
    bumpSavingCount(1);
    try {
      await updateSettings(patch);
    } finally {
      bumpSavingCount(-1);
    }
  };

  // Album-mutation success settle: only mark the load 'ready' when it was
  // neither discarded by this mutation's seq bump nor already failed — a
  // success over a discarded/failed load would present a possibly-incomplete
  // list as confirmed. Instead, reload a fresh snapshot (the load effect
  // merges it over the store, store entries winning) so ready is earned by
  // an actual landed snapshot rather than asserted over a discarded one.
  const settleAlbumsAfterMutation = (loadDiscarded: boolean) => {
    albumsLoadInFlightRef.current = false;
    if (loadDiscarded || albumsLoadStateRef.current === 'failed') {
      setAlbumsLoadState('failed');
      setAlbumsRetry((n) => n + 1);
    } else {
      setAlbumsLoadState('ready');
    }
  };

  // Cache-limit writes go through the SAME pending counter as every other
  // photo action: without it, a long eviction write left Get-new/clear/
  // album controls ungated, and a further slider drag started a second,
  // uncounted concurrent write.
  const writeCacheLimit = async (value: number): Promise<void> => {
    const wasSolePending = pendingActionsRef.current === 0;
    pendingActionsRef.current += 1;
    setPendingActions((n) => n + 1);
    try {
      if (isBackupImporting()) {
        // Same conditioned gate-refusal clear as runPhotoAction (never blind).
        clearSettleFocusKeyOnGateRefusal(wasSolePending);
        throw new Error('A backup is being restored — wait for it to finish before changing photos');
      }
      await setCacheLimit(value);
    } catch (error) {
      toast.error(error, 'Could not change the storage limit');
    } finally {
      pendingActionsRef.current = Math.max(0, pendingActionsRef.current - 1);
      setPendingActions((n) => n - 1);
      // A newer drag position may be waiting: only clear the draft this write sent.
      setCacheDraft((draft) => (draft === value ? null : draft));
    }
  };

  // Debounce cache-limit slider commits so we don't spam the backend while dragging.
  useEffect(() => {
    if (cacheDraft === null) return;
    const value = cacheDraft;
    pendingCacheWrite.current = value;
    const t = window.setTimeout(() => {
      // Read isRefilling BEFORE clearing the pending write: if the live
      // read throws, RESTORE the pending write (so the unmount flush can
      // still save the drag) and abort this debounce tick instead of
      // silently losing the drag with the cleared pending slot.
      let refillingNow: boolean;
      try {
        refillingNow = guardedBooleanField(useAppStore.getState().photoStatus, 'isRefilling');
      } catch {
        pendingCacheWrite.current = value;
        return;
      }
      pendingCacheWrite.current = null;
      // A refill (or another photo action) may have started during the
      // debounce window: the budget for that refill was already captured, so
      // a write landing now would be ignored by it — drop the draft instead
      // of issuing a write that looks saved but misses the in-flight refill.
      // Dropping snaps the slider back, so say so like clear-cache/remove
      // do instead of discarding the drag silently.
      if (refillingNow || pendingActionsRef.current > 0) {
        setCacheDraft((draft) => (draft === value ? null : draft));
        toast.info(refillingNow
          ? 'Photos are downloading right now — your storage limit change was not saved. Try changing the storage limit again in a moment.'
          : 'Another photo change is in progress — your storage limit change was not saved. Try changing the storage limit again in a moment.');
        return;
      }
      void writeCacheLimit(value);
    }, 400);
    return () => window.clearTimeout(t);
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [cacheDraft, setCacheLimit]);

  // A drag still inside its debounce window when the view unmounts must not be discarded.
  useEffect(() => () => {
    catalogSeq.current += 1;
    const pending = pendingCacheWrite.current;
    pendingCacheWrite.current = null;
    if (pending === null) return;
    const refillingNow = ((): boolean => {
      try { return guardedBooleanField(useAppStore.getState().photoStatus, 'isRefilling'); }
      catch { return false; }
    })();
    if (!isBackupImporting() && !refillingNow && pendingActionsRef.current === 0) {
      void setCacheLimit(pending).catch((error) => toast.error(error, 'Could not change the storage limit'));
      return;
    }
    // Discarded on unmount (same gates as the debounce timer above): explain
    // instead of silently losing the drag, like clear-cache/remove.
    if (refillingNow) {
      toast.info('Photos are downloading right now — your storage limit change was not saved. Try changing the storage limit again in a moment.');
    } else if (pendingActionsRef.current > 0) {
      toast.info('Another photo change is in progress — your storage limit change was not saved. Try changing the storage limit again in a moment.');
    } else if (isBackupImporting()) {
      toast.info('A backup is being restored — your storage limit change was not saved. Try changing the storage limit again in a moment.');
    }
  }, [setCacheLimit]);

  // 'ready' only when the latest catalog load succeeded, so an empty catalog is
  // distinguishable from one that is still loading (or superseded then closed).
  const [catalogReady, setCatalogReady] = useState(false);
  const loadCatalog = async () => {
    const seq = ++catalogSeq.current;
    setCatalogError(null);
    setCatalogReady(false);
    try {
      await fetchPublicCatalog();
      // Guard the success publish too: a superseded load settling late must not mark
      // the (newer, still-loading) catalog ready or overwrite its error state.
      if (seq === catalogSeq.current) setCatalogReady(true);
    } catch (err) {
      if (seq === catalogSeq.current) setCatalogError(safeErrorText(err));
    }
  };

  const openCatalog = async () => {
    const next = !catalogOpen;
    const drawer = catalogDrawerRef.current;
    if (!next) {
      // Closing: a WKWebView mouse click on the toggle never focuses it, so
      // keyboard focus may still sit on a control inside the drawer. Record
      // the close for settle/unmount focus (landing on the heading), move
      // focus out of the drawer now, and make the exiting drawer inert so
      // its controls leave the tab order at height 0 during the exit.
      const activeEl = document.activeElement;
      const focusInsideDrawer = catalogCloseFocusRef.current
        || (!!drawer && activeEl instanceof Node && drawer.contains(activeEl));
      if (focusInsideDrawer) {
        catalogCloseFocusRef.current = true;
        unmountFocusKeyRef.current = 'catalog-toggle';
        // The stale inside-drawer settle record must not pair with a later
        // settle; the close record above replaces it.
        settleFocusKeyRef.current = null;
        focusPhotosHeading();
        if (document.activeElement === document.body) catalogToggleRef.current?.focus();
      }
      // Set inert on the live node too: AnimatePresence may keep the exiting
      // element's props frozen, so the attribute must land before unmount.
      drawer?.setAttribute('inert', '');
      drawer?.setAttribute('aria-hidden', 'true');
      if (drawer) drawer.style.visibility = 'hidden';
      catalogSeq.current += 1; setCatalogReady(false);
    } else {
      catalogCloseFocusRef.current = false;
      drawer?.removeAttribute('inert');
      drawer?.removeAttribute('aria-hidden');
      if (drawer) drawer.style.visibility = '';
    }
    setCatalogOpen(next);
    if (next) {
      requestAnimationFrame(() => catalogSection.current?.scrollIntoView?.({ block: 'start', behavior: 'smooth' }));
      await loadCatalog();
    }
  };

  const useHere = () => {
    if (!activeMonitorId) { clearSettleFocusKey('use-photos'); return; }
    const monitorId = activeMonitorId;
    // Guarded name: a non-string/throwing monitor name reads as the generic
    // fallback instead of a throwing/interpolated-object success toast.
    const displayName = guardedMonitorName(activeMonitor) || 'this display';
    void (async () => {
      const ok = await runPhotoAction(() => applyMonitorSource(monitorId, { kind: 'photo_api' }));
      if (!ok) return;
      // Only claim success when the landing actually applied: the store
      // discards a superseded apply's list landing silently, and a resolved
      // promise over a discarded landing must not toast "now on" over a
      // display showing something else.
      // Guarded landed snapshot: ONE guarded getState read, each consumed
      // slice captured once (a throwing getState/slice getter reads as
      // absent) instead of re-reading the live state object below.
      const landedSnap = ((): { monitors: unknown; wallpapers: unknown; photoStatus: unknown; settings: unknown } => {
        const absent = { monitors: undefined, wallpapers: undefined, photoStatus: undefined, settings: undefined };
        try {
          const state: unknown = useAppStore.getState();
          if (!state || typeof state !== 'object') return absent;
          const read = (field: string): unknown => {
            try { return (state as Record<string, unknown>)[field]; } catch { return undefined; }
          };
          return { monitors: read('monitors'), wallpapers: read('wallpapers'), photoStatus: read('photoStatus'), settings: read('settings') };
        } catch { return absent; }
      })();
      // Guarded landed find: a non-array monitors list reads as not landed;
      // per-entry guarded ids (null/throwing entries skipped, never abort).
      const landed = ((): MonitorInfo | undefined => {
        try {
          if (!Array.isArray(landedSnap.monitors)) return undefined;
          for (const m of landedSnap.monitors) {
            if (guardedMonitorIdOf(m) === monitorId) return m as MonitorInfo;
          }
          return undefined;
        } catch { return undefined; }
      })();
      // Span mode (MonitorsView's span-source landed check, mirrored):
      // a spanned secondary draws the span source, and the backend
      // leaves the secondary's own source pinned at its previous entry
      // — verifying against its own source reads false even though the
      // apply landed on the span source. Verify against the span source's
      // landed source instead, unless this display is pinned to its own
      // per-display runtime (video/web/application item), in which case
      // its own source is what the apply lands on.
      // Landed multiMonitorMode read ONCE (guarded snapshot): the guard
      // and the spanSourceMonitor argument reuse this single captured
      // boolean — a getter that flips/throws between the two reads
      // cannot make the guard and the eligibility check disagree.
      const landedInSpanMode = ((): boolean => {
        try {
          const raw: unknown = (landedSnap.settings as { multiMonitorMode?: unknown } | null | undefined)?.multiMonitorMode;
          return raw === 'span';
        } catch { return false; }
      })();
      // Guarded span/item resolution: a throwing helper (hostile
      // slices) reads as no span source / no landed item instead of
      // rejecting the whole landed verification.
      const spanSourceLanded = landedInSpanMode
        ? ((): MonitorInfo | undefined => {
          try { return spanSourceMonitor(landedSnap.monitors as MonitorInfo[], landedSnap.wallpapers as WallpaperItem[], landedSnap.photoStatus as PhotoStatus | null, landedInSpanMode) ?? undefined; }
          catch { return undefined; }
        })()
        : undefined;
      const landedItem: unknown = landed
        ? ((): unknown => {
          try { return currentWallpaperForMonitor(landed, landedSnap.wallpapers as WallpaperItem[], landedSnap.photoStatus as PhotoStatus | null).wallpaper; }
          catch { return undefined; }
        })()
        : undefined;
      // Guarded type read (once): a throwing `type` getter reads as absent
      // instead of throwing the landed verification.
      const landedTypeRaw: unknown = ((): unknown => {
        try { return landedItem ? (landedItem as { type?: unknown }).type : undefined; } catch { return undefined; }
      })();
      const landedType = landedItem ? canonicalMonitorWallpaperType(landedTypeRaw) : '';
      const pinnedNative = !!landedItem && (landedType === 'video' || landedType === 'web' || isApplicationWallpaperType(landedTypeRaw));
      // Span-eligibility gate (MonitorsView's landed check): only a span-
      // eligible span source's source is what a spanned secondary draws.
      // When the span source is not span-eligible (e.g. pinned to a
      // video/web/application runtime), the apply landed on this display's
      // own entry, so verify this display's own source instead of the
      // span source's unrelated kind.
      const landedKind = spanSourceLanded && guardedMonitorIdOf(spanSourceLanded) !== monitorId && !pinnedNative
        && ((): boolean => {
          try { return isSpanEligibleMonitor(spanSourceLanded, landedSnap.monitors as MonitorInfo[], landedSnap.wallpapers as WallpaperItem[], landedSnap.photoStatus as PhotoStatus | null); }
          catch { return false; }
        })()
        ? guardedSourceKindOf(spanSourceLanded)
        : guardedSourceKindOf(landed);
      if (landedKind === 'photo_api') toast.success(`Photos are now on ${displayName}`);
    })();
  };
  // A playlist displaying a photo is rotated photos too (the backend
  // supports rotating it): presence of the current photo, not the
  // photo_api source kind, decides "on photos" — otherwise playlists
  // falsely claim "not showing photos", offer the destructive Use-photos
  // here, and disable the queue's Show-next.
  const onPhotos = currentPhoto !== null;
  const hide = (photo: PhotoItem) =>
    // Honest wording: the backend has no un-hide path — `photo_reset_history`
    // only clears shown history, never the blacklist — so a hidden photo
    // does not come back via "Show all photos again".
    runPhotoAction(() => blacklistAndSkipPhoto(photo.id), 'Photo hidden — it will not show again.');
  const clearCache = async () => {
    // Not loaded yet: the cached figure would be the fictitious 0 fallback.
    if (settings === null || photoStatus === null) { clearSettleFocusKey('clear-cache'); return; }
    const confirmedCached = cached;
    if (!await confirmAction(`Clear ${formatBytes(confirmedCached)} of cached photos?`, 'Clear cache', 'They will be downloaded again when needed. Favorites stay.')) { clearSettleFocusKey('clear-cache'); return; }
    // A refill may have started while the confirm was open: recheck at action time,
    // from ONE guarded live snapshot reused for the cached-bytes recheck below.
    const liveStatus = livePhotoStatusSnapshot();
    if (liveStatus.isRefilling) {
      clearSettleFocusKey('clear-cache');
      toast.info('Photos are downloading right now — try clearing the cache again in a moment.');
      return;
    }
    // A photo action may have started while the confirm was open: recheck
    // the synchronous pending mirror at action time too.
    if (pendingActionsRef.current > 0) {
      clearSettleFocusKey('clear-cache');
      toast.info('Another photo change is in progress — try clearing the cache again in a moment.');
      return;
    }
    // The amount itself may have changed while the confirm was open (a
    // refill that finished during the confirm no longer shows as
    // refilling): the user consented to the amount at click time, so a
    // different amount now is not what they agreed to clear. Re-read it
    // and abort with a try-again message, like the rechecks above.
    const currentCached = liveStatus.cachedBytes;
    // !== semantics (incl. NaN): a non-finite live amount cannot prove
    // it still equals the confirmed figure, so it aborts like any
    // other change instead of clearing an unconfirmed amount.
    if (currentCached !== confirmedCached) {
      clearSettleFocusKey('clear-cache');
      toast.info(`Cached photos changed from ${formatBytes(confirmedCached)} to ${formatBytes(currentCached)} while confirming — try clearing the cache again in a moment.`);
      return;
    }
    await runPhotoAction(clearPhotoCache, 'Cache cleared');
  };
  const removeSavedAlbum = async (slug: string, name: string) => {
    const settleKey = `remove-album:${slug}`;
    if (!await confirmAction(`Remove the album “${name}”?`, 'Remove album', 'It will be removed from your saved albums. Its downloaded photos stay on this computer.')) { clearSettleFocusKey(settleKey); return; }
    // A refill may have started while the confirm was open: recheck at action
    // time, like clearCache, instead of mutating under it.
    if (liveIsRefilling()) {
      clearSettleFocusKey(settleKey);
      toast.info('Photos are downloading right now — try removing the album again in a moment.');
      return;
    }
    // A mutation may have started while the confirm was open: recheck the
    // synchronous pending mirror at action time, like isRefilling above.
    if (pendingActionsRef.current > 0) {
      clearSettleFocusKey(settleKey);
      toast.info('Another photo change is in progress — try removing the album again in a moment.');
      return;
    }
    // The seq bump + tombstone happen INSIDE runPhotoAction's action (after
    // its backup-import gate): a backup-rejected remove must not discard
    // an in-flight albums load (settling it failed + manual Retry) nor
    // tombstone an album that was never removed. `discarded` records
    // whether the bump actually ran.
    let discarded = false;
    const ok = await runPhotoAction(async () => {
      discarded = albumsLoadInFlightRef.current;
      tombstonedAlbumsRef.current.add(canonicalAlbumSlugKey(slug));
      albumsSeq.current += 1;
      await removeAlbum(slug);
    }, `Removed ${name}`);
    // The mutation discarded any in-flight load (seq bump): the store state it
    // produced is authoritative, so mark ready instead of leaving "Loading…" —
    // and on failure mark the discarded load failed, so the Retry path shows
    // rather than a forever-loading hint.
    if (ok) settleAlbumsAfterMutation(discarded);
    else if (discarded) { albumsLoadInFlightRef.current = false; setAlbumsLoadState('failed'); }
  };

  const submitAlbum = async (e: React.FormEvent) => {
    e.preventDefault();
    // Every early exit below never starts a pending action, so the
    // settle-focus record the Add click (or the input's focus) recorded
    // must be cleared here — otherwise a later unrelated settle would
    // consume it and steal focus to the stale control. The input key
    // covers submits via Enter, where no Add-button record was made.
    const clearSubmitSettleKeys = () => { clearSettleFocusKey('album-add'); clearSettleFocusKey('album-input'); };
    if (albumSubmitting || photoActionPending || pendingActionsRef.current > 0 || isRefilling || liveIsRefilling()) { clearSubmitSettleKeys(); return; }
    // Backup-restore gate (this path bypasses runPhotoAction): an add landing
    // mid-restore would be overwritten by the restored album list.
    if (isBackupImporting()) {
      clearSubmitSettleKeys();
      setAlbumMsg('A backup is being restored — wait for it to finish before changing photos');
      return;
    }
    const submittedInput = albumInput;
    const parsed = parseImportLink(submittedInput);
    if (!parsed || parsed.kind !== 'photo_album') {
      clearSubmitSettleKeys();
      setAlbumMsg('Enter an iantruongphotography.com album URL or slug');
      return;
    }
    setAlbumSubmitting(true);
    // Through the shared pendingActions counter too (not only the local
    // submitting flag): every other photo control gates on the counter, so
    // an add in flight must hold them all, and reloads preserve tombstones.
    pendingActionsRef.current += 1;
    setPendingActions((n) => n + 1);
    const loadDiscarded = albumsLoadInFlightRef.current;
    albumsSeq.current += 1;
    try {
      const saved = await addAlbum(parsed.albumSlug);
      tombstonedAlbumsRef.current.delete(canonicalAlbumSlugKey(saved.albumSlug));
      tombstonedAlbumsRef.current.delete(saved.albumSlug);
      setAlbumMsg(null);
      settleAlbumsAfterMutation(loadDiscarded);
      toast.success(`Saved “${saved.displayName}”`);
      // Clear only the text that was submitted; text typed during the flight stays.
      setAlbumInput((current) => (current === submittedInput ? '' : current));
    } catch (err) {
      setAlbumMsg(safeErrorText(err));
      // Global toast too: switching tabs loses the local message (and input),
      // so a failure seen only here would vanish with the view.
      toast.error(err, 'Could not add album');
      // The seq bump discarded any in-flight load: surface its failure (with
      // Retry) instead of leaving the saved-albums area on "Loading…".
      if (loadDiscarded) { albumsLoadInFlightRef.current = false; setAlbumsLoadState('failed'); }
    } finally {
      pendingActionsRef.current = Math.max(0, pendingActionsRef.current - 1);
      setPendingActions((n) => n - 1);
      setAlbumSubmitting(false);
    }
  };

  // Saved-albums completeness SNAPSHOT (see completeSavedAlbum): a
  // non-array list reads as empty and incomplete/hostile rows are skipped
  // wholesale — every saved-albums derivation below (saved-slug set,
  // no-albums-enabled hint, the grid) reads ONLY these plain copies, never
  // the live store rows.
  const completeSavedAlbums = sanitizedSavedAlbumsList(savedAlbums);
  // Saved check on CANONICAL slugs (both sides): the backend canonicalizes
  // slugs (case/whitespace/URL spellings), so a saved row stored as e.g.
  // "Nature" or a legacy URL form must match a catalog slug "nature" (and
  // vice versa) — an exact-string set would show "Add album" for an album
  // that is already saved (and enabled-limiting to a duplicate add).
  // Canonical-key fallback: an unparseable saved slug contributes its RAW
  // string as its key (canonicalAlbumSlugKey) instead of being dropped —
  // a catalog slug spelled the same unparseable way still matches it as
  // saved (and `isSavedCatalogSlug` below keys its side the same way).
  const savedSlugs = new Set(completeSavedAlbums.flatMap((a) => {
    try {
      const key = canonicalAlbumSlugKey(a.albumSlug);
      return key ? [key] : [];
    } catch { return []; }
  }));
  // Catalog tiles SNAPSHOT: a non-array catalog reads as empty; each entry
  // must be a plain record with guarded albumId/slug/cover/count (title/
  // category string-guarded) — incomplete/hostile rows are skipped per
  // entry, and the tiles render only these captured plain copies (never a
  // live re-read of key/cover/count/slug at render or click time).
  const catalogAlbums: Array<{ albumId: string; slug: string; coverThumbnailUrl: string; imageCount: number; title: string; category: string }> = ((): Array<{ albumId: string; slug: string; coverThumbnailUrl: string; imageCount: number; title: string; category: string }> => {
    try {
      if (!Array.isArray(publicCatalog)) return [];
      const out: Array<{ albumId: string; slug: string; coverThumbnailUrl: string; imageCount: number; title: string; category: string }> = [];
      for (const entry of publicCatalog) {
        try {
          if (!isPlainEntryObject(entry)) continue;
          const albumId: unknown = entry.albumId;
          const slug: unknown = entry.slug;
          const coverThumbnailUrl: unknown = entry.coverThumbnailUrl;
          const imageCount: unknown = entry.imageCount;
          if (typeof albumId !== 'string' || !albumId) continue;
          if (typeof slug !== 'string' || !slug) continue;
          if (typeof coverThumbnailUrl !== 'string') continue;
          if (typeof imageCount !== 'number' || !Number.isFinite(imageCount)) continue;
          out.push({
            albumId,
            slug,
            coverThumbnailUrl,
            imageCount,
            title: safeStringField(entry, 'title'),
            category: safeStringField(entry, 'category'),
          });
        } catch { continue; }
      }
      return out;
    } catch { return []; }
  })();
  const isSavedCatalogSlug = (slug: unknown): boolean => {
    // String guard: `parseCanonicalAlbumSlug` dereferences string
    // methods, so a non-string catalog slug reads as not-saved instead
    // of throwing the catalog render. Matching is by canonical KEY on
    // both sides (canonicalAlbumSlugKey): parseable slugs compare
    // canonically, unparseable ones fall back to their raw spelling on
    // BOTH sides, so a saved unparseable slug still matches a catalog
    // entry carrying the same spelling instead of offering a duplicate.
    if (typeof slug !== 'string') return false;
    try {
      return savedSlugs.has(canonicalAlbumSlugKey(slug));
    } catch { return false; }
  };
  const albumsConfirmed = albumsLoadState === 'ready';
  const noAlbumsEnabled = albumsConfirmed && completeSavedAlbums.length > 0 && !completeSavedAlbums.some((a) => a.isEnabled);
  const effectiveMaxCache = Math.min(MAX_CACHE, Math.max(MIN_CACHE, maxCache));
  const displayedCache = ((): number => {
    const raw = cacheDraft ?? effectiveMaxCache;
    return typeof raw === 'number' && Number.isFinite(raw) ? Math.min(MAX_CACHE, Math.max(MIN_CACHE, raw)) : effectiveMaxCache;
  })();
  const storagePercent = effectiveMaxCache > 0 ? Math.min(100, Math.max(0, (cached / effectiveMaxCache) * 100)) : 0;

  return (
    <div ref={photosRootRef}
      onFocusCapture={(event) => {
        // Only RECORD a keyed control's focus: never null a click-recorded
        // key when focus lands on an unkeyed element (the away listeners
        // below still cancel the record on a genuine move during a flight).
        const key = (event.target as HTMLElement).closest?.('[data-settle-key]')?.getAttribute('data-settle-key') ?? null;
        if (key === 'new-photos-downloads-per-day' && newPhotosDropdownSuppressRef.current) {
          // The dropped record of a close-without-action's own refocus:
          // consume the suppression instead of re-recording the stale key.
          newPhotosDropdownSuppressRef.current = false;
          return;
        }
        if (key) settleFocusKeyRef.current = key;
        else if (settleFocusKeyRef.current === 'new-photos-downloads-per-day' && !settlePendingRef.current && pendingActionsRef.current === 0) {
          // Focus landed outside the New photos dropdown while no action
          // is pending (the away listeners above are pending-gated): clear
          // its stale key so a later unrelated settle cannot steal focus.
          settleFocusKeyRef.current = null;
        }
      }}
      onPointerDownCapture={(event) => {
        if (settleFocusKeyRef.current !== 'new-photos-downloads-per-day' || settlePendingRef.current || pendingActionsRef.current > 0) return;
        const target = event.target;
        // Menu rows render in a portal outside the wrapper's DOM subtree:
        // a press on one is inside the dropdown, not an outside dismiss.
        if (target instanceof Element && target.closest?.('.dropdown-menu')) return;
        if (target instanceof Node && newPhotosDropdownRef.current?.contains(target)) return;
        clearSettleFocusKey('new-photos-downloads-per-day');
      }}>
      <ViewHeader
        title="Ian Truong Photography"
        subtitle="Photo wallpapers from iantruongphotography.com"
        actions={
          <>
            <button type="button" className="button" onClick={() => favoritesSection.current?.scrollIntoView({ block: 'start' })}>
              <Heart size={14} /> Favorites
            </button>
            <button type="button" ref={catalogToggleRef} className="button" data-settle-key="catalog-toggle"
              onPointerDown={() => {
                // Capture the inside-drawer focus at PRESS time, before any
                // engine-specific mousedown focus move to this toggle can
                // erase the evidence (WKWebView never focuses it at all).
                catalogTogglePressMintedRef.current = false;
                const drawerEl = catalogDrawerRef.current;
                if (catalogOpen && drawerEl && document.activeElement instanceof Node && drawerEl.contains(document.activeElement)) {
                  catalogCloseFocusRef.current = true;
                  unmountFocusKeyRef.current = 'catalog-toggle';
                  catalogTogglePressMintedRef.current = true;
                }
              }}
              onPointerLeave={() => clearCatalogTogglePressRecord()}
              onPointerCancel={() => clearCatalogTogglePressRecord()}
              onClick={() => { catalogTogglePressMintedRef.current = false; void openCatalog(); }}>
              <BookOpen size={14} /> {catalogOpen ? 'Close catalog' : 'Album catalog'}
            </button>
          </>
        }
      />
      {photoStatusScalars.offline && (
        <div role="status" className="offline-notice">
          <span>{OFFLINE_NOTICE}</span>
          <button type="button" className="button" data-settle-key="retry-now" disabled={isRefilling || photoActionPending} onClick={() => { settleFocusKeyRef.current = 'retry-now'; void runPhotoAction(retryPhotoNow); }}>Retry now</button>
        </div>
      )}

      {/* Current wallpaper comes first: it is what this page is for. */}
      <SectionTitle>Current wallpaper</SectionTitle>
      {!onPhotos && activeMonitorId && photoStatus !== null && (
        <div className="card photo-use-here">
          <MonitorIcon size={16} aria-hidden="true" />
          <span>{activeMonitorName} is not showing photos.</span>
          <button type="button" className="button button-primary" data-settle-key="use-photos" disabled={photoActionPending} onClick={() => { settleFocusKeyRef.current = 'use-photos'; useHere(); }}>Use photos here</button>
        </div>
      )}
      {currentPhoto ? (
        <div className="card photo-current">
          <Thumb src={photoPreviewSrc(currentPhoto)} alt={photoAlbumName(currentPhoto)} height={260} contain lazy />
          <div className="photo-current-details">
            <PhotoBadges photo={currentPhoto} />
            <div className="photo-meta">
              {photoDims(currentPhoto)} · {formatBytes(currentPhoto.bytes)}
            </div>
            <div className="photo-actions">
              <button type="button" className="button" disabled={!activeMonitorId || photoActionPending || sharedNextPending} data-settle-key="next-photo"
                onClick={() => { settleFocusKeyRef.current = 'next-photo'; runSharedNextPhoto(activeMonitorId); }}>
                <SkipForward size={14} /> Next photo
              </button>
              <button
                type="button"
                className="button"
                aria-pressed={currentPhoto.isFavorite}
                data-settle-key="favorite-current"
                disabled={photoActionPending}
                onClick={() => { settleFocusKeyRef.current = 'favorite-current'; void runPhotoAction(() => setPhotoFavorite(currentPhoto.id, !currentPhoto.isFavorite)); }}
              >
                <Heart size={14} fill={currentPhoto.isFavorite ? 'currentColor' : 'none'} />
                {currentPhoto.isFavorite ? 'Favorited' : 'Add to favorites'}
              </button>
              <button type="button" className="button" disabled={photoActionPending} data-settle-key="hide-current-photo"
                onClick={() => { settleFocusKeyRef.current = 'hide-current-photo'; void hide(currentPhoto); }}>
                <EyeOff size={14} /> Hide
              </button>
              <button type="button" className="button" onClick={() => void openExternal(safeAlbumUrl(currentPhoto)).catch((err) => toast.error(err, 'Could not open the album page'))}>
                <ExternalLink size={14} /> View album
              </button>
            </div>
          </div>
        </div>
      ) : (
        <div className="view-subtitle">{photoStatus === null ? 'Loading…' : 'No photo on this display yet.'}</div>
      )}


      {/* Filter Controls Card */}
      <div className="card" style={{ padding: 16, marginTop: 16 }}>
        <div style={{ fontSize: 13, fontWeight: 600, marginBottom: 10 }}>Photo source</div>
        <SegmentedControl
          label="Photo source"
          value={mode}
          options={PHOTO_POOL_OPTIONS}
          disabled={!photoStatus || isRefilling || photoActionPending || albumsFeaturedWritePending}
          onChange={(next) => { if (!photoStatus || liveIsRefilling() || pendingActionsRef.current > 0 || isAlbumsFeaturedWritePending()) return; void runPhotoAction(() => setPhotoFilter(next, albumsFeaturedOnlyAtSend() ?? albumsFeaturedOnly)); }}
        />
        {mode === 'albums' && (
          <div style={{ marginTop: 12 }}>
            <ToggleRow
              label="Featured only"
              // Bound to the OPTIMISTIC preference, not the backend-derived
              // status flag: the derived flag only changes when the
              // refill-start status lands, so binding to it snapped the
              // toggle back until then (and the failure rollback below had
              // no visual effect at all).
              checked={albumsFeaturedOnly}
              disabled={isRefilling || photoActionPending || albumsFeaturedWritePending}
              onChange={(next) => {
                if (liveIsRefilling() || pendingActionsRef.current > 0 || isAlbumsFeaturedWritePending()) return;
                // Roll the remembered preference back when the save fails, so it never
                // diverges from what the backend actually applied. The
                // rollback is now visible (checked binds the optimistic
                // value) and runPhotoAction toasts the failure.
                const previous = albumsFeaturedOnly;
                // Status snapshot at send: a status landing DURING this
                // flight (a later object) with a differing preference wins
                // over this send (SourceDetails' landedWins rule) — an
                // unconditional remember(next) here overwrote the landed
                // mirror the shared tracker had just adopted.
                const statusAtSend: unknown = ((): unknown => {
                  try { return useAppStore.getState().photoStatus; } catch { return null; }
                })();
                albumsFeaturedOnlyFlightRef.current += 1;
                setAlbumsFeaturedOnly(next);
                void runPhotoAction(() => setPhotoFilter('albums', next))
                  .then((ok) => {
                    albumsFeaturedOnlyFlightRef.current = Math.max(0, albumsFeaturedOnlyFlightRef.current - 1);
                    // Guarded settle: every landed-status read below is
                    // single-read + type-checked inside its own guard, and
                    // the whole settle is caught — a throwing status
                    // getter (or a non-boolean derived flag) can neither
                    // leak an unhandled rejection nor wedge the flight
                    // counter / remember a non-boolean preference.
                    try {
                      const landedStatus: unknown = ((): unknown => {
                        try { return useAppStore.getState().photoStatus; } catch { return null; }
                      })();
                      const landedValue: boolean | null = ((): boolean | null => {
                        try {
                          if (!landedStatus || landedStatus === statusAtSend) return null;
                          const persisted = persistedAlbumsFeaturedOnly(landedStatus);
                          if (persisted !== null) return persisted;
                          let derived: boolean | null = null;
                          try {
                            const filterModeRaw: unknown = (landedStatus as { filterMode?: unknown }).filterMode;
                            const featuredRaw: unknown = (landedStatus as { featuredOnly?: unknown }).featuredOnly;
                            derived = filterModeRaw === 'albums' && typeof featuredRaw === 'boolean' ? featuredRaw : null;
                          } catch { derived = null; }
                          if (derived !== null) return derived;
                          const stored = storedAlbumsFeaturedOnly();
                          return typeof stored === 'boolean' ? stored : null;
                        } catch { return null; }
                      })();
                      if (!ok) {
                        // Mirror the success path: a status that landed DURING
                        // this flight with a differing preference wins over
                        // both this send and the rollback — adopt the landed
                        // value instead of snapping back to `previous` over it.
                        if (landedValue !== null) {
                          rememberAlbumsFeaturedOnly(landedValue);
                          setAlbumsFeaturedOnly(landedValue);
                        } else {
                          setAlbumsFeaturedOnly(previous);
                        }
                        return;
                      }
                      if (landedValue !== null && landedValue !== next) {
                        // Landed during flight with a different preference:
                        // adopt the landed value locally (and in the mirror)
                        // instead of overwriting it with this send's value.
                        rememberAlbumsFeaturedOnly(landedValue);
                        setAlbumsFeaturedOnly(landedValue);
                      } else {
                        rememberAlbumsFeaturedOnly(next);
                      }
                    } catch {
                      try {
                        if (!ok) setAlbumsFeaturedOnly(previous);
                        else rememberAlbumsFeaturedOnly(next);
                      } catch { /* settle fallback is best-effort only */ }
                    }
                  })
                  .catch(() => {
                    // runPhotoAction rejected despite its internal catch
                    // (e.g. a throwing toast/state update): settle the
                    // flight counter this callback never reached and roll
                    // the optimistic toggle back.
                    albumsFeaturedOnlyFlightRef.current = Math.max(0, albumsFeaturedOnlyFlightRef.current - 1);
                    try { setAlbumsFeaturedOnly(previous); } catch { /* guarded */ }
                  });
              }}
            />
          </div>
        )}
        {mode === 'albums' && albumsLoadState === 'failed' && (
          <div role="alert" className="offline-notice" style={{ marginTop: 12, marginBottom: 0 }}>
            <span>Your saved albums could not be loaded.</span>
            <button type="button" className="button" data-settle-key="albums-retry" disabled={photoActionPending || albumSubmitting} onClick={() => { unmountFocusKeyRef.current = 'albums-retry'; setAlbumsLoadState('unknown'); setAlbumsRetry((n) => n + 1); }}>Retry</button>
          </div>
        )}
        {/* The empty-albums hint lives once, at the saved-albums grid below;
            a second copy here duplicated it in Albums mode. */}
        {mode === 'albums' && noAlbumsEnabled && (
          <div role="alert" className="offline-notice" style={{ marginTop: 12, marginBottom: 0 }}>
            <span>No albums are turned on, so “Selected saved albums” can’t pick any photos. Turn on at least one album below.</span>
          </div>
        )}
        <div className="settings-field" style={{ marginTop: 12 }}>
          <span>Change photo every</span>
          <Dropdown<number> label="Change photo every" value={settings === null ? -1 : rotationSeconds}
            placeholder={settings === null ? 'Loading settings…' : undefined} disabled={settings === null}
            options={rotationOptions}
            onChange={(rotationIntervalSeconds) => void runPhotoAction(() => saveSettings({ rotationIntervalSeconds }), 'Saved')} />
          <span className="view-subtitle">At least every 5 minutes. Playlists keep their own timer.</span>
        </div>
        <PhotoTransitionControls />
        <div className="settings-field" style={{ marginTop: 12 }}>
          <span>Photo fit</span>
          <Dropdown<FitMode> label="Photo fit" value={settings === null ? ('__loading_settings__' as FitMode) : fitMode}
            placeholder={settings === null ? 'Loading settings…' : undefined} disabled={settings === null}
            options={(Object.keys(FIT_MODE_LABEL) as FitMode[]).map((k) => [k, FIT_MODE_LABEL[k]] as const)}
            onChange={(defaultFitMode) => void runPhotoAction(() => saveSettings({ defaultFitMode }), 'Saved')} />
          <span className="view-subtitle">{settings === null ? 'Loading settings…' : FIT_MODE_HINT[fitMode]}</span>
        </div>
        <div style={{ marginTop: 12 }}>
          <ToggleRow
            label="Match display orientation"
            checked={settingsScalars.skipMismatchedOrientation}
            disabled={settings === null}
            onChange={(next) => void runPhotoAction(() => saveSettings({ skipMismatchedOrientation: next }))}
          />
        </div>
        <CaptionControls
          settings={settings}
          monitors={monitors}
          onChange={(patch) => void runPhotoAction(() => saveSettings(patch))}
          onUseAllDisplaysActivate={() => { settleFocusKeyRef.current = 'use-all-displays'; }}
          onUseAllDisplaysAbort={() => clearSettleFocusKey('use-all-displays')}
        />
        {isWindowsPlatform() && (
          <PhotoSchemeColorControls
            settings={settings}
            onChange={(patch) => void runPhotoAction(() => saveSettings(patch))}
          />
        )}
      </div>

      {/* Browse Official Album Catalog Drawer */}
      <AnimatePresence initial={false} onExitComplete={() => {
        if (!catalogCloseFocusRef.current) return;
        catalogCloseFocusRef.current = false;
        if (document.activeElement === document.body) {
          focusPhotosHeading();
          if (document.activeElement === document.body) catalogToggleRef.current?.focus();
        }
      }}>
        {catalogOpen && (
          <motion.div
            key="catalog"
            ref={catalogDrawerRef}
            initial={{ opacity: 0, height: 0 }}
            animate={{ opacity: 1, height: 'auto' }}
            exit={{ opacity: 0, height: 0 }}
            inert={!catalogOpen}
            aria-hidden={!catalogOpen || undefined}
            style={{ overflow: 'hidden', visibility: catalogOpen ? undefined : 'hidden' }}
          >
            <div ref={catalogSection} />
            <SectionTitle>Album catalog</SectionTitle>
            {catalogError && (
              <div role="alert" style={{ display: 'flex', gap: 8, alignItems: 'center', fontSize: 12, color: 'var(--danger-text)', marginBottom: 8 }}>
                <span>{catalogError}</span>
                <button type="button" className="button" data-settle-key="catalog-retry" onClick={() => { unmountFocusKeyRef.current = 'catalog-retry'; void loadCatalog(); }}>Retry</button>
              </div>
            )}
            <div style={cardGrid}>
              {catalogAlbums.map((album) => {
                // Entry-creation snapshot (catalogAlbums above): title/
                // category/id/slug/cover/count were each read ONCE guarded
                // there; this tile and its addAlbum call reuse only those
                // plain captured copies — never a live re-read.
                const catalogTitle = album.title;
                return (
                <div key={album.albumId} className="card" style={{ padding: 12 }}>
                  <Thumb src={album.coverThumbnailUrl} alt={catalogTitle} height={110} lazy />
                  <div style={{ display: 'flex', gap: 6, marginTop: 8 }}>
                    <Badge>{album.category}</Badge>
                    <Badge tone="muted">{plural(album.imageCount, 'photo')}</Badge>
                  </div>
                  <div style={{ fontWeight: 600, marginTop: 6 }}>{catalogTitle}</div>
                  <button
                    type="button"
                    className="button button-primary"
                    style={{ width: '100%', marginTop: 10, fontSize: 12 }}
                    aria-label={isSavedCatalogSlug(album.slug) ? `Saved ${catalogTitle}` : `Add album ${catalogTitle}`}
                    data-settle-key={`catalog-add:${album.slug}`}
                    disabled={isSavedCatalogSlug(album.slug) || photoActionPending || isRefilling}
                    onClick={() => {
                      if (liveIsRefilling() || pendingActionsRef.current > 0) return;
                      settleFocusKeyRef.current = `catalog-add:${album.slug}`;
                      void runPhotoAction(async () => {
                      const loadDiscarded = albumsLoadInFlightRef.current;
                      albumsSeq.current += 1;
                      try {
                        const saved = await addAlbum(album.slug, catalogTitle);
                        tombstonedAlbumsRef.current.delete(canonicalAlbumSlugKey(saved.albumSlug));
                        tombstonedAlbumsRef.current.delete(saved.albumSlug);
                        settleAlbumsAfterMutation(loadDiscarded);
                      } catch (err) {
                        if (loadDiscarded) { albumsLoadInFlightRef.current = false; setAlbumsLoadState('failed'); }
                        throw err;
                      }
                      }, 'Saved');
                    }}
                  >
                    {isSavedCatalogSlug(album.slug) ? 'Saved' : 'Add album'}
                  </button>
                </div>
                );
              })}
              {catalogAlbums.length === 0 && !catalogError && (catalogReady
                ? <div style={{ fontSize: 13, color: 'var(--text-muted)' }}>No albums in the catalog yet.</div>
                : <div style={{ fontSize: 13, color: 'var(--text-muted)' }}>Loading catalog…</div>)}
            </div>
          </motion.div>
        )}
      </AnimatePresence>

      {/* Saved albums Grid */}
      <SectionTitle>Saved albums</SectionTitle>
      <form onSubmit={submitAlbum} className="saved-album-form">
        <input
          type="text"
          aria-label="Ian Truong Photography album link or slug"
          value={albumInput}
          data-settle-key="album-input"
          disabled={albumSubmitting || photoActionPending || isRefilling}
          onChange={(e) => { setAlbumInput(e.target.value); setAlbumMsg(null); }}
          placeholder="Paste an album link or slug"
          className="button"
        />
        <button type="submit" className="button" data-settle-key="album-add" disabled={albumSubmitting || photoActionPending || isRefilling} onClick={() => { settleFocusKeyRef.current = 'album-add'; }}>
          <Plus size={14} /> {albumSubmitting ? 'Adding…' : 'Add'}
        </button>
      </form>
      {albumMsg && <div role="alert" style={{ fontSize: 12, color: 'var(--danger-text)', marginBottom: 8 }}>{albumMsg}</div>}
      {/* Failed-load banner for every non-Albums mode, ABOVE the grid: in the
          ternary below the non-empty cached list took the grid branch and
          masked the failure entirely (the Photo source card banner is
          Albums-gated). Albums mode keeps its single banner there, so this
          one is gated to the other modes — exactly one banner in all modes,
          and the cached grid still shows under it. */}
      {albumsLoadState === 'failed' && mode !== 'albums' && (
        <p className="saved-album-hint" role="alert">Your saved albums could not be loaded. <button type="button" className="button" data-settle-key="saved-albums-retry" disabled={photoActionPending || albumSubmitting} onClick={() => { unmountFocusKeyRef.current = 'saved-albums-retry'; setAlbumsLoadState('unknown'); setAlbumsRetry((n) => n + 1); }}>Retry</button></p>
      )}
      {completeSavedAlbums.length ? <div style={cardGrid}>
        {completeSavedAlbums.map((album) => {
          // String-guarded displayName snapshot (read once): a
          // non-string/throwing displayName reads as '' for the title,
          // alt, aria-labels and the remove call — never a throwing
          // React child or a coerced "[object Object]".
          const displayName = safeStringField(album, 'displayName');
          return (
          <div key={album.albumSlug} className="card" style={{ padding: 12 }}>
            <Thumb src={album.coverThumbnailUrl} alt={displayName} height={90} lazy />
            <div className="album-title">{displayName}</div>
            {album.imageCount != null && <div className="view-subtitle" style={{ marginTop: 2 }}>{plural(album.imageCount, 'photo')}</div>}
            <label className="album-switch">
              <input type="checkbox" className="toggle-switch" aria-label={`Use ${displayName}`} checked={album.isEnabled} disabled={photoActionPending || isRefilling} data-settle-key={`album-toggle:${album.albumSlug}`}
                onChange={(e) => {
                  const slug = album.albumSlug;
                  const next = e.target.checked;
                  const previous = album.isEnabled;
                  // Live recheck before the optimistic flip (Photo source
                  // onChange mirror): a photo action started after the
                  // last render raised pendingActionsRef / a refill landed
                  // in the store — the render-time `disabled` alone would
                  // let this toggle flip and fire past it (and roll back
                  // over the newer flight). Snap the controlled checkbox
                  // back and refuse; no settle key is recorded, since no
                  // pending action starts here.
                  if (isRefilling || liveIsRefilling() || pendingActionsRef.current > 0) {
                    e.currentTarget.checked = previous;
                    return;
                  }
                  settleFocusKeyRef.current = `album-toggle:${album.albumSlug}`;
                  // Optimistic flip (featured-only pattern): the toggle
                  // awaits the backend refill before the store lands the
                  // new value, so binding straight to the store snapped
                  // the checkbox back until then. Flip the store row now
                  // and roll it back below if the toggle fails.
                  useAppStore.setState((state) => ({
                    // Guarded flip map: a non-array list or a hostile row
                    // (throwing slug/spread) reads as unchanged instead of
                    // throwing the toggle handler.
                    savedAlbums: ((): SavedAlbum[] => {
                      try {
                        if (!Array.isArray(state.savedAlbums)) return state.savedAlbums;
                        return state.savedAlbums.map((a) => {
                          try { return a.albumSlug === slug ? { ...a, isEnabled: next } : a; } catch { return a; }
                        });
                      } catch { return state.savedAlbums; }
                    })(),
                  }));
                  // Seq bump INSIDE the action (after runPhotoAction's
                  // backup-import gate, like catalog-add): a backup-
                  // rejected toggle must not discard an in-flight albums
                  // load and strand it in the failed/Retry state.
                  let discarded = false;
                  void runPhotoAction(async () => {
                    discarded = albumsLoadInFlightRef.current;
                    albumsSeq.current += 1;
                    await toggleAlbum(slug, next);
                  }).then((ok) => {
                    if (ok) settleAlbumsAfterMutation(discarded);
                    else {
                      if (discarded) { albumsLoadInFlightRef.current = false; setAlbumsLoadState('failed'); }
                      // Roll back only if the row still shows the
                      // optimistic value (a newer landing wins).
                      useAppStore.setState((state) => ({
                        savedAlbums: ((): SavedAlbum[] => {
                          try {
                            if (!Array.isArray(state.savedAlbums)) return state.savedAlbums;
                            return state.savedAlbums.map((a) => {
                              try { return a.albumSlug === slug && a.isEnabled === next ? { ...a, isEnabled: previous } : a; } catch { return a; }
                            });
                          } catch { return state.savedAlbums; }
                        })(),
                      }));
                    }
                  });
                }} />
              <span>{album.isEnabled ? 'On' : 'Off'}</span>
            </label>
            <div className="album-actions">
              <button type="button" className="icon-button" title="Open on the website" aria-label={`Open ${displayName} on the website`}
                onClick={() => void openExternal(safeAlbumUrl(album)).catch((err) => toast.error(err, 'Could not open the album page'))}>
                <ExternalLink size={14} />
              </button>
              <button type="button" className="button button-quiet" aria-label={`Remove ${displayName}`} data-settle-key={`remove-album:${album.albumSlug}`} disabled={photoActionPending || isRefilling}
                onClick={() => { settleFocusKeyRef.current = `remove-album:${album.albumSlug}`; void removeSavedAlbum(album.albumSlug, displayName); }}>
                <Trash2 size={13} /> Remove…
              </button>
            </div>
          </div>
          );
        })}
      </div> : albumsLoadState === 'failed'
          // The failed-load banner already rendered above (Albums mode: the
          // Photo source card banner; other modes: the alert above the
          // grid) — dedupe to that one banner here (and don't fall through
          // to the "Loading…" hint below).
          ? null
        : albumsConfirmed
          ? <p className="saved-album-hint">No saved albums yet.</p>
          : <p className="saved-album-hint">Loading saved albums…</p>}

      <section ref={favoritesSection} className="photo-favorites" aria-labelledby="photo-favorites-title">
        <h3 className="section-title" id="photo-favorites-title">Favorites{photoStatus !== null && favorites.length ? ` · ${favorites.length}` : ''}</h3>
        <p className="photo-section-description">Kept on disk and mixed into rotation.</p>
        {favorites.length ? (
          <div style={cardGrid}>
            {favorites.slice(0, favoritesShown).map((photo) => (
              <PhotoTile key={photo.id} photo={photo}>
                <button type="button" className="button button-primary"
                  data-settle-key={`favorite-apply:${photo.id}`}
                  aria-label={`Apply favorite photo ${photoAlbumName(photo)} (${photo.id})`}
                  disabled={!activeMonitorId || photoActionPending || currentPhoto?.id === photo.id}
                  onClick={() => {
                    settleFocusKeyRef.current = `favorite-apply:${photo.id}`;
                    if (activeMonitorId) void runPhotoAction(() => applyFavoritePhoto(activeMonitorId, photo.id));
                    else clearSettleFocusKey(`favorite-apply:${photo.id}`);
                  }}>
                  {currentPhoto?.id === photo.id ? 'Current' : 'Apply'}
                </button>
                <button type="button" className="icon-button" disabled={photoActionPending}
                  data-settle-key={`favorite-remove:${photo.id}`}
                  aria-label={`Remove ${photoAlbumName(photo)} (${photo.id}) from favorites`}
                  onClick={() => { settleFocusKeyRef.current = `favorite-remove:${photo.id}`; void runPhotoAction(() => setPhotoFavorite(photo.id, false)); }}>
                  <Heart size={14} fill="currentColor" />
                </button>
              </PhotoTile>
            ))}
          </div>
        ) : <div className="view-subtitle">{photoStatus === null ? 'Loading…' : 'No favorites yet.'}</div>}
        <ShowMore shown={favoritesShown} total={favorites.length} settleKey="show-more-favorites" onMore={() => { unmountFocusKeyRef.current = 'show-more-favorites'; setFavoritesShown((n) => n + TILE_PAGE); }} />
      </section>

      {/* Up Next Queue */}
      <SectionTitle>{photoStatus ? formatOfflinePhotoCount(queue.length) : 'Loading…'}</SectionTitle>
      <div style={cardGrid}>
        {queue.slice(0, queueShown).map((photo, idx) => (
          <PhotoTile key={photo.id} photo={photo}>
              {idx === 0 && (
                <button
                  type="button"
                  className="button button-primary"
                  data-settle-key="show-next-photo"
                  disabled={photoActionPending || !activeMonitorId || !onPhotos || sharedNextPending}
                  onClick={() => { settleFocusKeyRef.current = 'show-next-photo'; runSharedNextPhoto(activeMonitorId); }}
                >
                  <SkipForward size={12} /> Show next
                </button>
              )}
              <button
                type="button"
                className="button"
                disabled={photoActionPending}
                data-settle-key={`hide-queue:${photo.id}`}
                aria-label={`Hide photo from ${photoAlbumName(photo)} (${photo.id})`}
                onClick={() => { settleFocusKeyRef.current = `hide-queue:${photo.id}`; void hide(photo); }}
              >
                <EyeOff size={12} /> Hide
              </button>
          </PhotoTile>
        ))}
        {queue.length === 0 && (
          <div style={{ fontSize: 13, color: 'var(--text-muted)' }}>
            {photoStatus === null
              ? 'Loading…'
              : settingsScalars.skipMismatchedOrientation
                ? 'No new photos for this display yet.'
                : 'No new photos yet.'}
          </div>
        )}
      </div>
      <ShowMore shown={queueShown} total={queue.length} settleKey="show-more-queue" onMore={() => { unmountFocusKeyRef.current = 'show-more-queue'; setQueueShown((n) => n + TILE_PAGE); }} />

      {/* Storage & history Bar */}
      <SectionTitle>Storage & history</SectionTitle>
      <div className="card" style={{ padding: 16 }}>
        <div style={{ display: 'flex', justifyContent: 'space-between', fontSize: 13, marginBottom: 6 }}>
          <span>Photo storage</span>
          <span>
            {storageLoading ? 'Loading…' : `${formatBytes(cached)} / ${formatBytes(effectiveMaxCache)}`}
          </span>
        </div>
        <div
          role="progressbar"
          aria-label="Photo storage used"
          aria-valuenow={Math.round(storagePercent)}
          aria-valuemin={0}
          aria-valuemax={100}
          aria-valuetext={storageLoading ? 'Loading…' : `${formatBytes(cached)} of ${formatBytes(effectiveMaxCache)} used`}
          style={{ height: 8, borderRadius: 999, background: 'rgba(255,255,255,0.12)', overflow: 'hidden' }}
        >
          <div
            style={{
              width: `${storagePercent}%`,
              height: '100%',
              background: 'linear-gradient(90deg, var(--accent-blue), var(--accent-cyan))',
            }}
          />
        </div>

        <label style={{ display: 'block', fontSize: 13, marginTop: 16 }}>
          <div style={{ display: 'flex', justifyContent: 'space-between' }}>
            <span>Storage limit</span>
            <span>{storageLoading ? 'Loading…' : formatBytes(displayedCache)}</span>
          </div>
          <input
            type="range"
            className="slider"
            aria-label="Storage limit"
            aria-valuetext={storageLoading ? 'Loading…' : formatBytes(displayedCache)}
            min={MIN_CACHE}
            max={MAX_CACHE}
            step={50 * MB}
            value={displayedCache}
            disabled={storageLoading || photoActionPending || isRefilling}
            data-settle-key="storage-limit"
            onChange={(e) => {
              settleFocusKeyRef.current = 'storage-limit';
              if (storageLoading || photoActionPending || isRefilling || pendingActionsRef.current > 0) return;
              setCacheDraft(Number(e.target.value));
            }}
          />
          <div style={{ display: 'flex', justifyContent: 'space-between', fontSize: 11, color: 'var(--text-muted)' }} aria-hidden="true">
            <span>{formatBytes(MIN_CACHE)}</span>
            <span>{formatBytes(MAX_CACHE)}</span>
          </div>
        </label>

        <div className="settings-field" style={{ marginTop: 14 }}>
          <span>New photos</span>
          {/* Wrapper key (the Dropdown trigger carries no data-settle-key of
              its own): the root focus capture records it from the trigger's
              focus, settleElForKey resolves it back to the trigger, and the
              explicit records below cover WKWebView clicks that never
              focus. Without it, a refill starting while this dropdown is
              focused disabled it, stranded focus on <body>, and no settle
              ever restored it — unlike its refill-disabled siblings. */}
          <div ref={newPhotosDropdownRef} data-settle-key="new-photos-downloads-per-day"
            onPointerDown={() => { newPhotosDropdownSuppressRef.current = false; settleFocusKeyRef.current = 'new-photos-downloads-per-day'; }}
            onClickCapture={(event) => {
              // A click that closes the menu without choosing a new value
              // (trigger toggle-close, or picking the already-selected row:
              // Dropdown then fires no onChange and refocuses the trigger)
              // started no action, so its recorded settle key must not
              // survive — the away listeners only clear while pending.
              // Suppress the refocus's re-record: choose()/the toggle call
              // trigger.focus(), whose focusin the root capture above would
              // otherwise re-record the key just cleared here.
              if (settlePendingRef.current || pendingActionsRef.current > 0) return;
              const target = event.target instanceof Element ? event.target : null;
              if (!target) return;
              const trigger = target.closest?.('button[aria-expanded]');
              const row = target.closest?.('li[aria-selected]');
              if (trigger?.getAttribute('aria-expanded') === 'true' || row?.getAttribute('aria-selected') === 'true') {
                clearNewPhotosDropdownKeyIfIdle();
                newPhotosDropdownSuppressRef.current = true;
                queueMicrotask(() => { newPhotosDropdownSuppressRef.current = false; });
              }
            }}
            onKeyDownCapture={(event) => {
              // Escape/Tab close the menu without an action; Enter/Space
              // picking the already-selected row does too (no onChange).
              // Clear the key at capture — the close paths refocus nothing
              // that would re-record it (Enter/Space choose() refocuses the
              // already-focused trigger, suppressed below for safety).
              if (settlePendingRef.current || pendingActionsRef.current > 0) return;
              if (event.key === 'Escape' || event.key === 'Tab') {
                clearNewPhotosDropdownKeyIfIdle();
                return;
              }
              if ((event.key === 'Enter' || event.key === ' ') && event.target instanceof Element) {
                const trigger = event.target.closest?.('button[aria-expanded]');
                if (trigger?.getAttribute('aria-expanded') === 'true') {
                  const desc = trigger.getAttribute('aria-activedescendant');
                  const row = desc ? document.getElementById(desc) : null;
                  if (row?.getAttribute('aria-selected') === 'true') {
                    clearNewPhotosDropdownKeyIfIdle();
                    newPhotosDropdownSuppressRef.current = true;
                    queueMicrotask(() => { newPhotosDropdownSuppressRef.current = false; });
                  }
                }
              }
            }}>
            <Dropdown<number> label="New photos" value={settings === null ? -1 : downloadsPerDay}
              placeholder={settings === null ? 'Loading settings…' : undefined} disabled={settings === null || isRefilling}
              options={downloadsOptions}
              onChange={(photoDownloadsPerDay) => { settleFocusKeyRef.current = 'new-photos-downloads-per-day'; void runPhotoAction(() => saveSettings({ photoDownloadsPerDay }), 'Saved'); }} />
          </div>
          <span className="view-subtitle">
            {settings === null || photoStatus === null
              ? 'Loading…'
              : downloadsPerDay > 0
                ? `New photos downloaded per day; after that, photos on disk keep rotating. ${photoStatusScalars.downloadsToday} of ${downloadsPerDay} today.`
                : 'Every rotation can download a new photo. Unlimited uses more of the photographer’s bandwidth.'}
          </span>
          <span className="view-subtitle">
            Photos are high-quality JPEGs sized for your displays (2560–5120 px wide). Full-resolution originals are on iantruongphotography.com.
          </span>
        </div>

        <div style={{ marginTop: 14 }}>
          <ToggleRow
            label="Repeat photos after all are shown"
            description="New downloads can include photos you have seen."
            checked={settingsScalars.exhaustionAutoReset}
            disabled={settings === null}
            onChange={(next) => void runPhotoAction(() => saveSettings({ exhaustionAutoReset: next }))}
          />
        </div>

        <div style={{ fontSize: 12, color: 'var(--text-secondary)', marginBottom: 12 }}>
          {photoStatus === null
            ? 'Loading…'
            : <>{plural(photoStatusScalars.historyCount, 'photo')} shown, {plural(photoStatusScalars.blacklistCount, 'photo')} hidden</>}
        </div>

        <div style={{ display: 'flex', gap: 8, flexWrap: 'wrap' }}>
          <button type="button" className="button button-primary" data-settle-key="get-new-photos" disabled={!photoStatus || isRefilling || photoActionPending} onClick={() => { settleFocusKeyRef.current = 'get-new-photos'; void runPhotoAction(async () => {
            const beforeSnap = livePhotoStatusSnapshot();
            const beforeStatus = beforeSnap.status;
            const before = Number.isFinite(beforeSnap.downloadsToday) ? beforeSnap.downloadsToday : 0;
            const beforeDay = localDayStamp();
            await triggerPhotoRefill();
            // triggerPhotoRefill does not refresh status itself (unlike the
            // other photo actions): the updated downloadsToday lands via a
            // later status event / refresh. Wait for a settled landing (or
            // a fresh refresh) before giving the verdict, instead of racing
            // the event and reporting the pre-refill count.
            const settled = await (async (): Promise<{ status: PhotoStatus | null; landed: boolean }> => {
              // Guarded landing test: the status scalars come from the
              // guarded snapshot helper (literal-true isRefilling, finite
              // downloadsToday), so a throwing/non-boolean/non-finite field
              // can neither throw the wait nor pose as settled/refilling —
              // only a positive settled verdict counts as landed.
              const isSettledLanding = (st: PhotoStatus | null | undefined): boolean => {
                try {
                  if (!st || typeof st !== 'object') return false;
                  const scalars = guardedPhotoStatusScalars(st);
                  if (scalars.isRefilling) return false;
                  return st !== beforeStatus || scalars.downloadsToday !== before;
                } catch { return false; }
              };
              const immediate = livePhotoStatusSnapshot().status;
              if (isSettledLanding(immediate)) return { status: immediate, landed: true };
              const subRef: { fn: (() => void) | null } = { fn: null };
              let timer: number | undefined;
              const finishRef: { fn: ((st: PhotoStatus | null, landed: boolean) => void) | null } = { fn: null };
              const waited = new Promise<{ status: PhotoStatus | null; landed: boolean }>((resolve) => {
                let done = false;
                const finish = (st: PhotoStatus | null, landed: boolean) => {
                  if (done) return;
                  done = true;
                  if (timer !== undefined && typeof timer === 'number' && Number.isFinite(timer)) {
                    try { window.clearTimeout(timer); } catch { /* already gone */ }
                  }
                  try { subRef.fn?.(); } catch { /* already gone */ }
                  resolve({ status: st, landed });
                };
                finishRef.fn = finish;
                try {
                  subRef.fn = useAppStore.subscribe((state) => {
                    // Guarded listener read: a throwing state/photoStatus
                    // read must not escape the subscription into the store
                    // emission (or masquerade as a landing).
                    try {
                      const raw: unknown = (state as { photoStatus?: unknown } | null | undefined)?.photoStatus;
                      const status = raw && typeof raw === 'object' ? raw as PhotoStatus : null;
                      if (isSettledLanding(status)) finish(status, true);
                    } catch { /* guarded listener read */ }
                  });
                } catch { /* fall through to the refresh/timeout below */ }
                try {
                  timer = window.setTimeout(() => {
                    const cur = livePhotoStatusSnapshot().status;
                    finish(cur, isSettledLanding(cur));
                  }, 15000);
                } catch {
                  // No timer available: settle un-landed now instead of
                  // hanging the wait (and the pending counter) forever.
                  finish(livePhotoStatusSnapshot().status, false);
                }
              });
              // Kick a fresh status fetch through the store and re-check:
              // a settled refreshed status resolves the wait immediately,
              // while a still-refilling one keeps waiting for the event.
              // Race the refresh against the SAME bounded wait: a refreshLive
              // that never settles must not stick this action's pending
              // counter for the rest of the mount — the timer-bounded
              // `waited` promise always resolves, so the race (and then the
              // wait below) still finishes.
              try { await Promise.race([(async () => refreshLive())(), waited]); } catch { /* keep waiting below */ }
              const refreshed = livePhotoStatusSnapshot().status;
              // Only a genuine settled landing may verdict here: the stale
              // pre-refill status (same object, not refilling) after a
              // REJECTED or superseded refresh must keep waiting on the
              // subscription until the status actually advances — accepting
              // it toasted a false "No new photos" verdict.
              if (isSettledLanding(refreshed)) {
                finishRef.fn?.(refreshed, true);
                return { status: refreshed, landed: true };
              }
              return waited;
            })();
            const after = settled.status ?? livePhotoStatusSnapshot().status;
            if (!settled.landed) {
              // Bound expired with no settled landing: no verdict from the
              // stale status — say we could not confirm, nothing more.
              toast.info('Couldn’t confirm new photos yet — try again in a moment.');
              return;
            }
            // Day rollover during the flight resets the backend counter to
            // 0 at local midnight: comparing against the pre-reset count
            // would false-report "No new photos" for downloads that landed
            // today. When the day rolled, any post-reset downloads (> 0)
            // prove the refill landed new photos.
            const afterToday = guardedFiniteField(after, 'downloadsToday', 0);
            if (localDayStamp() !== beforeDay ? afterToday > 0 : afterToday > before) return;
            const downloadsPerDayGuarded = guardedFiniteField(after, 'downloadsPerDay', Number.NaN);
            toast.info(Number.isFinite(downloadsPerDayGuarded) && downloadsPerDayGuarded > 0 && afterToday >= downloadsPerDayGuarded
              ? 'Today’s new photos are downloaded. More tomorrow, or raise “New photos”.'
              : 'No new photos right now.');
          })}}>
            <RefreshCw size={14} /> {isRefilling ? 'Downloading…' : 'Get new photos'}
          </button>
          <button type="button" className="button" data-settle-key="clear-cache" disabled={storageLoading || isRefilling || photoActionPending || cached === 0} onClick={() => { settleFocusKeyRef.current = 'clear-cache'; void clearCache(); }}>
            <Trash2 size={14} /> Clear cache
          </button>
          <button type="button" className="button" data-settle-key="clear-history" disabled={isRefilling || photoActionPending} onClick={() => { settleFocusKeyRef.current = 'clear-history'; void runPhotoAction(() => resetPhotoHistory(), 'History cleared — photos you have seen can show again. Hidden photos stay hidden.'); }}>
            <History size={14} /> Clear watch history
          </button>
        </div>
        <div className="view-subtitle" style={{ marginTop: 8 }}>
          Photos you have seen can show again. Hidden photos stay hidden.
        </div>
      </div>
    </div>
  );
};
