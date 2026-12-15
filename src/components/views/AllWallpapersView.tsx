import React, { useCallback, useDeferredValue, useEffect, useMemo, useRef, useState } from 'react';
import { Images, Search, X } from 'lucide-react';
import { compareWallpapers, isApplicationWallpaperType, isCancelMessage, useAppStore, type SteamDownloadProgress } from '../../store/useAppStore';
import { toast } from '../../store/feedback';
import { WALLPAPER_TYPE_LABEL, OFFLINE_NOTICE, offlinePhotosForDisplay, photoPreviewSrc, plural, rustTrim, wallpaperPreviewSrc } from '../../lib/format';
import { useSlashToFocus } from '../../lib/hooks';
import type { MonitorInfo, PhotoItem, PhotoStatus, Playlist, WallpaperItem, WallpaperSource, WallpaperType } from '../../types/ipc';
import { Dropdown } from '../Dropdown';
import { LocalImport } from '../LocalImport';
import { ViewHeader, SegmentedControl } from '../ui';
import { VirtualGrid } from '../VirtualGrid';
import { DownloadCard, WallpaperCard, clearDownloadCancelling, clearDownloadRetrying, getCancellingDownloadsSnapshot, isDownloadCancelling, isDownloadRetrying, markDownloadCancelling, markDownloadRetrying, useCancellingDownloads, useRetryingDownloads } from '../WallpaperCard';
import { sharedDownloadDismissHandledGen, sharedDownloadFlightGen, sharedDownloadInFlight, sharedDownloadRetryOwnerGen } from '../downloadFlightRegistry';
import { ensureApplicationTrusted } from '../applicationTrust';

type LibraryFilter = 'all' | 'favorites' | 'playlists' | WallpaperType;

const TYPE_FILTERS = [
  ['photo', 'Photos'],
  ['scene', 'Scenes'],
  ['video', 'Videos'],
  ['web', 'Web'],
  ['application', 'Applications'],
] as const satisfies ReadonlyArray<readonly [WallpaperType, string]>;

export type LibrarySort = 'title_desc' | 'name' | 'size' | 'type';
const SORT_OPTIONS = [
  ['title_desc', 'Title Z–A'],
  ['name', 'Name'],
  ['size', 'Size'],
  ['type', 'Type'],
] as const satisfies ReadonlyArray<readonly [LibrarySort, string]>;
const LIBRARY_PREFS_KEY = 'truongpaper.library';
const PHOTOS_ID = '__photography__';
/** Library tile ids for playlists, so they never clash with wallpaper ids. */
const PLAYLIST_PREFIX = 'playlist:';

interface LibraryPrefs { filter: LibraryFilter; sort: LibrarySort }

// The search text is deliberately not remembered: a leftover query makes the library look empty.
function loadPrefs(): LibraryPrefs {
  const defaults: LibraryPrefs = { filter: 'all', sort: 'title_desc' };
  try {
    const raw = JSON.parse(localStorage.getItem(LIBRARY_PREFS_KEY) ?? 'null') as Partial<LibraryPrefs> & { sort?: string } | null;
    if (!raw) return defaults;
    const FILTERS: LibraryFilter[] = ['all', 'favorites', 'playlists', 'photo', 'scene', 'video', 'web', 'application'];
    const rawSort: string | undefined = raw.sort;
    return {
      filter: FILTERS.includes(raw.filter as LibraryFilter) ? (raw.filter as LibraryFilter) : defaults.filter,
      // 'recent' was the old name for this same title-reverse order.
      sort: rawSort === 'recent' ? 'title_desc'
        : SORT_OPTIONS.some(([key]) => key === rawSort) ? (rawSort as LibrarySort) : defaults.sort,
    };
  } catch {
    return defaults;
  }
}

/** Canonical wallpaper-type key: Rust-trimmed and case-folded. Stored types
 *  can arrive padded/cased (' Scene ', 'VIDEO') — raw equality/label lookups
 *  on them miss (and an unknown key made the label undefined, crashing
 *  search/sort on mount). */
export const canonicalWallpaperType = (type: unknown): string =>
  typeof type === 'string' ? rustTrim(type).toLowerCase() : '';

/** Display label for a (possibly padded/cased/unknown) stored type: the
 *  known label for its canonical key, else the raw type string itself. */
export const wallpaperTypeLabel = (type: unknown): string => {
  const key = canonicalWallpaperType(type);
  if (key && Object.hasOwn(WALLPAPER_TYPE_LABEL, key)) return WALLPAPER_TYPE_LABEL[key as WallpaperType];
  return typeof type === 'string' && type ? type : key;
};

/** Escape a value for a double-quoted CSS attribute selector: ids can carry
 *  CSS specials (quote, backslash, LF/CR/FF, other controls) that terminate
 *  the string or make `querySelector` throw a SyntaxError. Prefer
 *  `CSS.escape` when available; fall back to manual escaping (quote and
 *  backslash backslash-escaped, LF/CR/FF and other C0 controls as hex
 *  escapes with a space terminator). */
export const escapeCssAttributeValue = (value: unknown): string => {
  const raw = typeof value === 'string' ? value : String(value ?? '');
  try {
    const css = (globalThis as { CSS?: { escape?: unknown } }).CSS;
    if (css && typeof css.escape === 'function') return (css.escape as (v: string) => string)(raw);
  } catch { /* fall through to the manual escape */ }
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

/** `document.querySelector` that never throws: an invalid selector (however
 *  exotic the id it was built from) reads as "no match" instead of breaking
 *  the caller (flight begins, away tracking, focus recovery). */
export const safeQuerySelector = (selector: string): Element | null => {
  try { return document.querySelector(selector); } catch { return null; }
};

/** Guarded focus helpers: a throwing `document.activeElement`/`body` read
 *  or a throwing `focus()` (hostile element stub) reads as "not provably
 *  stranded on <body>" / a failed focus instead of escaping the settle,
 *  reclaim effect, or rAF frame that consulted it. Recovery only fires
 *  on a POSITIVE body verdict, and a failed retry-button focus falls
 *  back at the call site. */
const safeFocusIsBody = (): boolean => {
  try { return document.activeElement === document.body; } catch { return false; }
};
const safeFocusElement = (el: unknown): boolean => {
  try {
    if (!el || typeof (el as { focus?: unknown }).focus !== 'function') return false;
    (el as HTMLElement).focus();
    return true;
  } catch { return false; }
};
const safeIsConnectedEnabled = (el: unknown): boolean => {
  try {
    return !!el && !!(el as { isConnected?: unknown }).isConnected && !(el as { disabled?: unknown }).disabled;
  } catch { return false; }
};
/** Guarded capture-tracker reads: a throwing `document.activeElement` /
 *  `document.body` read inside a document capture handler (away/reveal/
 *  scroll-key trackers) reads as no active element / not-body instead of
 *  escaping the handler into the event dispatch. */
const safeActiveElement = (): Element | null => {
  try {
    const el: unknown = document.activeElement;
    return el instanceof Element ? el : null;
  } catch { return null; }
};
const safeIsDocumentBody = (el: unknown): boolean => {
  try { return el === document.body; } catch { return false; }
};
/** Guarded `closest`: a non-Element or a throwing `closest` reads as no
 *  match (null) instead of escaping the tracker that consulted it. */
const safeClosestElement = (el: unknown, selector: string): Element | null => {
  try { return el instanceof Element ? el.closest?.(selector) ?? null : null; } catch { return null; }
};
/** Guarded `getAttribute`: a non-Element or a throwing read reads as null. */
const safeGetAttribute = (el: unknown, name: string): string | null => {
  try { return el instanceof Element ? el.getAttribute(name) : null; } catch { return null; }
};
/** Guarded `isConnected`: a throwing read on a captured/live element reads
 *  as not connected (the live-resolution fallback then re-resolves the
 *  card) instead of escaping the tracker. */
const safeIsConnected = (el: unknown): boolean => {
  try { return !!(el as { isConnected?: unknown } | null | undefined)?.isConnected; } catch { return false; }
};
/** Guarded `contains`: a non-Node container/child or a throwing read reads
 *  as not contained instead of escaping the tracker. */
const safeContains = (container: unknown, node: unknown): boolean => {
  try { return container instanceof Node && node instanceof Node && container.contains(node); } catch { return false; }
};

/** Sanitized downloads-by-id snapshot: each map key → a plain `{ state }`
 *  read ONCE (guarded per entry), or `null` for a null/foreign/array
 *  entry. A non-object/array map (or a throwing `Object.keys`) snapshots
 *  as empty. The settle/cancelling effects and the empty-library count
 *  read ONLY this snapshot, so a hostile map/entry (throwing state
 *  getter, changing value between reads) can neither throw the effect
 *  nor abort the scan for the remaining ids. */
const sanitizedDownloadStates = (map: unknown): Map<string, { state: unknown } | null> => {
  const out = new Map<string, { state: unknown } | null>();
  try {
    if (!map || typeof map !== 'object' || Array.isArray(map)) return out;
    let keys: string[] = [];
    try { keys = Object.keys(map as Record<string, unknown>); } catch { return out; }
    for (const id of keys) {
      try {
        const entry: unknown = (map as Record<string, unknown>)[id];
        if (!entry || typeof entry !== 'object' || Array.isArray(entry)) { out.set(id, null); continue; }
        let state: unknown;
        try { state = (entry as { state?: unknown }).state; } catch { state = undefined; }
        out.set(id, { state });
      } catch { out.set(id, null); }
    }
  } catch { /* keep the collected prefix */ }
  return out;
};

/** Playlist preview snapshot: `playlistId`, `mode`, `name` and the
 *  workshop item ids are each read ONCE, guarded. A hostile playlist —
 *  any of those reads throwing, a non-object/array row, a missing/
 *  non-string id or name — is skipped wholesale (`null`); a non-array
 *  `items` reads as no item ids (the mode fallback still applies). */
const playlistPreviewSnapshot = (playlist: unknown): { playlistId: string; mode: unknown; workshopItemIds: string[] } | null => {
  try {
    if (!playlist || typeof playlist !== 'object' || Array.isArray(playlist)) return null;
    const entry = playlist as Record<string, unknown>;
    const playlistId: unknown = entry.playlistId;
    if (typeof playlistId !== 'string' || !playlistId) return null;
    const name: unknown = entry.name;
    if (typeof name !== 'string') return null;
    const mode: unknown = entry.mode;
    const rawItems: unknown = entry.items;
    const workshopItemIds: string[] = [];
    if (Array.isArray(rawItems)) {
      for (const i of rawItems) {
        try {
          if (!i || typeof i !== 'object' || Array.isArray(i)) continue;
          const kind: unknown = (i as { kind?: unknown }).kind;
          if (kind !== 'workshop') continue;
          const wid: unknown = (i as { wallpaperId?: unknown }).wallpaperId;
          if (typeof wid === 'string') workshopItemIds.push(wid);
        } catch { /* skip this item */ }
      }
    }
    return { playlistId, mode, workshopItemIds };
  } catch { return null; }
};

/** A photo row usable for a preview: a plain record (non-null, non-array
 *  object) with a string `filePath` — the one field `photoPreviewSrc`
 *  dereferences unconditionally. Anything else (null, a primitive, an
 *  array, a missing/non-string filePath, a throwing getter) reads as
 *  ABSENT, never a throw through the preview memo. */
const validPhotoPreviewRow = (photo: unknown): PhotoItem | undefined => {
  try {
    if (!photo || typeof photo !== 'object' || Array.isArray(photo)) return undefined;
    const filePath: unknown = (photo as { filePath?: unknown }).filePath;
    return typeof filePath === 'string' ? photo as PhotoItem : undefined;
  } catch { return undefined; }
};

/** Guarded playlist-name lookup for the apply toast: a non-array list,
 *  null/foreign entries, throwing getters, or a non-string name all read
 *  as the generic 'Playlist' label instead of throwing the apply before
 *  it starts. The list is read inside the guard (a throwing `playlists`
 *  getter on the snapshot must not escape either). */
const safePlaylistName = (state: { playlists?: unknown }, playlistId: string): string => {
  try {
    const playlists: unknown = state.playlists;
    if (!Array.isArray(playlists)) return 'Playlist';
    for (const p of playlists) {
      try {
        if (!p || typeof p !== 'object') continue;
        const pid: unknown = (p as { playlistId?: unknown }).playlistId;
        if (pid !== playlistId) continue;
        const name: unknown = (p as { name?: unknown }).name;
        return typeof name === 'string' && name ? name : 'Playlist';
      } catch { continue; }
    }
    return 'Playlist';
  } catch { return 'Playlist'; }
};

/** Guarded wallpaper snapshot for `apply()`: a per-entry guarded find (a
 *  non-array list, null/foreign entries, or throwing getters are skipped
 *  per entry — one bad row never aborts the find for the rest) returning a
 *  plain `{ wallpaperId, title, type }` copy read ONCE from the matching
 *  entry. Title/type degrade individually (non-string/throwing title reads
 *  'Wallpaper', type reads '') so the apply toast and the trust gate judge
 *  this one snapshot instead of re-reading the live row twice. */
const safeWallpaperSnapshot = (state: { wallpapers?: unknown }, wallpaperId: string): Pick<WallpaperItem, 'wallpaperId' | 'title' | 'type'> | undefined => {
  try {
    const list: unknown = state.wallpapers;
    if (!Array.isArray(list)) return undefined;
    for (const w of list) {
      try {
        if (!w || typeof w !== 'object') continue;
        const wid: unknown = (w as { wallpaperId?: unknown }).wallpaperId;
        if (wid !== wallpaperId) continue;
        let title: unknown;
        try { title = (w as { title?: unknown }).title; } catch { title = undefined; }
        let type: unknown;
        try { type = (w as { type?: unknown }).type; } catch { type = undefined; }
        return {
          wallpaperId,
          title: typeof title === 'string' && title ? title : 'Wallpaper',
          type: (typeof type === 'string' ? type : '') as WallpaperItem['type'],
        };
      } catch { continue; }
    }
    return undefined;
  } catch { return undefined; }
};

/** Match against title, type (id and label, singular and plural) and Workshop id. */
export function matchesLibrarySearch(w: WallpaperItem, search: string): boolean {
  if (!search) return true;
  const label = wallpaperTypeLabel(w.type);
  const canonical = canonicalWallpaperType(w.type);
  return [w.title, w.type, canonical, `${canonical}s`, label, `${label}s`, w.workshopId ?? '', w.wallpaperId]
    .some((field) => String(field ?? '').toLowerCase().includes(search));
}

/** No timestamp exists on library items, so the default order is honestly title Z–A:
 *  the backend lists titles A–Z and this reverses that order. */
export function sortLibrary(items: WallpaperItem[], sort: LibrarySort): WallpaperItem[] {
  // Backend title order (ASCII NOCASE, wallpaperId code-unit tie-break) —
  // NOT localeCompare, whose Unicode collation reorders titles the backend
  // fold puts elsewhere and breaks the A–Z/Z–A exact-reverse guarantee.
  const byName = compareWallpapers;
  const byTypeLabel = (a: WallpaperItem, b: WallpaperItem): number => {
    const aa = wallpaperTypeLabel(a.type).replace(/[A-Z]/g, (c) => c.toLowerCase());
    const bb = wallpaperTypeLabel(b.type).replace(/[A-Z]/g, (c) => c.toLowerCase());
    return aa < bb ? -1 : aa > bb ? 1 : 0;
  };
  switch (sort) {
    case 'name': return [...items].sort(byName);
    case 'size': return [...items].sort((a, b) => b.bytes - a.bytes || byName(a, b));
    case 'type': return [...items].sort((a, b) => byTypeLabel(a, b) || byName(a, b));
    // Exact reverse of the A–Z order (negated total comparator), whatever
    // order the caller handed the items in.
    default: return [...items].sort((a, b) => -byName(a, b));
  }
}

/** Library tile ids for Workshop downloads in progress. */
const DOWNLOAD_PREFIX = 'download:';

/** Download flight generations, the retry-owner record and the in-flight
 *  set live in the shared module registry (downloadFlightRegistry, also
 *  used by SteamWorkshopView — the SAME maps, not per-view copies): this
 *  view unmounts on a tab switch, so a cancel/retry begun before leaving
 *  must still recognize a dismiss (or a newer flight) begun after
 *  remounting, and a cancel begun here must recognize a dismiss on the
 *  Workshop surface — per-view/instance copies let a late settle toast
 *  spuriously and clear the shared marks a newer flight owns. The
 *  component refs below alias these registries. */

// Wallpaper/playlist entries carry ENTRY-CREATION snapshots of every field
// the tile renders (title/preview/type label/flags; playlist name/id/item
// count): renderEntry reads ONLY these plain snapshots, never the live
// store objects whose getters could throw or change between creation and
// render. The live `item`/`playlist` refs stay for identity/back-compat.
type Entry = { id: string; kind: 'photos' }
  | { id: string; kind: 'wallpaper'; item: WallpaperItem; title: string; preview: string | undefined; typeLabel: string; windowsOnly: boolean; audioReactive: boolean; favorite: boolean }
  | { id: string; kind: 'playlist'; playlist: Playlist; playlistId: string; name: string; itemCount: number }
  | { id: string; kind: 'download'; download: SteamDownloadProgress };

export const AllWallpapersView: React.FC<{
  onOpenDetails: () => void;
  onNavigate: (tab: 'workshop') => void;
}> = ({ onOpenDetails, onNavigate }) => {
  const wallpapers = useAppStore((s) => s.wallpapers);
  const playlists = useAppStore((s) => s.playlists);
  const selectPlaylist = useAppStore((s) => s.selectPlaylist);
  const photoStatus = useAppStore((s) => s.photoStatus);
  // Guarded selector: a throwing settings/skipMismatchedOrientation read
  // inside the zustand selector (which runs on every store emission) reads
  // as the default (true) instead of throwing every emission; a present
  // non-boolean likewise falls back to the default.
  const matchOrientation = useAppStore((s) => {
    try {
      const raw: unknown = (s.settings as { skipMismatchedOrientation?: unknown } | null | undefined)?.skipMismatchedOrientation;
      return typeof raw === 'boolean' ? raw : true;
    } catch { return true; }
  });
  const monitors = useAppStore((s) => s.monitors);
  const selectedMonitorId = useAppStore((s) => s.selectedMonitorId);
  const selectWallpaper = useAppStore((s) => s.selectWallpaper);
  const selectPhotoSource = useAppStore((s) => s.selectPhotoSource);
  const applyMonitorSource = useAppStore((s) => s.applyMonitorSource);
  const setWallpaperFavorite = useAppStore((s) => s.setWallpaperFavorite);
  const retryPhotoNow = useAppStore((s) => s.retryPhotoNow);
  const downloadsById = useAppStore((s) => s.downloadsById);
  const downloadWorkshopItem = useAppStore((s) => s.downloadWorkshopItem);
  const cancelWorkshopDownload = useAppStore((s) => s.cancelWorkshopDownload);
  const dismissDownload = useAppStore((s) => s.dismissDownload);
  const refreshAll = useAppStore((s) => s.refreshAll);
  // Cancelling marks live in the shared registry (WallpaperCard), like the
  // retrying downloads below: a remount mid-cancel still shows "Cancelling…"
  // and disables the duplicate cancel instead of resetting to a local set.
  const cancelling = useCancellingDownloads();
  const [prefs] = useState(loadPrefs);
  const [selectedFilter, setFilter] = useState<LibraryFilter>(prefs.filter);
  const [query, setQuery] = useState('');
  const [sort, setSort] = useState<LibrarySort>(prefs.sort);
  const [applying, setApplying] = useState<string | null>(null);
  const searchRef = useRef<HTMLInputElement>(null);
  useSlashToFocus(searchRef);
  useEffect(() => {
    try { localStorage.setItem(LIBRARY_PREFS_KEY, JSON.stringify({ filter: selectedFilter, sort })); }
    catch { /* storage unavailable: preferences just reset next launch */ }
  }, [selectedFilter, sort]);

  const deferredQuery = useDeferredValue(query);
  // Guarded collections for the first-render derivations below: a
  // non-array wallpapers/playlists/monitors list (or a hostile proxy
  // whose Array.isArray throws) snapshots as empty instead of throwing
  // `.find`/`.map`/`.length` in render. Array values pass through by
  // reference, so memo dependencies below are unchanged.
  const safeWallpapersList: WallpaperItem[] = (() => {
    try { return Array.isArray(wallpapers) ? wallpapers : []; } catch { return []; }
  })();
  const safePlaylistsList: Playlist[] = (() => {
    try { return Array.isArray(playlists) ? playlists : []; } catch { return []; }
  })();
  // Guarded length snapshot: `safePlaylistsList.length` on a hostile
  // array/proxy (throwing length getter) must read as 0 instead of
  // throwing the filter derivation/render that consults it.
  const safePlaylistsCount: number = ((): number => {
    try {
      const len: unknown = (safePlaylistsList as { length?: unknown }).length;
      return typeof len === 'number' && Number.isFinite(len) && len > 0 ? Math.floor(len) : 0;
    } catch { return 0; }
  })();
  // Guarded wallpapers length snapshot (safePlaylistsCount parity): the
  // empty-library verdict below must never read `.length` off a hostile
  // list/proxy (throwing length getter) in render.
  const safeWallpapersCount: number = ((): number => {
    try {
      const len: unknown = (safeWallpapersList as { length?: unknown }).length;
      return typeof len === 'number' && Number.isFinite(len) && len > 0 ? Math.floor(len) : 0;
    } catch { return 0; }
  })();
  // Active-monitor + monID snapshot, captured INSIDE the find: each
  // entry's monitorId is read once by the predicate — the matching
  // entry's captured string (or, when nothing matches, the fallback
  // first entry's captured string) IS activeMonitorId, with no second
  // read of the found monitor that could throw/change between the find
  // and this derivation.
  const activeMonitorSnapshot: { monitor: MonitorInfo | undefined; monitorId: string | undefined } = ((): { monitor: MonitorInfo | undefined; monitorId: string | undefined } => {
    // Captured OUTSIDE the try so the catch can pair them too: the
    // fallback monitor is the very entry captured during the scan,
    // never a second `list[0]` read (a changing/throwing index read
    // could pair the captured id with a different entry — or none).
    let capturedId: string | undefined;
    let fallbackId: string | undefined;
    let fallbackCaptured = false;
    let fallbackEntry: unknown;
    try {
      const list: unknown = monitors;
      if (!Array.isArray(list)) return { monitor: undefined, monitorId: undefined };
      const found = list.find((m) => {
        try {
          if (!m || typeof m !== 'object') return false;
          const mid: unknown = (m as { monitorId?: unknown }).monitorId;
          const midStr = typeof mid === 'string' && mid ? mid : undefined;
          if (!fallbackCaptured) { fallbackCaptured = true; fallbackId = midStr; fallbackEntry = m; }
          if (mid === selectedMonitorId) { capturedId = midStr; return true; }
          return false;
        } catch { return false; }
      });
      if (found) return { monitor: found as MonitorInfo, monitorId: capturedId };
      return { monitor: fallbackCaptured ? fallbackEntry as MonitorInfo : undefined, monitorId: fallbackCaptured ? fallbackId : undefined };
    } catch {
      return { monitor: fallbackCaptured ? fallbackEntry as MonitorInfo : undefined, monitorId: fallbackCaptured ? fallbackId : undefined };
    }
  })();
  const activeMonitor = activeMonitorSnapshot.monitor;
  const activeMonitorId: string | undefined = activeMonitorSnapshot.monitorId;
  // Guarded source snapshot (kind + identity read once into a plain copy):
  // render reads only this snapshot, never the live source object whose
  // getters could throw/change between tiles.
  const activeSource = ((): WallpaperSource | undefined => {
    try {
      const src: unknown = activeMonitor?.activeSource;
      if (!src || typeof src !== 'object' || Array.isArray(src)) return undefined;
      const kind: unknown = (src as { kind?: unknown }).kind;
      if (kind === 'photo_api' || kind === 'none') return { kind };
      if (kind === 'workshop') {
        const id: unknown = (src as { wallpaperId?: unknown }).wallpaperId;
        return typeof id === 'string' && id ? { kind, wallpaperId: id } : undefined;
      }
      if (kind === 'playlist') {
        const id: unknown = (src as { playlistId?: unknown }).playlistId;
        return typeof id === 'string' && id ? { kind, playlistId: id } : undefined;
      }
      return undefined;
    } catch { return undefined; }
  })();
  // Guarded snapshot booleans for the offline notice below: a throwing
  // photoStatus/offline/isRefilling read reads as false (no notice, retry
  // enabled) instead of throwing the render.
  const photoOffline = ((): boolean => {
    try { return photoStatus?.offline === true; } catch { return false; }
  })();
  const photoRefilling = ((): boolean => {
    try { return photoStatus?.isRefilling === true; } catch { return false; }
  })();
  const currentPhoto = (() => {
    try {
      const byMonitor = photoStatus?.currentPhotoByMonitor;
      return activeMonitorId && byMonitor && Object.hasOwn(byMonitor, activeMonitorId) ? byMonitor[activeMonitorId] ?? null : null;
    } catch { return null; }
  })();
  // Preview rows are validated before `photoPreviewSrc` (which dereferences
  // `filePath` unconditionally): a malformed current entry reads as absent
  // and falls through to the queue, and malformed queue rows are filtered
  // out BEFORE the orientation filter (which destructures width/height
  // per row) so a later valid row still supplies the preview.
  const photoPreview = useMemo(() => {
    // The valid-current check AND its `photoPreviewSrc` read sit inside the
    // try: a changing/throwing `filePath` getter on the second read must
    // degrade to no preview, never throw the memo.
    try {
      const validCurrent = validPhotoPreviewRow(currentPhoto);
      if (validCurrent) return photoPreviewSrc(validCurrent);
      const rawQueue: unknown = ((): unknown => {
        try { return photoStatus?.unusedQueue; } catch { return undefined; }
      })();
      const queue = Array.isArray(rawQueue)
        ? rawQueue.flatMap((entry) => { const valid = validPhotoPreviewRow(entry); return valid ? [valid] : []; })
        : [];
      // Guarded snapshot fields, NO `{ ...photoStatus }` spread: a spread
      // reads every enumerable own field of the live status (one throwing
      // getter anywhere — even on a field nobody consumes — would throw
      // the memo, and hostile fields would be copied verbatim).
      // offlinePhotosForDisplay reads only `unusedQueue`, so the snapshot
      // carries exactly that one plain field.
      const sanitizedStatus = photoStatus ? ({ unusedQueue: queue } as PhotoStatus) : photoStatus;
      const displayQueue = offlinePhotosForDisplay(sanitizedStatus, activeMonitor, matchOrientation);
      const firstValid = Array.isArray(displayQueue)
        ? displayQueue.map((entry) => validPhotoPreviewRow(entry)).find((entry) => entry !== undefined)
        : undefined;
      return firstValid ? photoPreviewSrc(firstValid) : undefined;
    } catch { return undefined; }
  }, [currentPhoto, photoStatus, activeMonitor, matchOrientation]);
  /** A playlist tile shows its first wallpaper, or the current photo for photo-only lists. */
  const playlistPreviews = useMemo(() => {
    const map = new Map<string, string | undefined>();
    // One id→item index for the whole memo (was a `wallpapers.find` per
    // playlist item: O(playlists × items × wallpapers) on every change).
    // Guarded build: a non-array list snapshots as empty, and each
    // entry's wallpaperId is read once per entry — a null/throwing entry
    // is skipped instead of throwing the memo.
    const byId = new Map<string, WallpaperItem>();
    // Outer iterator guard: a hostile list iterator (throwing after some
    // entries) keeps the collected prefix instead of throwing the memo.
    try {
      for (const w of safeWallpapersList) {
        try {
          if (!w || typeof w !== 'object') continue;
          const wid: unknown = (w as { wallpaperId?: unknown }).wallpaperId;
          if (typeof wid === 'string') byId.set(wid, w);
        } catch { /* skip this entry */ }
      }
    } catch { /* keep the collected prefix */ }
    try {
    for (const playlist of safePlaylistsList) {
      // Snapshot guard: items/mode/id/name/item ids read once; a hostile
      // playlist (any throwing read) is skipped wholesale.
      const snap = playlistPreviewSnapshot(playlist);
      if (!snap) continue;
      // First usable workshop item: skip missing wallpapers and ones with
      // no preview (a throwing preview read skips that item only).
      let preview: string | null | undefined;
      for (const wid of snap.workshopItemIds) {
        try {
          preview = wallpaperPreviewSrc(byId.get(wid));
        } catch { preview = undefined; }
        if (preview) break;
      }
      // The photo fallback is only for photo-only playlists: a workshop or
      // mixed playlist whose items are missing shows the placeholder.
      map.set(snap.playlistId, preview ?? (snap.mode === 'photos_only' ? photoPreview : undefined));
    }
    } catch { /* hostile iterator: keep the collected prefix */ }
    return map;
  }, [playlists, wallpapers, photoPreview]);
  const installedTypes = useMemo(() => {
    const out = new Set<string>();
    // Outer iterator guard: a throwing list iterator keeps the prefix.
    try {
      for (const w of safeWallpapersList) {
        try {
          const type: unknown = (w as { type?: unknown } | null | undefined)?.type;
          out.add(canonicalWallpaperType(type));
        } catch { /* skip this entry */ }
      }
    } catch { /* keep the collected prefix */ }
    return out;
  }, [wallpapers]);
  // Segmented options include the STORED filter value even when no entry
  // matches it right now (a type not installed yet, playlists not loaded):
  // a missing option would leave NO button pressed while the stored
  // selection says otherwise. The stored type joins in canonical order.
  const filters = useMemo(() => TYPE_FILTERS.filter(([type]) => installedTypes.has(type) || type === canonicalWallpaperType(selectedFilter)), [installedTypes, selectedFilter]);
  // Selection normalized through the same canonical key as installed types,
  // so a padded/cased stored selection still matches its installed entries.
  const normalizedSelectedFilter = canonicalWallpaperType(selectedFilter) as LibraryFilter;
  const filter = normalizedSelectedFilter === 'all' || normalizedSelectedFilter === 'favorites' || (normalizedSelectedFilter === 'playlists' && safePlaylistsCount > 0) || installedTypes.has(normalizedSelectedFilter as WallpaperType) ? normalizedSelectedFilter : 'all';
  // Mirror for async settles: a favorite write settling after a filter
  // switch must judge the CURRENT filter, not the click-time one.
  const filterRef = useRef(filter);
  filterRef.current = filter;
  // Per-wallpaper away tracking for favorite settles below (mirrors the
  // cards' own star away flags): a pointer/wheel/keyboard-scroll/focus move
  // outside THAT wallpaper's card during its write cancels its parent search
  // recovery — keyed by wallpaper id, so one wallpaper's flight/away record
  // never pairs with another's settle. The card element is captured at
  // initiation (null when initiation had no card focus: then any card counts
  // as inside). Away entries are reset at the next initiation for that id.
  const favoriteAwayRef = useRef<Map<string, boolean>>(new Map());
  const favoriteInFlightRef = useRef<Set<string>>(new Set());
  const favoriteCardElRef = useRef<Map<string, Element | null>>(new Map());
  // Per-wallpaper favorite flight generation: a settle whose deferred rAF
  // cleanup is still pending must not delete a NEWER flight's records (or
  // reclaim focus for it) when its frame finally runs.
  const favoriteSeqRef = useRef(0);
  const favoriteFlightSeqByIdRef = useRef(new Map<string, number>());
  // Focus-caused reveal-scroll tracking for the favorite tracker below
  // (like the download tracker's landing/user-scroll seq): a scroll is
  // a reveal (exempt) only when it immediately follows focus landing in
  // that wallpaper's card with no intervening user scroll input FOR
  // THAT CARD. Without it, the reveal scroll after focus returns to
  // the card during a favorite write marked the flight away and lost
  // the settle's search recovery.
  const favoriteCardFocusLandingAtRef = useRef(new Map<string, number>());
  const favoriteCardFocusLandingSeqRef = useRef(new Map<string, number>());
  const favoriteUserScrollSeqByIdRef = useRef(new Map<string, number>());
  const favoriteRevealSeqRef = useRef(0);
  const noteFavoriteCardFocusLanding = (id: string) => {
    const seq = ++favoriteRevealSeqRef.current;
    favoriteCardFocusLandingSeqRef.current.set(id, seq);
    favoriteCardFocusLandingAtRef.current.set(id, Date.now());
  };
  // Latest pointerdown-inside-card per wallpaper id (root pointer capture
  // below): a WKWebView star click never focuses, so at favorite initiation
  // activeElement may be <body> (or an unrelated earlier focus) and only
  // this record proves the press landed in that wallpaper's card. Recorded
  // on every root pointerdown, not only for flights already in progress.
  const favoritePointerCardRef = useRef(new Map<string, Element>());
  useEffect(() => {
    // Live-card resolution: the card element captured at initiation goes
    // stale when the virtualized grid remounts the tile (a new DOM node
    // for the same wallpaper) — events inside the REMOUNTED card must
    // read as inside, not away. Resolve the event's own card root from
    // the target and refresh the captured element when its identity
    // (data-wallpaper-id / data-workshop-id) matches this flight.
    const insideCardFor = (id: string, target: EventTarget | null): boolean => {
      if (!(target instanceof Element)) return false;
      const card = safeClosestElement(target, '.wallpaper-card');
      if (card) {
        const cid = safeGetAttribute(card, 'data-wallpaper-id') ?? safeGetAttribute(card, 'data-workshop-id');
        if (cid === id) { favoriteCardElRef.current.set(id, card); return true; }
        // A different card: inside only under the null-initiation
        // fallback (no card was captured for this flight).
        return favoriteCardElRef.current.get(id) == null;
      }
      // Stale captured element (virtualized remount replaced the node):
      // refresh it from the live card for this id before deciding.
      let cardEl = favoriteCardElRef.current.get(id);
      if (cardEl && !safeIsConnected(cardEl)) {
        const escaped = escapeCssAttributeValue(id);
        const live = safeQuerySelector(`.wallpaper-card[data-wallpaper-id="${escaped}"], .wallpaper-card[data-workshop-id="${escaped}"]`);
        if (live) { favoriteCardElRef.current.set(id, live); cardEl = live; }
      }
      return safeIsConnected(cardEl) && safeContains(cardEl, target);
    };
    // Reveal-scroll for THIS wallpaper's card — focus-caused only (like
    // the download tracker's isRevealScrollFor): a recent focus landing
    // in this card, no user scroll input for this card since that
    // landing, and focus in the card / the scroll target is its
    // scroller ancestor. A deliberate wheel/touch/keyboard scroll away
    // produces exactly the scroller-contains-card shape; the user-scroll
    // seq (bumped in onAway/onScrollKey) keeps its away record instead
    // of the following scroll deleting it.
    const isRevealScrollForFavorite = (id: string, target: EventTarget | null): boolean => {
      const landingAt = favoriteCardFocusLandingAtRef.current.get(id);
      const landingSeq = favoriteCardFocusLandingSeqRef.current.get(id);
      if (landingAt === undefined || landingSeq === undefined) return false;
      if (Date.now() - landingAt > 1000) return false;
      if ((favoriteUserScrollSeqByIdRef.current.get(id) ?? 0) > landingSeq) return false;
      const activeEl = safeActiveElement();
      const activeCard = safeClosestElement(activeEl, '.wallpaper-card');
      const activeCardId = safeGetAttribute(activeCard, 'data-wallpaper-id') ?? safeGetAttribute(activeCard, 'data-workshop-id');
      if (activeCard && (activeCardId === id || activeCardId === null)) return true;
      if (!(target instanceof Node)) return false;
      let cardEl = favoriteCardElRef.current.get(id) ?? null;
      if (!cardEl || !safeIsConnected(cardEl)) {
        const escaped = escapeCssAttributeValue(id);
        cardEl = safeQuerySelector(`.wallpaper-card[data-wallpaper-id="${escaped}"], .wallpaper-card[data-workshop-id="${escaped}"]`);
        if (cardEl) favoriteCardElRef.current.set(id, cardEl);
      }
      return safeContains(target, cardEl);
    };
    const onAway = (event: Event) => {
      for (const id of favoriteInFlightRef.current) {
        const inside = insideCardFor(id, event.target);
        // User scroll input outside this card invalidates its reveal claim.
        if (!inside && (event.type === 'wheel' || event.type === 'touchmove' || event.type === 'pointerdown')) {
          favoriteUserScrollSeqByIdRef.current.set(id, ++favoriteRevealSeqRef.current);
        }
        if (inside) {
          favoriteAwayRef.current.set(id, false);
          if (event.type === 'pointerdown') noteFavoriteCardFocusLanding(id);
        } else if (event.type === 'scroll' && isRevealScrollForFavorite(id, event.target)) {
          favoriteAwayRef.current.set(id, false);
        } else {
          favoriteAwayRef.current.set(id, true);
        }
      }
    };
    const onScrollKey = (event: Event) => {
      const key = (event as KeyboardEvent).key;
      if (key !== 'ArrowLeft' && key !== 'ArrowRight' && key !== 'ArrowUp' && key !== 'ArrowDown'
        && key !== 'PageDown' && key !== 'PageUp' && key !== 'Home' && key !== 'End' && key !== ' ' && key !== 'Spacebar') return;
      // Keyboard scroll is user scroll input, like wheel/touch above:
      // bump the per-flight user-scroll seq so the scroll it produces
      // next cannot pass the reveal test (download-tracker parity).
      const activeEl = safeActiveElement();
      const bodyAway = safeIsDocumentBody(activeEl) && safeIsDocumentBody(event.target);
      if (!bodyAway) {
        for (const id of favoriteInFlightRef.current) {
          const activeCard = safeClosestElement(activeEl, '.wallpaper-card');
          const activeCardId = safeGetAttribute(activeCard, 'data-wallpaper-id') ?? safeGetAttribute(activeCard, 'data-workshop-id');
          const thisCardFocused = !!activeCard && (activeCardId === id || activeCardId === null);
          const targetInThisCard = insideCardFor(id, event.target);
          let scrollerHasCard = false;
          if (!thisCardFocused && !targetInThisCard) {
            let cardEl = favoriteCardElRef.current.get(id) ?? null;
            if (!cardEl || !safeIsConnected(cardEl)) {
              const escaped = escapeCssAttributeValue(id);
              cardEl = safeQuerySelector(`.wallpaper-card[data-wallpaper-id="${escaped}"], .wallpaper-card[data-workshop-id="${escaped}"]`);
              if (cardEl) favoriteCardElRef.current.set(id, cardEl);
            }
            const hasCard = (el: EventTarget | null): boolean =>
              !safeIsDocumentBody(el) && safeContains(el, cardEl);
            scrollerHasCard = hasCard(event.target) || hasCard(activeEl);
          }
          if (!thisCardFocused && !targetInThisCard && !scrollerHasCard) continue;
          favoriteUserScrollSeqByIdRef.current.set(id, ++favoriteRevealSeqRef.current);
        }
        return;
      }
      for (const id of favoriteInFlightRef.current) {
        favoriteUserScrollSeqByIdRef.current.set(id, ++favoriteRevealSeqRef.current);
      }
      onAway(event);
    };
    const onFocusIn = (event: FocusEvent) => {
      for (const id of favoriteInFlightRef.current) {
        const inside = insideCardFor(id, event.target);
        favoriteAwayRef.current.set(id, !inside);
        // Focus landing in this card mints its reveal claim: the scroll
        // the browser fires to reveal the newly focused card is exempt.
        if (inside) noteFavoriteCardFocusLanding(id);
      }
    };
    document.addEventListener('pointerdown', onAway, true);
    document.addEventListener('wheel', onAway, true);
    // Touch-scroll / page-scroll away, like wheel-away (WallpaperCard treats
    // scroll as away too): a scroll outside the card during the write cancels
    // the settle's search recovery.
    document.addEventListener('touchmove', onAway, true);
    document.addEventListener('scroll', onAway, true);
    document.addEventListener('keydown', onScrollKey, true);
    document.addEventListener('focusin', onFocusIn, true);
    return () => {
      document.removeEventListener('pointerdown', onAway, true);
      document.removeEventListener('wheel', onAway, true);
      document.removeEventListener('touchmove', onAway, true);
      document.removeEventListener('scroll', onAway, true);
      document.removeEventListener('keydown', onScrollKey, true);
      document.removeEventListener('focusin', onFocusIn, true);
    };
  }, []);
  const search = deferredQuery.trim().toLowerCase();
  const favoriteCount = useMemo(() => {
    let count = 0;
    // Outer iterator guard: a throwing list iterator keeps the prefix.
    try {
      for (const w of safeWallpapersList) {
        try {
          if ((w as { isFavorite?: unknown } | null | undefined)?.isFavorite === true) count += 1;
        } catch { /* skip this entry */ }
      }
    } catch { /* keep the collected prefix */ }
    return count;
  }, [wallpapers]);

  // The sorted wallpaper/playlist/photos entries do not depend on download progress, so
  // they are memoized separately from the downloads overlay (which changes every percent).
  const baseEntries = useMemo<Entry[]>(() => {
    // Per-entry guarded predicate on the guarded collection: a
    // null/foreign entry or a throwing field getter in the filter/search
    // reads skips that entry instead of throwing the whole derivation.
    // Outer iterator guard: a hostile list iterator throwing mid-filter
    // degrades to no matches instead of throwing the memo.
    let matching: WallpaperItem[];
    try {
      matching = filter === 'playlists' ? [] : safeWallpapersList.filter((w) => {
        try {
          if (!w || typeof w !== 'object' || Array.isArray(w)) return false;
          const isFav: unknown = (w as { isFavorite?: unknown }).isFavorite;
          const wtype: unknown = (w as { type?: unknown }).type;
          return (filter === 'all' || (filter === 'favorites' ? isFav === true : canonicalWallpaperType(wtype) === filter)) && matchesLibrarySearch(w, search);
        } catch { return false; }
      });
    } catch { matching = []; }
    let sorted: WallpaperItem[];
    try { sorted = sortLibrary(matching, sort); } catch { sorted = matching; }
    // Entry-creation snapshot: entries WITHOUT a usable id (non-string/
    // empty wallpaperId) are SKIPPED (never a bogus undefined tile key), and
    // every rendered field is read ONCE here into the plain snapshot
    // renderEntry consumes — title/type label/flags string/boolean-guarded,
    // preview via a guarded wallpaperPreviewSrc (a throwing preview read
    // degrades that field, not the entry). Outer try also guards a hostile
    // iterator over `sorted`.
    const list: Entry[] = ((): Entry[] => {
      const out: Entry[] = [];
      try {
        for (const item of sorted) {
          try {
            if (!item || typeof item !== 'object' || Array.isArray(item)) continue;
            const record = item as unknown as Record<string, unknown>;
            const readField = (field: string): unknown => {
              try { return record[field]; } catch { return undefined; }
            };
            const wid: unknown = readField('wallpaperId');
            if (typeof wid !== 'string' || !wid) continue;
            const titleRaw: unknown = readField('title');
            const typeRaw: unknown = readField('type');
            // Preview from SNAPSHOT fields only: wallpaperPreviewSrc
            // re-reads previewPath/wallpaperId/bytes on the live row —
            // capture them once here (string/finite-guarded) and hand
            // it a plain copy, never the live item.
            const previewPathRaw: unknown = readField('previewPath');
            const bytesRaw: unknown = readField('bytes');
            let preview: string | undefined;
            try {
              preview = wallpaperPreviewSrc({
                wallpaperId: wid,
                previewPath: typeof previewPathRaw === 'string' ? previewPathRaw : '',
                bytes: typeof bytesRaw === 'number' && Number.isFinite(bytesRaw) ? bytesRaw : 0,
              });
            } catch { preview = undefined; }
            out.push({
              id: wid,
              kind: 'wallpaper' as const,
              item,
              title: typeof titleRaw === 'string' ? titleRaw : '',
              preview,
              typeLabel: wallpaperTypeLabel(typeRaw),
              windowsOnly: readField('windowsOnly') === true,
              audioReactive: readField('audioReactive') === true,
              favorite: readField('isFavorite') === true,
            });
          } catch { /* skip this entry */ }
        }
      } catch { /* hostile iterator: keep the collected prefix */ }
      return out;
    })();
    // Playlists sit right after Photography, so they are easy to set like any wallpaper.
    if (filter === 'all' || filter === 'playlists') {
      // Shape-guard malformed rows: a null/non-object playlist, a
      // non-string `name`, or any throwing read is skipped (never
      // `.toLowerCase()`d blindly); name/id are snapshotted once each.
      const lists: Entry[] = [];
      // Outer iterator guard: a throwing list iterator keeps the prefix.
      try {
        for (const playlist of safePlaylistsList) {
          try {
            if (!playlist || typeof playlist !== 'object' || Array.isArray(playlist)) continue;
            const pname: unknown = (playlist as { name?: unknown }).name;
            if (typeof pname !== 'string') continue;
            if (search && !(pname.toLowerCase().includes(search) || 'playlist'.includes(search) || 'playlists'.includes(search))) continue;
            // Skip entries without a usable string id (never a bogus
            // 'playlist:' tile key), and snapshot name/id/item-count once
            // for renderEntry.
            const pid: unknown = (playlist as { playlistId?: unknown }).playlistId;
            if (typeof pid !== 'string' || !pid) continue;
            let itemCount = 0;
            try {
              const itemsRaw: unknown = (playlist as { items?: unknown }).items;
              itemCount = Array.isArray(itemsRaw) ? itemsRaw.length : 0;
            } catch { itemCount = 0; }
            lists.push({ id: PLAYLIST_PREFIX + pid, kind: 'playlist', playlist, playlistId: pid, name: pname, itemCount });
          } catch { /* skip this playlist */ }
        }
      } catch { /* hostile iterator: keep the collected prefix */ }
      list.unshift(...lists);
    }
    if (filter === 'all' && 'ian truong photography photos'.includes(search)) list.unshift({ id: PHOTOS_ID, kind: 'photos' });
    return list;
  }, [wallpapers, playlists, filter, search, sort]);

  const entries = useMemo<Entry[]>(() => {
    if (filter !== 'all') return baseEntries;
    // Downloads still running (or failed) come first among the wallpapers, grayed out.
    // Sanitized snapshots (SteamWorkshopView twin): ONLY downloading/error
    // entries render a live card (completed/cancelled/unknown are terminal),
    // each entry is snapshotted field-by-field with string fallbacks before
    // DownloadCard ever sees it — a null/non-object map or entry, a throwing
    // getter, a non-string workshopId (skipped: it cannot key a card), or a
    // duplicate workshopId degrades/skips per entry instead of throwing the
    // render or feeding a non-string title/error child into the card.
    const downloads: Entry[] = (() => {
      const out: Entry[] = [];
      const seen = new Set<string>();
      let values: unknown[] = [];
      try {
        const map: unknown = downloadsById;
        if (map && typeof map === 'object' && !Array.isArray(map)) {
          try { values = Object.values(map as Record<string, unknown>); } catch { values = []; }
        }
      } catch { values = []; }
      for (const raw of values) {
        try {
          if (!raw || typeof raw !== 'object') continue;
          const entry = raw as Record<string, unknown>;
          const readField = (field: string): unknown => {
            try { return entry[field]; } catch { return undefined; }
          };
          const state: unknown = readField('state');
          if (state !== 'downloading' && state !== 'error') continue;
          const workshopId: unknown = readField('workshopId');
          if (typeof workshopId !== 'string' || !workshopId || seen.has(workshopId)) continue;
          const title: unknown = readField('title');
          const titleText = typeof title === 'string' ? title : '';
          if (search && !titleText.toLowerCase().includes(search) && !workshopId.includes(search)) continue;
          seen.add(workshopId);
          const error: unknown = readField('error');
          const pct: unknown = readField('progressPercent');
          const previewUrl: unknown = readField('previewUrl');
          out.push({
            id: DOWNLOAD_PREFIX + workshopId,
            kind: 'download',
            download: {
              workshopId,
              title: titleText,
              state,
              error: typeof error === 'string' ? error : '',
              progressPercent: typeof pct === 'number' && Number.isFinite(pct) ? Math.max(0, Math.min(100, pct)) : 0,
              ...(typeof previewUrl === 'string' ? { previewUrl } : {}),
            },
          });
        } catch { /* skip this entry */ }
      }
      return out;
    })();
    if (downloads.length === 0) return baseEntries;
    const prefixEnd = baseEntries.findIndex((e) => e.kind === 'wallpaper');
    const at = prefixEnd === -1 ? baseEntries.length : prefixEnd;
    return [...baseEntries.slice(0, at), ...downloads, ...baseEntries.slice(at)];
  }, [baseEntries, downloadsById, filter, search]);

  // A download card's focused Cancel/Retry button is replaced when its state
  // flips (downloading→failed swaps in Retry/Dismiss; retry→downloading swaps
  // back to Cancel): that unmount drops focus to <body>. Recover to search,
  // like Dismiss does, when a tracked download transitions or disappears.
  const prevDownloadsRef = useRef<Map<string, { state: unknown } | null>>(new Map());
  // Whether focus was last inside a DownloadCard (tracked on root focus
  // capture below): the transition recovery may only reclaim focus lost
  // from a download card, never steal it back from wherever the user went.
  const downloadCardHadFocusRef = useRef(false);
  // Settle-time snapshots for recoverDownloadFocus's deferred frames,
  // PER FLIGHT keyed by workshop id (like the away map below): minted when
  // a settle schedules its recovery and cleared by any away move after
  // that scheduling (the flight itself is already ended by then, so such
  // a move never reaches the per-id away map). A single shared snapshot
  // let flight A's frame pass on flight B's later re-mint despite an away
  // move during A. Focusin is exempt — a focusin+blur is how a
  // disable-drop is experienced/simulated, per the tracker note below;
  // pointer/wheel/touch/scroll/keyboard moves clear it.
  const downloadSettleHadFocusByIdRef = useRef(new Map<string, boolean>());
  // The download card that last held focus (by workshop id): the
  // prev-downloads settle recovery below consults the SETTLING download's
  // per-id away record and this focus identity, not the global had-focus
  // alone — a settle for card A while card B's cancel/retry is mid-flight
  // must not yank focus to search out from under B.
  const focusedDownloadIdRef = useRef<string | null>(null);
  // Recovery rights end on any move away from the download cards: a
  // pointerdown/wheel on a non-focusable element outside fires no focusin,
  // and a focusin outside the root never reaches the capture below — both
  // would otherwise leave a stale had-focus that a later settle steals back.
  // Pointer/wheel away during a cancel/retry flight (separate from the
  // had-focus record's focusin clearing): cancels that settle's recovery.
  // PER-FLIGHT records keyed by workshop id (mirroring favoriteAwayRef
  // above): a single shared flag reset by every initiation erased another
  // flight's recorded away, letting its settle steal focus back. The card
  // element is captured at initiation (null when initiation had no card
  // focus: then any download card counts as inside); away entries survive
  // until the next initiation for that id resets them, because the
  // deferred rAF recovery reads them after the flight cleanup.
  const downloadAwayByIdRef = useRef(new Map<string, boolean>());
  const downloadInFlightRef = useRef(sharedDownloadInFlight);
  const downloadCardElRef = useRef(new Map<string, Element | null>());
  // Per-download flight generation (mirroring SteamWorkshopView): a
  // dismiss that handles a still-pending cancel/retry bumps it, so the
  // late settle can tell its flight was already handled and suppress its
  // duplicate toast/recovery and its clear of a NEWER flight's mark.
  const downloadFlightGenRef = useRef(sharedDownloadFlightGen);
  const downloadDismissHandledGenRef = useRef(sharedDownloadDismissHandledGen);
  // Focus-caused reveal-scroll tracking for awayIfOutside below: a scroll
  // is a reveal (exempt) only when it immediately follows focus landing
  // in that flight's card with no intervening user scroll input (wheel /
  // touchmove / an outside press such as a scrollbar drag) FOR THAT CARD.
  // Landing time + a monotonic sequence (per card) distinguish the
  // focus-driven scroll the browser fires on tab-to-button from a
  // deliberate wheel/touch/scrollbar scroll whose target merely contains
  // the card — the latter must keep its away record instead of having
  // the following scroll event delete it and steal focus back at settle.
  const downloadCardFocusLandingAtRef = useRef(new Map<string, number>());
  const downloadCardFocusLandingSeqRef = useRef(new Map<string, number>());
  const downloadUserScrollSeqByIdRef = useRef(new Map<string, number>());
  const downloadRevealSeqRef = useRef(0);
  const noteDownloadCardFocusLanding = (id: string) => {
    const seq = ++downloadRevealSeqRef.current;
    downloadCardFocusLandingSeqRef.current.set(id, seq);
    downloadCardFocusLandingAtRef.current.set(id, Date.now());
  };
  useEffect(() => {
    const insideDownloadCard = (target: EventTarget | null) =>
      !!safeClosestElement(target, '.wallpaper-card.is-downloading');
    // Live card for an id (a captured element goes stale on remount):
    // resolve it from the DOM before trusting the captured reference.
    const liveCardForId = (id: string): Element | null => {
      const escaped = escapeCssAttributeValue(id);
      return safeQuerySelector(`.wallpaper-card.is-downloading[data-workshop-id="${escaped}"], .wallpaper-card[data-workshop-id="${escaped}"], .wallpaper-card[data-wallpaper-id="${escaped}"]`);
    };
    // Remount seeding for shared in-flight ids (SteamWorkshopView parity):
    // a flight begun on a previous mount lives in the shared in-flight
    // set, but this instance's card map starts empty — seed each one's
    // captured card from the live DOM so away tracking keys on its real
    // card instead of ever falling back to "any card is inside".
    for (const id of downloadInFlightRef.current) {
      if (downloadCardElRef.current.get(id) != null) continue;
      const live = liveCardForId(id);
      if (live) downloadCardElRef.current.set(id, live);
    }
    const clearIfOutside = (event: Event) => {
      // Reveal-scroll exemption: tabbing to a below-fold Cancel makes the
      // browser scroll its scroller to reveal the button — a scroll event
      // whose target is that scroller ancestor (never inside the card)
      // while focus sits in the card. Treating it as an away move wiped
      // the had-focus refs before the activation could read them. Only a
      // scroll while focus is outside every download card clears: exempt
      // when the active element is in a download card, or when the scroll
      // target is the scroller ancestor of the last-focused card.
      if (event.type === 'scroll') {
        const activeEl = safeActiveElement();
        const activeCard = safeClosestElement(activeEl, '.wallpaper-card.is-downloading');
        if (activeCard) return;
        const focusedId = focusedDownloadIdRef.current;
        if (focusedId) {
          let focusedCard = downloadCardElRef.current.get(focusedId) ?? null;
          if (!focusedCard || !safeIsConnected(focusedCard)) {
            const escaped = escapeCssAttributeValue(focusedId);
            focusedCard = safeQuerySelector(`.wallpaper-card.is-downloading[data-workshop-id="${escaped}"]`);
          }
          if (safeContains(event.target, focusedCard)) return;
        }
      }
      if (!insideDownloadCard(event.target)) {
        downloadCardHadFocusRef.current = false;
        focusedDownloadIdRef.current = null;
        if (event.type !== 'focusin') downloadSettleHadFocusByIdRef.current.clear();
        return;
      }
      // Returning to the card via a POINTERDOWN inside it (a mouse press
      // on a non-focusable part, or a WKWebView button click that never
      // focuses) fires no focusin: re-establish the had-focus/focused-id
      // records and clear the stale away entry here, keyed by the LIVE
      // card the event landed in (refreshing the captured element) —
      // like the Steam twin. Wheel/touchmove must NOT mint these records:
      // merely scrolling with the cursor over a card while focus sits on
      // <body> would let a later completion steal focus to search.
      // (Wheel/touch OUTSIDE still clear above, and awayIfOutside still
      // reads an in-card wheel/touch as a return for flights already
      // tracking that card.)
      if (event.type === 'pointerdown' && event.target instanceof Element) {
        const card = safeClosestElement(event.target, '.wallpaper-card.is-downloading');
        const id = safeGetAttribute(card, 'data-workshop-id');
        if (card && id) {
          downloadCardHadFocusRef.current = true;
          focusedDownloadIdRef.current = id;
          downloadCardElRef.current.set(id, card);
          downloadAwayByIdRef.current.delete(id);
          noteDownloadCardFocusLanding(id);
        }
      }
    };
    // Live-card resolution (see the favorite tracker above): resolve the
    // event's own card root and refresh the captured element on identity
    // match, so a remounted (virtualized) card's in-card events read as
    // inside rather than away.
    const insideCardFor = (id: string, target: EventTarget | null): boolean => {
      if (!(target instanceof Element)) return false;
      const card = safeClosestElement(target, '.wallpaper-card');
      if (card) {
        const cid = safeGetAttribute(card, 'data-workshop-id') ?? safeGetAttribute(card, 'data-wallpaper-id');
        if (cid === id) { downloadCardElRef.current.set(id, card); return true; }
        // A different IDENTIFIED card is outside this flight — resolved
        // event-target-first, before any capture fallback: for a shared
        // flight begun on a previous mount this instance captured no card
        // (its per-instance maps start empty), so the null fallback would
        // read EVERY other card as inside this flight and poison its away
        // record/recovery. Live-resolve this flight's own card now
        // (seeding the capture for later events): present here, the event
        // is in another card; absent, this flight's card is not on this
        // surface at all — either way it is not inside this flight's card.
        if (cid !== null) {
          const live = liveCardForId(id);
          if (live) downloadCardElRef.current.set(id, live);
          return false;
        }
        // An ID-LESS card cannot be attributed by dataset: live-resolve
        // this flight's own card first (SteamWorkshopView twin) — when one
        // exists on this surface the id-less event card is a different
        // card, never inside; only when no live card for this id exists at
        // all does the null-initiation fallback (no card captured) count
        // it inside.
        const live = liveCardForId(id);
        if (live) { downloadCardElRef.current.set(id, live); return false; }
        return downloadCardElRef.current.get(id) == null;
      }
      // Stale captured element (virtualized remount): refresh from the
      // live card for this id before deciding.
      let cardEl = downloadCardElRef.current.get(id);
      if (cardEl && !safeIsConnected(cardEl)) {
        const live = liveCardForId(id);
        if (live) { downloadCardElRef.current.set(id, live); cardEl = live; }
      }
      return safeIsConnected(cardEl) && safeContains(cardEl, target);
    };
    // Reveal-scroll for THIS flight's card — FOCUS-CAUSED only: tabbing
    // to a below-fold Cancel/Retry makes the browser scroll its scroller
    // (the event target, never inside the card) to reveal the button
    // while focus sits in the card, immediately following the focus
    // landing there. Like clearIfOutside's exemption above, such a
    // scroll is not an away move for that flight. A scroll whose target
    // merely CONTAINS the card is not enough: a deliberate
    // wheel/touch/scrollbar scroll away during the flight produces
    // exactly that shape, and exempting it deleted the away record the
    // wheel had just set, stealing focus back at settle. So a reveal
    // requires (a) a recent focus landing in THIS card, (b) no user
    // scroll input for this card since that landing (recorded per-id in
    // awayIfOutside below), and (c) the active-card / scroller-ancestor
    // containment the old branch checked.
    const isRevealScrollFor = (id: string, target: EventTarget | null): boolean => {
      const landingAt = downloadCardFocusLandingAtRef.current.get(id);
      const landingSeq = downloadCardFocusLandingSeqRef.current.get(id);
      if (landingAt === undefined || landingSeq === undefined) return false;
      if (Date.now() - landingAt > 1000) return false;
      if ((downloadUserScrollSeqByIdRef.current.get(id) ?? 0) > landingSeq) return false;
      const activeEl = safeActiveElement();
      const activeCard = safeClosestElement(activeEl, '.wallpaper-card.is-downloading');
      const activeCardId = safeGetAttribute(activeCard, 'data-workshop-id');
      if (activeCard && (activeCardId === id || activeCardId === null)) return true;
      if (!(target instanceof Node)) return false;
      let cardEl = downloadCardElRef.current.get(id) ?? null;
      if (!cardEl || !safeIsConnected(cardEl)) {
        const escaped = escapeCssAttributeValue(id);
        cardEl = safeQuerySelector(`.wallpaper-card.is-downloading[data-workshop-id="${escaped}"]`);
      }
      return safeContains(target, cardEl);
    };
    const awayIfOutside = (event: Event) => {
      for (const id of downloadInFlightRef.current) {
        const inside = insideCardFor(id, event.target);
        // User scroll input OUTSIDE this flight's card (a wheel/touch
        // over the scroller or elsewhere, a press on the scrollbar)
        // invalidates any focus-landing reveal claim for this card: the
        // scroll event that input produces next is user-initiated, not
        // focus-caused, and must keep the away record it sets here.
        if (!inside && (event.type === 'wheel' || event.type === 'touchmove' || event.type === 'pointerdown')) {
          downloadUserScrollSeqByIdRef.current.set(id, ++downloadRevealSeqRef.current);
        }
        // An event INSIDE this flight's live card is a return, not an
        // away: clear any stale away record from a prior flight instead
        // of only ever setting it.
        if (inside) downloadAwayByIdRef.current.delete(id);
        else if (event.type === 'scroll' && isRevealScrollFor(id, event.target)) downloadAwayByIdRef.current.delete(id);
        else downloadAwayByIdRef.current.set(id, true);
      }
    };
    // NOTE: focusin deliberately does NOT mark away (only clears the
    // had-focus record): a focusin+blur is how a disable-drop is simulated
    // / experienced, and marking it away would cancel the very recovery
    // the settle exists to perform. Pointer/wheel/touch/scroll/keyboard
    // moves are the away signals here.
    // Keyboard scroll away (focus lost to <body>) ends the download cards'
    // recovery rights too, like pointer/wheel-away above.
    const onScrollKey = (event: Event) => {
      const key = (event as KeyboardEvent).key;
      if (key !== 'ArrowLeft' && key !== 'ArrowRight' && key !== 'ArrowUp' && key !== 'ArrowDown'
        && key !== 'PageDown' && key !== 'PageUp' && key !== 'Home' && key !== 'End' && key !== ' ' && key !== 'Spacebar') return;
      // Keyboard scroll is user scroll input, like wheel/touch above: bump
      // the per-flight user-scroll seq so the scroll event it produces next
      // cannot pass the focus-landing reveal test and delete the away
      // record — for a flight card focused (or its scroller focused/
      // receiving the key), and for the body-away path below (which sets
      // away here but never bumped the seq, so the following scroll within
      // 1s of a focus landing deleted it again).
      const activeEl = safeActiveElement();
      const bodyAway = safeIsDocumentBody(activeEl) && safeIsDocumentBody(event.target);
      for (const id of downloadInFlightRef.current) {
        if (!bodyAway) {
          const activeCard = safeClosestElement(activeEl, '.wallpaper-card.is-downloading');
          const activeCardId = safeGetAttribute(activeCard, 'data-workshop-id');
          const thisCardFocused = !!activeCard && (activeCardId === id || activeCardId === null);
          const targetInThisCard = insideCardFor(id, event.target);
          let scrollerHasCard = false;
          if (!thisCardFocused && !targetInThisCard) {
            let cardEl = downloadCardElRef.current.get(id) ?? null;
            if (!cardEl || !safeIsConnected(cardEl)) {
              const escaped = escapeCssAttributeValue(id);
              cardEl = safeQuerySelector(`.wallpaper-card.is-downloading[data-workshop-id="${escaped}"]`);
              if (cardEl) downloadCardElRef.current.set(id, cardEl);
            }
            const hasCard = (el: EventTarget | null): boolean =>
              !safeIsDocumentBody(el) && safeContains(el, cardEl);
            scrollerHasCard = hasCard(event.target) || hasCard(activeEl);
          }
          if (!thisCardFocused && !targetInThisCard && !scrollerHasCard) continue;
        }
        downloadUserScrollSeqByIdRef.current.set(id, ++downloadRevealSeqRef.current);
      }
      if (!safeFocusIsBody() && !safeIsDocumentBody(event.target)) return;
      clearIfOutside(event);
      awayIfOutside(event);
    };
    document.addEventListener('pointerdown', clearIfOutside, true);
    document.addEventListener('pointerdown', awayIfOutside, true);
    document.addEventListener('wheel', clearIfOutside, true);
    document.addEventListener('wheel', awayIfOutside, true);
    // Touch-scroll / page-scroll away ends the download cards' recovery
    // rights and cancels a cancel/retry flight's recovery, like wheel.
    document.addEventListener('touchmove', clearIfOutside, true);
    document.addEventListener('touchmove', awayIfOutside, true);
    document.addEventListener('scroll', clearIfOutside, true);
    document.addEventListener('scroll', awayIfOutside, true);
    document.addEventListener('keydown', onScrollKey, true);
    // A focus return to a download card clears THAT card's stale away
    // record from a prior flight: without it, a later natural completion
    // reads the retained away flag and strands focus on <body>.
    const onDownloadFocusIn = (event: Event) => {
      clearIfOutside(event);
      const cardEl = safeClosestElement(event.target, '.wallpaper-card.is-downloading');
      const id = safeGetAttribute(cardEl, 'data-workshop-id');
      if (id) {
        downloadAwayByIdRef.current.delete(id);
        if (cardEl) downloadCardElRef.current.set(id, cardEl);
        noteDownloadCardFocusLanding(id);
      }
    };
    document.addEventListener('focusin', onDownloadFocusIn, true);
    return () => {
      document.removeEventListener('pointerdown', clearIfOutside, true);
      document.removeEventListener('pointerdown', awayIfOutside, true);
      document.removeEventListener('wheel', clearIfOutside, true);
      document.removeEventListener('wheel', awayIfOutside, true);
      document.removeEventListener('touchmove', clearIfOutside, true);
      document.removeEventListener('touchmove', awayIfOutside, true);
      document.removeEventListener('scroll', clearIfOutside, true);
      document.removeEventListener('scroll', awayIfOutside, true);
      document.removeEventListener('keydown', onScrollKey, true);
      document.removeEventListener('focusin', onDownloadFocusIn, true);
    };
  }, []);
  useEffect(() => {
    const prev = prevDownloadsRef.current;
    // Sanitized snapshot states only: a corrupt downloadsById (null/non-
    // object map, null/foreign entries, throwing state getters) reads as
    // undefined state per entry through ONE guarded snapshot of the
    // current map (the previous run's snapshot is retained in the ref),
    // never a live re-read of the hostile map.
    const currentStates = sanitizedDownloadStates(downloadsById);
    const settlingIds = [...prev.keys()].filter((id) => currentStates.get(id)?.state !== prev.get(id)?.state);
    prevDownloadsRef.current = currentStates;
    // Per-id settle recovery: only the settling download's own away record
    // and focus identity count — another card's in-flight cancel/retry the
    // user is still with blocks this settle's reclaim (its own settle owns
    // the recovery), mirroring SteamWorkshopView's DownloadsList.
    const eligible = settlingIds.some((id) => {
      if (downloadAwayByIdRef.current.get(id)) return false;
      let focusedId = focusedDownloadIdRef.current;
      // Validate the focused id is still a mounted card: completed (or
      // gone) downloads have no card (the DownloadCard unmount clear below
      // normally handles this, but a settle in the same commit as the
      // unmount must not let the stale id block another card's recovery).
      const focusedEntry = focusedId ? currentStates.get(focusedId) : undefined;
      if (focusedId && focusedId !== id && (!focusedEntry || focusedEntry.state === 'completed'
        || !safeQuerySelector(`.wallpaper-card[data-workshop-id="${escapeCssAttributeValue(focusedId)}"]`))) {
        focusedDownloadIdRef.current = null;
        focusedId = null;
      }
      if (focusedId && focusedId !== id) return false;
      for (const other of downloadInFlightRef.current) {
        if (!settlingIds.includes(other) && !downloadAwayByIdRef.current.get(other)) return false;
      }
      return true;
    });
    if (eligible && downloadCardHadFocusRef.current && safeFocusIsBody()) {
      downloadCardHadFocusRef.current = false;
      focusedDownloadIdRef.current = null;
      safeFocusElement(searchRef.current);
    }
  }, [downloadsById]);
  // A finished or cancelled download forgets its "Cancelling…" mark (in the
  // shared registry, so a remounted view converges on the same marks).
  // State comes from the same sanitized snapshot (one guarded read per
  // entry), never a live map re-read.
  useEffect(() => {
    const currentStates = sanitizedDownloadStates(downloadsById);
    let cancellingIds: string[] = [];
    try { cancellingIds = [...getCancellingDownloadsSnapshot()]; } catch { cancellingIds = []; }
    for (const id of cancellingIds) {
      let state: unknown;
      try { state = currentStates.get(id)?.state; } catch { state = undefined; }
      if (state !== 'downloading') clearDownloadCancelling(id);
    }
  }, [downloadsById]);
  // Disabling a focused Cancel/Retry button (cancelling/retrying marks) drops
  // focus to <body>; when the settle re-enables it (not-found / rejected /
  // pre-progress failures never touch downloadsById, so the effect above does
  // not fire) recovery must land on search instead of staying lost.
  const recoverDownloadFocus = useCallback((hadFocusAtInitiation: boolean, workshopId?: string) => {
    // Initiation guard: only recover when focus was actually in a download
    // card at the moment the action STARTED (captured by the caller); the
    // settle-time ref reading would miss the disable-drop itself, which
    // clears the record. A pointer/wheel away during THIS flight (per-id
    // record) cancels; another flight's away/initiation must not pair here.
    if (!hadFocusAtInitiation) return;
    // Re-establish the records at SETTLE time (the initiation capture is the
    // snapshot): a focusin-outside + blur before the settle is how a
    // disable-drop is experienced/simulated and must not cancel recovery,
    // while pointer/wheel away before the settle is already in the per-id
    // away map below. Away trackers clear the settle record again on any
    // move AFTER this scheduling, which is what the frame-time recheck
    // distinguishes.
    downloadCardHadFocusRef.current = true;
    const settleKey = workshopId ?? '';
    downloadSettleHadFocusByIdRef.current.set(settleKey, true);
    // Clearing the minted records on an early return: the settle-time mint
    // above re-established them, so an away-blocked frame must not leave
    // them set — a stale true would pair with a later unrelated settle
    // (the transition effect's gate) and steal focus to search. The global
    // had-focus record is only cleared when it still belongs to this
    // flight (no other card has since claimed focus).
    const clearMinted = () => {
      try { downloadSettleHadFocusByIdRef.current.delete(settleKey); } catch { /* guarded */ }
      try {
        if (workshopId === undefined || focusedDownloadIdRef.current === null || focusedDownloadIdRef.current === workshopId) {
          downloadCardHadFocusRef.current = false;
        }
      } catch { /* guarded */ }
    };
    requestAnimationFrame(() => {
      // Whole frame guarded with clearMinted in finally: a throwing frame
      // read (getState/downloadsById entry state/activeElement) must not
      // strand this flight's minted records to pair with a later settle.
      try {
      // Recheck THIS flight's had-focus snapshot AT FRAME TIME: call sites
      // end the flight right after scheduling, so an away move before this
      // frame no longer lands in the per-id away map — it only clears the
      // settle snapshot — and another flight's settle re-minting its own
      // snapshot must not resurrect this one.
      let settleHad = false;
      try { settleHad = !!downloadSettleHadFocusByIdRef.current.get(settleKey); } catch { settleHad = false; }
      if (!settleHad) { clearMinted(); return; }
      try { downloadSettleHadFocusByIdRef.current.delete(settleKey); } catch { /* guarded */ }
      let awayNow = false;
      try { awayNow = workshopId !== undefined && !!downloadAwayByIdRef.current.get(workshopId); } catch { awayNow = false; }
      if (awayNow) { clearMinted(); return; }
      // Same focused-id / other-in-flight guard as the transition effect
      // above: this flight's settle for card A must not steal focus while
      // the user is mid-flight on card B (B's own settle owns that
      // recovery). A focused id whose card is no longer mounted is stale
      // and does not block; a merely-focused (not in-flight) other card
      // whose focus was blurred away does not block either — the
      // initiation capture for THIS flight already accounted for it, and
      // focus is back on <body> for this settle to reclaim.
      if (workshopId !== undefined) {
        let focusedId: string | null = null;
        try { focusedId = focusedDownloadIdRef.current; } catch { focusedId = null; }
        if (focusedId && focusedId !== workshopId) {
          // Guarded frame reads: a throwing getState, a null/foreign
          // downloads map, or a throwing entry/state getter reads as a
          // stale (unmounted) focused card instead of throwing the frame.
          let stale = false;
          try {
            let downloadsNow: Record<string, unknown> = {};
            try {
              const rawMap: unknown = useAppStore.getState().downloadsById;
              if (rawMap && typeof rawMap === 'object') downloadsNow = rawMap as Record<string, unknown>;
            } catch { downloadsNow = {}; }
            let entryState: unknown;
            let entryExists = false;
            try {
              const entry: unknown = downloadsNow[focusedId];
              entryExists = !!entry;
              if (entry && typeof entry === 'object') {
                try { entryState = (entry as { state?: unknown }).state; } catch { entryState = undefined; }
              }
            } catch { entryExists = false; }
            let escaped = '';
            try { escaped = escapeCssAttributeValue(focusedId); } catch { escaped = ''; }
            stale = !entryExists || entryState === 'completed'
              || !safeQuerySelector(`.wallpaper-card[data-workshop-id="${escaped}"]`);
          } catch { stale = true; }
          if (stale) {
            try { focusedDownloadIdRef.current = null; } catch { /* guarded */ }
            focusedId = null;
          }
        }
        let focusedBlocks = false;
        try {
          focusedBlocks = !!focusedId && focusedId !== workshopId
            && downloadInFlightRef.current.has(focusedId)
            && !downloadAwayByIdRef.current.get(focusedId);
        } catch { focusedBlocks = false; }
        if (focusedBlocks) { clearMinted(); return; }
        let otherBlocks = false;
        try {
          for (const other of downloadInFlightRef.current) {
            if (other !== workshopId && !downloadAwayByIdRef.current.get(other)) { otherBlocks = true; break; }
          }
        } catch { otherBlocks = false; }
        if (otherBlocks) { clearMinted(); return; }
      }
      let activeIsBody = false;
      try { activeIsBody = document.activeElement === document.body; } catch { activeIsBody = false; }
      if (activeIsBody) {
        try { searchRef.current?.focus(); } catch { /* guarded */ }
      }
      } finally {
        clearMinted();
      }
    });
  }, []);
  // Begin tracking one flight: reset ONLY this id's away record and capture
  // its card element (the focused element's download card, if initiation
  // had card focus).
  const beginDownloadFlight = useCallback((workshopId: string) => {
    downloadFlightGenRef.current.set(workshopId, (downloadFlightGenRef.current.get(workshopId) ?? 0) + 1);
    downloadDismissHandledGenRef.current.delete(workshopId);
    // Card lookup is best-effort: even if deriving/resolving the card
    // throws (exotic id, hostile DOM), the flight must still begin so the
    // caller proceeds to mark Cancelling (cancel) / Retrying (retry) and
    // run the backend action — a throwing lookup must never strand the
    // flight unregistered with no mark.
    try {
      // Recorded pointer capture FIRST: a connected existing card wins
      // without touching activeElement at all (a throwing/hostile DOM
      // read must not lose it). In WKWebView the initiating click never
      // focuses, so the activeElement-derived card is null and
      // overwriting with it would lose the pointerdown card (the null
      // fallback then reads EVERY card as inside this flight). A stale
      // detached capture still enables the live-resolution refresh in
      // insideCardFor.
      let existing: Element | null = null;
      try { existing = downloadCardElRef.current.get(workshopId) ?? null; } catch { existing = null; }
      let existingConnected = false;
      try { existingConnected = !!existing?.isConnected; } catch { existingConnected = false; }
      if (existingConnected && existing) {
        try { downloadCardElRef.current.set(workshopId, existing); } catch { /* guarded */ }
      } else {
        // Guarded activeElement derivation: a throwing read/closest
        // degrades to no derived card (live resolution still runs).
        const derived = safeClosestElement(safeActiveElement(), '.wallpaper-card.is-downloading');
        // Only THIS card (or an id-less card) may be derived from the active
        // element — a dispatched activation for this id while focus sits in
        // ANOTHER card must not point this flight at that other card. When
        // the capture is null (shared flight from a previous mount) or stale,
        // live-resolve this flight's own card from the DOM (Steam parity).
        const derivedId = safeGetAttribute(derived, 'data-workshop-id') ?? safeGetAttribute(derived, 'data-wallpaper-id') ?? null;
        const derivedForThis = derived && (derivedId === workshopId || derivedId === null) ? derived : null;
        const escaped = escapeCssAttributeValue(workshopId);
        const live = safeQuerySelector(`.wallpaper-card.is-downloading[data-workshop-id="${escaped}"], .wallpaper-card[data-workshop-id="${escaped}"], .wallpaper-card[data-wallpaper-id="${escaped}"]`);
        try {
          downloadCardElRef.current.set(workshopId,
            (derivedForThis ?? live ?? existing) as Element);
        } catch { /* guarded */ }
      }
    } catch { /* lookup failed: fall through to flight registration */ }
    downloadAwayByIdRef.current.delete(workshopId);
    downloadInFlightRef.current.add(workshopId);
  }, []);
  const endDownloadFlight = useCallback((workshopId: string) => {
    downloadInFlightRef.current.delete(workshopId);
    downloadCardElRef.current.delete(workshopId);
    // The away entry intentionally survives until the next initiation for
    // this id resets it: the deferred rAF recovery reads it after cleanup.
  }, []);
  // Had-focus at activation, ground-truthed like dismissDownloadCard
  // below: the global downloadCardHadFocusRef alone is cleared by the
  // away tracker on a wheel/touch outside even while keyboard focus
  // stayed in the card, so initiating Cancel/Retry from it alone reads
  // false and recoverDownloadFocus early-returns, stranding focus on
  // <body>. The active element inside a download card at click time is
  // proof regardless of that record (the dismiss twin's any-card
  // check); the pointerdown/focus record for THIS card covers
  // WKWebView clicks that never focus. Establishing the record here
  // also lets the away tracker cancel recovery on any genuine move
  // away during the flight.
  //
  // Focused-id / card-element establishment is this-card-scoped (the
  // Steam twin's resolution): a dispatched activation for A while focus
  // sits in B must not overwrite the focused id to A — B's own flight /
  // transition recovery keys on that identity, and overwriting it
  // blocked B — nor point A's captured element at B's card. When B is
  // itself in flight (and not away), A's initiation mints nothing at
  // all: B owns the coming recovery. When B is merely focused (no
  // flight), the any-card ground truth still mints A's had-focus
  // boolean (the dispatched-click recovery the away-reset tests pin),
  // but the focused id stays B's and A's element refreshes from A's
  // own live card.
  const hadFocusInDownloadCardAtActivation = useCallback((workshopId: string): boolean => {
    // Recorded proof FIRST: a recorded had-focus for THIS card mints
    // the recovery without touching activeElement at all (a hostile
    // DOM / throwing closest must not discard it — the whole-body
    // catch used to return false even with recorded proof standing).
    let recordedForThisCard = false;
    try { recordedForThisCard = !!downloadCardHadFocusRef.current && focusedDownloadIdRef.current === workshopId; } catch { recordedForThisCard = false; }
    const refreshLiveCardEl = () => {
      try {
        const escaped = escapeCssAttributeValue(workshopId);
        const live = safeQuerySelector(`.wallpaper-card.is-downloading[data-workshop-id="${escaped}"]`);
        if (live) downloadCardElRef.current.set(workshopId, live);
      } catch { /* guarded */ }
    };
    if (recordedForThisCard) {
      try {
        downloadCardHadFocusRef.current = true;
        focusedDownloadIdRef.current = workshopId;
      } catch { /* guarded */ }
      refreshLiveCardEl();
      return true;
    }
    // Guarded activeElement derivation: a throwing read/closest/
    // getAttribute reads as no active proof (never escapes, and there
    // is no recorded proof left to lose at this point).
    let activeCard: Element | null = null;
    let activeCardId: string | null = null;
    try {
      activeCard = safeClosestElement(safeActiveElement(), '.wallpaper-card.is-downloading');
      activeCardId = safeGetAttribute(activeCard, 'data-workshop-id');
    } catch { activeCard = null; activeCardId = null; }
    const insideThisCard = !!activeCard && (activeCardId === workshopId || activeCardId === null);
    const refreshThisCardEl = () => {
      if (insideThisCard && activeCard) {
        try { downloadCardElRef.current.set(workshopId, activeCard); } catch { /* guarded */ }
        return;
      }
      refreshLiveCardEl();
    };
    try {
      if (insideThisCard) {
        downloadCardHadFocusRef.current = true;
        focusedDownloadIdRef.current = workshopId;
        refreshThisCardEl();
        return true;
      }
      if (activeCard) {
        refreshThisCardEl();
        if (activeCardId && downloadInFlightRef.current.has(activeCardId) && !downloadAwayByIdRef.current.get(activeCardId)) return false;
        downloadCardHadFocusRef.current = true;
        return true;
      }
      return false;
    } catch { return false; }
  }, []);
  const cancelDownload = useCallback((workshopId: string) => {
    // Shared registry: a cancel already in flight (from either surface, or
    // before a remount) disables the duplicate instead of re-cancelling.
    if (isDownloadCancelling(workshopId)) return;
    const hadFocusAtInitiation = hadFocusInDownloadCardAtActivation(workshopId);
    // A retry flight for this download may already be tracked in this view:
    // the cancel shares that flight record, so beginning a fresh one here
    // must not erase its recorded away state.
    const retryFlightShared = downloadInFlightRef.current.has(workshopId) && isDownloadRetrying(workshopId);
    if (!retryFlightShared) beginDownloadFlight(workshopId);
    markDownloadCancelling(workshopId);
    // The cancel ack must not end a flight a still-pending retry owns: away
    // moves after the ack would stop being recorded, and the retry settle
    // would then steal focus back. The retry's own settle ends the flight.
    // A dismiss that handled this settle while the cancel was pending
    // bumps the flight generation: suppress the late toast/recovery and
    // never clear a NEWER flight's cancelling mark from this settle.
    const flightGen = downloadFlightGenRef.current.get(workshopId) ?? 0;
    const dismissHandledThisSettle = () => downloadFlightGenRef.current.get(workshopId) !== flightGen;
    const endFlightUnlessRetrying = () => {
      if (isDownloadRetrying(workshopId)) return;
      // End only the flight this settle owns: its own generation, or the
      // generation a dismiss bumped to when it handled this settle. A
      // newer flight begun after that dismissal owns the record now.
      const genNow = downloadFlightGenRef.current.get(workshopId) ?? 0;
      if (genNow === flightGen || genNow === downloadDismissHandledGenRef.current.get(workshopId)) {
        endDownloadFlight(workshopId);
      }
    };
    // Promise-normalize (synchronous call preserved): a synchronous throw
    // lands in the catch below instead of escaping the click with the
    // Cancelling… mark stranded.
    let cancelPromise: Promise<boolean>;
    try { cancelPromise = Promise.resolve(cancelWorkshopDownload(workshopId)); }
    catch (err) { cancelPromise = Promise.reject(err); }
    void cancelPromise
      .then((found) => {
        if (found) {
          // SteamWorkshopView parity: a cancel begun DURING a retry shared
          // that retry's flight, so this settle defers the flight-end to
          // the retry, which must be able to end it — that requires this
          // settle to clear the cancelling mark ITSELF (dismiss-guarded:
          // a dismiss that handled this settle owns any newer mark),
          // not leave it for the downloadsById effect. An ordinary cancel
          // keeps the mark until the cancelled progress lands.
          if (retryFlightShared && !dismissHandledThisSettle()) clearDownloadCancelling(workshopId);
          endFlightUnlessRetrying(); return;
        }
        if (dismissHandledThisSettle()) { endFlightUnlessRetrying(); return; }
        clearDownloadCancelling(workshopId);
        toast.info('That download is not running yet. Try again in a moment.');
        recoverDownloadFocus(hadFocusAtInitiation, workshopId);
        endFlightUnlessRetrying();
      })
      .catch((e) => {
        if (dismissHandledThisSettle()) { endFlightUnlessRetrying(); return; }
        clearDownloadCancelling(workshopId);
        toast.error(e, 'Could not cancel the download');
        recoverDownloadFocus(hadFocusAtInitiation, workshopId);
        endFlightUnlessRetrying();
      });
  }, [cancelWorkshopDownload, recoverDownloadFocus, beginDownloadFlight, endDownloadFlight, hadFocusInDownloadCardAtActivation]);
  // Shared with the Workshop view's Downloads list (one registry keyed by
  // workshop id): a retry started on either surface disables both, and a
  // remount mid-retry still sees (and later clears) the mark.
  const retryingDownloads = useRetryingDownloads();
  const retryDownload = useCallback((workshopId: string) => {
    if (isDownloadRetrying(workshopId)) return;
    const hadFocusAtInitiation = hadFocusInDownloadCardAtActivation(workshopId);
    // Symmetric with cancelDownload above: a still-tracked cancelling
    // flight for this download owns the away record — beginning a fresh
    // flight here must not erase it.
    const cancelFlightShared = downloadInFlightRef.current.has(workshopId) && isDownloadCancelling(workshopId);
    // Snapshot the cancelling mark at retry start: a cancel begun DURING
    // this retry (the card swaps to downloading and its Cancel shows while
    // the retry promise is still pending) owns the mark/flight at settle —
    // this settle must not clear either (see the finally below).
    const cancellingAtRetryStart = isDownloadCancelling(workshopId);
    if (!cancelFlightShared) beginDownloadFlight(workshopId);
    markDownloadRetrying(workshopId);
    // Same generation guard as cancel: a dismiss that handled this
    // settle already recovered focus — don't re-mint it, and don't clear
    // a newer flight's retrying mark from this late settle.
    const flightGen = downloadFlightGenRef.current.get(workshopId) ?? 0;
    // Shared retry-owner record (SteamWorkshopView parity): a settle
    // superseded by a cancel begun in a fresh instance must still clear
    // the shared mark when no newer retry owns it.
    sharedDownloadRetryOwnerGen.set(workshopId, flightGen);
    // Promise-normalize (synchronous call preserved): a synchronous throw
    // lands in catch/finally below instead of stranding the Retrying… mark.
    let retryPromise: Promise<void>;
    try { retryPromise = Promise.resolve(downloadWorkshopItem(workshopId)); }
    catch (err) { retryPromise = Promise.reject(err); }
    void retryPromise
      .catch((e) => {
        const genNow = downloadFlightGenRef.current.get(workshopId) ?? 0;
        // ANY generation change supersedes this settle (a dismiss-handled
        // generation, or a newer flight begun after it): a superseded
        // retry must never toast over the flight that replaced it.
        const superseded = genNow !== flightGen;
        // Guarded cancel check: a hostile error value (throwing
        // message/toString) reads as not-a-cancel instead of escaping
        // the catch (the finally below still runs either way).
        const cancelErr = ((): boolean => { try { return isCancelMessage(e) === true; } catch { return false; } })();
        if (!superseded && !cancelErr) toast.error(e, 'Download failed');
      })
      .finally(() => {
        const genNow = downloadFlightGenRef.current.get(workshopId) ?? 0;
        const ownsFlight = genNow === flightGen
          || genNow === downloadDismissHandledGenRef.current.get(workshopId);
        const retryOwnerGen = sharedDownloadRetryOwnerGen.get(workshopId);
        const supersededByCancel = genNow !== flightGen
          && isDownloadCancelling(workshopId)
          && (retryOwnerGen === flightGen || retryOwnerGen === undefined);
        if (ownsFlight || retryOwnerGen === flightGen || supersededByCancel) {
          clearDownloadRetrying(workshopId);
          if (retryOwnerGen === flightGen) sharedDownloadRetryOwnerGen.delete(workshopId);
        }
        if (genNow === flightGen) recoverDownloadFocus(hadFocusAtInitiation, workshopId);
        // Mutual-deferral guard: when THIS settle owns the flight, clear
        // the cancelling mark synchronously BEFORE the end-flight check
        // below. The cancel settle (found-running) defers its flight-end
        // to this retry while the retrying mark stands, and its cancelling
        // mark is normally cleared by the downloadsById effect — but a
        // retry that rejects before that effect fires (no state change, or
        // the view unmounted) would then defer to a cancel that already
        // settled, stranding the shared in-flight record (and the
        // "Cancelling…" mark) forever. Owning the flight (generation
        // unchanged, or the dismiss-handled generation) means no newer
        // flight owns that mark, so this settle ends the shared record
        // itself; a superseded settle (ownsFlight false) leaves both the
        // mark and the flight to the newer cancel, as before.
        const cancelBegunDuringRetry = !cancellingAtRetryStart && isDownloadCancelling(workshopId);
        if (ownsFlight && !cancelBegunDuringRetry) clearDownloadCancelling(workshopId);
        if (!isDownloadCancelling(workshopId) && ownsFlight && !cancelBegunDuringRetry) endDownloadFlight(workshopId);
      });
  }, [downloadWorkshopItem, recoverDownloadFocus, beginDownloadFlight, endDownloadFlight, hadFocusInDownloadCardAtActivation]);

  const applySeq = useRef(0);
  const apply = useCallback(async (id: string) => {
    if (!activeMonitorId) return;
    // Clicks are never blocked: the newest one wins, and older ones finish silently.
    const seq = ++applySeq.current;
    setApplying(id);
    // Title/source derivation INSIDE the try: a throwing playlist/wallpaper
    // lookup (foreign store shape — null list, throwing getter) must land
    // in the catch below and still clear `applying` in the finally,
    // instead of escaping before the try and stranding the Apply button
    // on its applying state forever.
    let title = 'Wallpaper';
    try {
      const st = useAppStore.getState();
      const playlistId = id.startsWith(PLAYLIST_PREFIX) ? id.slice(PLAYLIST_PREFIX.length) : null;
      // One guarded snapshot for title + trust (per-entry guarded find):
      // a throwing/foreign row earlier in the list must not abort the find
      // for the matching row, and the toast/trust gate judge the same
      // plain {wallpaperId,title,type} copy (no second live find/read).
      const wallpaperSnap = id === PHOTOS_ID || playlistId ? undefined : safeWallpaperSnapshot(st, id);
      title = id === PHOTOS_ID ? 'Photography'
        : playlistId ? `playlist “${safePlaylistName(st, playlistId)}”`
          : wallpaperSnap?.title ?? 'Wallpaper';
      const source: WallpaperSource = id === PHOTOS_ID ? { kind: 'photo_api' }
        : playlistId ? { kind: 'playlist', playlistId } : { kind: 'workshop', wallpaperId: id };
      if (wallpaperSnap && isApplicationWallpaperType(wallpaperSnap.type) && !await ensureApplicationTrusted(wallpaperSnap)) {
        if (seq === applySeq.current) toast.info(`“${wallpaperSnap.title}” was not run — it needs your trust first.`);
        return;
      }
      // A newer click may have won while the trust check was in flight:
      // re-read the sequence immediately before invoking the apply (the
      // backend call inside the store), so only the newest click applies.
      if (seq !== applySeq.current) return;
      await applyMonitorSource(activeMonitorId, source);
      if (seq === applySeq.current) toast.success(`Now showing ${title}`);
    } catch (err) { if (seq === applySeq.current) toast.error(err, `Could not set ${title}`); }
    finally { if (seq === applySeq.current) setApplying(null); }
  }, [activeMonitorId, applyMonitorSource]);
  const select = useCallback((id: string) => {
    if (id === PHOTOS_ID) selectPhotoSource();
    else if (id.startsWith(PLAYLIST_PREFIX)) selectPlaylist(id.slice(PLAYLIST_PREFIX.length));
    else selectWallpaper(id);
  }, [selectPhotoSource, selectPlaylist, selectWallpaper]);
  const details = useCallback((id: string) => {
    // Guarded select (SteamWorkshopView details twin): a synchronous
    // throw from select (hostile id/store action) must not strand the
    // click without its drawer — the drawer still opens. The open
    // itself is likewise contained.
    try { select(id); } catch { /* guarded: drawer still opens below */ }
    try { onOpenDetails(); } catch { /* guarded */ }
  }, [select, onOpenDetails]);
  const favorite = useCallback((id: string, next: boolean) => {
    // Had-focus initiation guard (mirrors the download recovery): only a
    // settle whose initiation actually had focus inside a card may reclaim
    // lost focus — a programmatic/unfocused initiation must not steal it.
    // DOM derivation guarded as a whole: a hostile/throwing DOM read
    // (activeElement/closest/getAttribute, a throwing pointer-record
    // element) must read as "no focus proof" — the flight below still
    // registers and the write still runs (its settle just recovers no
    // focus), instead of the throw escaping before either happens.
    let cardEl: Element | null = null;
    // Pointer proof FIRST: WKWebView star clicks never focus, so the
    // card this wallpaper's latest root pointerdown landed in (recorded
    // by refreshLiveCardEls whether or not a flight existed yet) is
    // proof on its own — deriving it must not touch activeElement (a
    // throwing activeElement/closest read used to discard it via the
    // catch below). A recorded element whose live card id names
    // ANOTHER wallpaper is stale proof for this id (a move to that
    // other card supersedes it — see refreshLiveCardEls) and is ignored.
    let pointerCardEl: Element | null = null;
    try {
      const recordedPointerEl = favoritePointerCardRef.current.get(id) ?? null;
      const pointerCardId = safeGetAttribute(recordedPointerEl, 'data-wallpaper-id') ?? safeGetAttribute(recordedPointerEl, 'data-workshop-id') ?? null;
      pointerCardEl = recordedPointerEl && (pointerCardId === id || pointerCardId === null) ? recordedPointerEl : null;
    } catch { pointerCardEl = null; }
    if (pointerCardEl) {
      cardEl = pointerCardEl;
    } else {
      // Guarded activeElement derivation (no pointer proof to lose):
      // a throwing read/closest/getAttribute reads as no active proof.
      try {
        const activeCardEl = safeClosestElement(safeActiveElement(), '.wallpaper-card');
        // This-card scoping: an active element inside ANOTHER wallpaper's card
        // is not focus proof for THIS wallpaper (a dispatched activation for A
        // while focus sits in B must not mint A's recovery or point A's flight
        // at B's card). An id-less card cannot be attributed, so it still counts.
        const activeCardId = safeGetAttribute(activeCardEl, 'data-wallpaper-id') ?? safeGetAttribute(activeCardEl, 'data-workshop-id') ?? null;
        cardEl = activeCardEl && (activeCardId === id || activeCardId === null) ? activeCardEl : null;
      } catch { cardEl = null; }
    }
    const hadFocusAtInitiation = !!cardEl;
    // New write cycle for THIS wallpaper: a stale away record from before it
    // must not block this settle's recovery (away moves DURING the flight
    // set it again, keyed by id in the tracker above).
    favoriteAwayRef.current.delete(id);
    favoriteInFlightRef.current.add(id);
    favoriteCardElRef.current.set(id, cardEl);
    const flightSeq = ++favoriteSeqRef.current;
    favoriteFlightSeqByIdRef.current.set(id, flightSeq);
    const settleCleanup = () => {
      // A newer flight for this wallpaper owns the in-flight records now.
      if (favoriteFlightSeqByIdRef.current.get(id) !== flightSeq) return;
      favoriteFlightSeqByIdRef.current.delete(id);
      favoriteInFlightRef.current.delete(id);
      favoriteCardElRef.current.delete(id);
      // The away entry intentionally survives until the next initiation for
      // this id resets it: the deferred rAF recovery below reads it after
      // this cleanup has run.
    };
    // Promise-normalize (synchronous call preserved): a synchronous throw
    // lands in the rejection leg below (toast + settle cleanup) instead
    // of escaping the caller.
    let favoritePromise: Promise<void>;
    try { favoritePromise = Promise.resolve(setWallpaperFavorite(id, next)); }
    catch (err) { favoritePromise = Promise.reject(err); }
    return favoritePromise.then(
      () => {
        toast.success(next ? 'Added to favorites' : 'Removed from favorites');
        // Un-starring under the Favorites filter unmounts the focused card: move
        // focus to the search box instead of dropping it on <body> — but only
        // reclaim focus actually lost to <body>, never steal it from wherever
        // the user has since put it (same body-only guard as the failure path),
        // and only when the CURRENT filter (at settle time) is Favorites.
        // Deferred one frame so the CARD's pending clears first and its star
        // refocus wins when the card survives; away-aware (per-wallpaper
        // tracking above) so a click/scroll away during the flight is respected.
        if (hadFocusAtInitiation && !next && filterRef.current === 'favorites') {
          // Delay the in-flight cleanup until after this frame's away check:
          // removing the id now would stop the tracker from recording an
          // away move between settle and frame, and this recovery would
          // steal focus back. A superseded flight's frame does nothing.
          requestAnimationFrame(() => {
            if (favoriteFlightSeqByIdRef.current.get(id) !== flightSeq) return;
            const away = favoriteAwayRef.current.get(id);
            settleCleanup();
            if (safeFocusIsBody() && !away) safeFocusElement(searchRef.current);
          });
        } else {
          settleCleanup();
        }
      },
      (err) => {
        toast.error(err, 'Could not update favorites');
        // If the failed update cost the card its focus, land on search, not
        // <body> — deferred for the same card-first/away reasons as above,
        // and only when focus was in a card at initiation. Cleanup is
        // likewise deferred until after the frame's away check (above).
        if (hadFocusAtInitiation) {
          requestAnimationFrame(() => {
            if (favoriteFlightSeqByIdRef.current.get(id) !== flightSeq) return;
            const away = favoriteAwayRef.current.get(id);
            settleCleanup();
            if (safeFocusIsBody() && !away) safeFocusElement(searchRef.current);
          });
        } else {
          settleCleanup();
        }
      },
    );
  }, [setWallpaperFavorite]);
  // Dismissing a download card unmounts its focused button: land on the
  // search box only when focus was inside the card being dismissed (and
  // was actually lost to <body>) — never steal it from elsewhere.
  const dismissDownloadCard = useCallback((workshopId: string) => {
    // Derivation guarded as a whole: a hostile/throwing DOM read must read
    // as "no focus proof" (insideCard false) — the flight/dismiss below
    // still register and run, instead of the throw escaping before either.
    let insideCard = false;
    try {
      const active = document.activeElement;
      // This-card scoping: focus inside ANOTHER download card is not proof
      // for THIS card's dismiss (an id-less card cannot be attributed, so it
      // still counts).
      const activeCardEl = active instanceof HTMLElement ? active.closest?.('.wallpaper-card.is-downloading, .wallpaper-card.is-failed') : null;
      const activeCardId = activeCardEl?.getAttribute('data-workshop-id') ?? activeCardEl?.getAttribute('data-wallpaper-id') ?? null;
      insideCard = (!!activeCardEl && (activeCardId === workshopId || activeCardId === null))
        // WKWebView mouse clicks never focus the button, so activeElement
        // proves nothing: consult the pointerdown/focus had-focus records
        // for THIS card instead (set by the tracker above on the press).
        || (downloadCardHadFocusRef.current && focusedDownloadIdRef.current === workshopId);
    } catch { insideCard = false; }
    if (insideCard) {
      // Establish the had-focus record at click time (activeElement inside
      // the card is ground truth even when a stray wheel-away had cleared
      // the record): the away trackers clear it again on any move away
      // between this click and the recovery frame below, which is what
      // lets the rAF recheck distinguish a normal unmount-drop (record
      // survives — the unmount handler only clears the focused id) from
      // a deliberate away move after the click.
      downloadCardHadFocusRef.current = true;
      focusedDownloadIdRef.current = workshopId;
    }
    // A flight tracked for this id is owned by a still-pending settle (a
    // cancel whose download failed underneath it, or a retry): don't
    // begin a fresh flight over it (that would erase its away record)
    // and don't end it from here — its settle ends it. Bump the flight
    // generation instead, so that late settle knows this dismiss already
    // handled it and suppresses its toast/recovery and its clear of a
    // newer flight's mark.
    const sharedFlight = downloadInFlightRef.current.has(workshopId);
    const handledGen = (downloadFlightGenRef.current.get(workshopId) ?? 0) + 1;
    downloadFlightGenRef.current.set(workshopId, handledGen);
    downloadDismissHandledGenRef.current.set(workshopId, handledGen);
    if (!sharedFlight) beginDownloadFlight(workshopId);
    // Guarded dismiss: a synchronous throw from the store action must not
    // strand the recovery/end-flight below — finally runs them either way.
    try { dismissDownload(workshopId); } catch { /* guarded: cleanup in finally */ } finally {
    if (insideCard) requestAnimationFrame(() => {
      // Clear-minted semantics (recoverDownloadFocus twin): a blocked frame
      // must not leave this dismiss's had-focus mint set to pair with a
      // later unrelated settle. Only clears when the mint still belongs to
      // this flight (no other card has claimed the focused id since). It
      // runs in finally, so a throwing frame read (activeElement, a guarded
      // getState/downloads entry read below) clears it either way.
      const clearMinted = () => {
        try {
          if (focusedDownloadIdRef.current === null || focusedDownloadIdRef.current === workshopId) {
            downloadCardHadFocusRef.current = false;
          }
        } catch { /* guarded */ }
      };
      try {
      let activeIsBody = false;
      try { activeIsBody = document.activeElement === document.body; } catch { activeIsBody = false; }
      if (!activeIsBody) return;
      // Recheck the away/had-focus records AT FRAME TIME, like the sibling
      // recoveries (recoverDownloadFocus above): an away move between the
      // click and this frame (pointer/wheel/touch/scroll/keyboard/focusin
      // outside the cards) cleared the had-focus record and/or set this
      // download's away entry — focusing search now would steal focus
      // back from wherever the user went.
      let hadFocusNow = false;
      try { hadFocusNow = !!downloadCardHadFocusRef.current; } catch { hadFocusNow = false; }
      if (!hadFocusNow) return;
      let awayNow = false;
      try { awayNow = !!downloadAwayByIdRef.current.get(workshopId); } catch { awayNow = false; }
      if (awayNow) { clearMinted(); return; }
      // Same focused-id / other-in-flight guard as recoverDownloadFocus:
      // a settle for the dismissed card must not steal focus while the
      // user is mid-flight on another card. A focused id whose card is no
      // longer mounted is stale (the unmount handler normally clears it)
      // and does not block.
      let focusedId: string | null = null;
      try { focusedId = focusedDownloadIdRef.current; } catch { focusedId = null; }
      if (focusedId && focusedId !== workshopId) {
        // Guarded frame reads (recoverDownloadFocus twin): a throwing
        // getState/map/entry read reads as a stale focused card.
        let stale = false;
        try {
          let downloadsNow: Record<string, unknown> = {};
          try {
            const rawMap: unknown = useAppStore.getState().downloadsById;
            if (rawMap && typeof rawMap === 'object') downloadsNow = rawMap as Record<string, unknown>;
          } catch { downloadsNow = {}; }
          let entryState: unknown;
          let entryExists = false;
          try {
            const entry: unknown = downloadsNow[focusedId];
            entryExists = !!entry;
            if (entry && typeof entry === 'object') {
              try { entryState = (entry as { state?: unknown }).state; } catch { entryState = undefined; }
            }
          } catch { entryExists = false; }
          let escaped = '';
          try { escaped = escapeCssAttributeValue(focusedId); } catch { escaped = ''; }
          stale = !entryExists || entryState === 'completed'
            || !safeQuerySelector(`.wallpaper-card[data-workshop-id="${escaped}"]`);
        } catch { stale = true; }
        if (stale) {
          try { focusedDownloadIdRef.current = null; } catch { /* guarded */ }
          focusedId = null;
        }
      }
      let focusedBlocks = false;
      try {
        focusedBlocks = !!focusedId && focusedId !== workshopId
          && downloadInFlightRef.current.has(focusedId)
          && !downloadAwayByIdRef.current.get(focusedId);
      } catch { focusedBlocks = false; }
      if (focusedBlocks) { clearMinted(); return; }
      let otherBlocks = false;
      try {
        for (const other of downloadInFlightRef.current) {
          if (other !== workshopId && !downloadAwayByIdRef.current.get(other)) { otherBlocks = true; break; }
        }
      } catch { otherBlocks = false; }
      if (otherBlocks) { clearMinted(); return; }
      try { searchRef.current?.focus(); } catch { /* guarded */ }
      } finally {
        clearMinted();
      }
    });
    if (!sharedFlight) endDownloadFlight(workshopId);
    }
  }, [dismissDownload, beginDownloadFlight, endDownloadFlight]);
  // Live card-element refresh from the event target: a virtualized remount
  // replaces the tile DOM node mid-flight, so a captured card element goes
  // stale (detached). Root focus/pointer capture resolves the event's own
  // card root (data-workshop-id / data-wallpaper-id) and refreshes any
  // in-flight favorite/download record captured for that id.
  const refreshLiveCardEls = useCallback((event: { target: EventTarget | null; type?: string }) => {
    // Element, not HTMLElement: an SVGElement target (the star icon's
    // <path> inside its button) has closest() too, and requiring
    // HTMLElement misread in-card star presses as outside — clearing the
    // pointerdown record the WKWebView favorite recovery depends on.
    // Guarded closest/getAttribute reads: a hostile/fake event target
    // (throwing closest/getAttribute) reads as no card instead of
    // escaping the root capture tracker into the event dispatch.
    const card = ((): Element | null => {
      try {
        const target: unknown = event.target;
        return target instanceof Element ? target.closest?.('.wallpaper-card') ?? null : null;
      } catch { return null; }
    })();
    if (!card) {
      // A pointer press (or a focus move) outside every card supersedes any
      // earlier pointerdown-inside record for the favorite initiation check:
      // the WKWebView proof must not survive a genuine move elsewhere.
      if (event.type === 'pointerdown' || event.type === 'focusin' || event.type === 'focus') favoritePointerCardRef.current.clear();
      return;
    }
    const id = ((): string | null => {
      try { return card.getAttribute('data-workshop-id'); } catch { return null; }
    })() ?? ((): string | null => {
      try { return card.getAttribute('data-wallpaper-id'); } catch { return null; }
    })();
    if (!id) return;
    // A pointer press / focus move landing in THIS card supersedes every
    // other card's pointer record: a later dispatched favorite for A must
    // not mint its recovery from a pointer that landed in B (this-card
    // scoping, live at initiation as well as here).
    if (event.type === 'pointerdown' || event.type === 'focusin' || event.type === 'focus') {
      for (const otherId of [...favoritePointerCardRef.current.keys()]) {
        if (otherId !== id) favoritePointerCardRef.current.delete(otherId);
      }
    }
    // Record the press for the favorite path even when no flight exists
    // yet (initiation reads it — see `favorite`); existing flights refresh
    // as before.
    if (event.type === 'pointerdown') {
      favoritePointerCardRef.current.set(id, card);
      noteDownloadCardFocusLanding(id);
      noteFavoriteCardFocusLanding(id);
    }
    if (event.type === 'focusin' || event.type === 'focus') noteFavoriteCardFocusLanding(id);
    if (favoriteCardElRef.current.has(id)) favoriteCardElRef.current.set(id, card);
    if (downloadCardElRef.current.has(id)) downloadCardElRef.current.set(id, card);
  }, []);
  // Document-level stale-proof clear: refreshLiveCardEls above only sees
  // presses/focus inside this view's ROOT, so a pointerdown/focusin landing
  // OUTSIDE the root (sidebar, another surface) never cleared the recorded
  // favorite pointer proof — a later dispatched favorite initiation could
  // then mint its WKWebView recovery from that stale press. Capture-phase
  // document listeners clear the record whenever the target is outside
  // every wallpaper card; in-card presses still mint via the root handler
  // (document capture runs first, the root capture then records).
  useEffect(() => {
    const clearStaleProof = (event: Event) => {
      if (event.type !== 'pointerdown' && event.type !== 'focusin') return;
      try {
        const target: unknown = event.target;
        const card = target instanceof Element ? target.closest?.('.wallpaper-card') : null;
        if (!card) favoritePointerCardRef.current.clear();
      } catch {
        try { favoritePointerCardRef.current.clear(); } catch { /* guarded */ }
      }
    };
    document.addEventListener('pointerdown', clearStaleProof, true);
    document.addEventListener('focusin', clearStaleProof, true);
    return () => {
      document.removeEventListener('pointerdown', clearStaleProof, true);
      document.removeEventListener('focusin', clearStaleProof, true);
    };
  }, []);
  const handleRootFocusCapture = useCallback((event: React.FocusEvent) => {
    // Guarded closest/getAttribute reads (tracker): a non-Element or
    // hostile event target (throwing target/closest/getAttribute) reads
    // as no downloading card instead of escaping the focus tracker.
    const card = ((): Element | null => {
      try {
        const target: unknown = event.target;
        return target instanceof Element ? target.closest?.('.wallpaper-card.is-downloading') ?? null : null;
      } catch { return null; }
    })();
    const cardWorkshopId = ((): string | null => {
      try { return card?.getAttribute?.('data-workshop-id') ?? null; } catch { return null; }
    })();
    downloadCardHadFocusRef.current = !!card;
    focusedDownloadIdRef.current = cardWorkshopId;
    // Focus returning to this card clears its retained away record, and
    // the captured element refreshes to the live (possibly remounted) card.
    if (focusedDownloadIdRef.current) {
      downloadAwayByIdRef.current.delete(focusedDownloadIdRef.current);
      if (card) downloadCardElRef.current.set(focusedDownloadIdRef.current, card);
      noteDownloadCardFocusLanding(focusedDownloadIdRef.current);
    }
    try { refreshLiveCardEls(event); } catch { /* tracker refresh is best-effort */ }
  }, [refreshLiveCardEls]);

  // Offline-retry away tracking: a pointer/wheel/focus move outside the
  // offline notice DURING the retry flight cancels its search recovery
  // (focus on <body> after a click-away must not be stolen back at settle).
  const offlineRetryInFlightRef = useRef(false);
  const offlineRetryFlightRef = useRef(0);
  const [offlineRetrying, setOfflineRetrying] = useState(false);
  const offlineRetryAwayRef = useRef(false);
  // Had-focus record for the offline Retry: a WKWebView mouse click on it
  // never focuses it (activeElement stays <body> or an earlier focus), so
  // the click handler cannot rely on activeElement alone. A pointerdown
  // (or focusin) inside the notice sets this; outside moves clear it.
  const offlineRetryHadFocusRef = useRef(false);
  useEffect(() => {
    const insideNotice = (target: EventTarget | null) =>
      !!safeClosestElement(target, '.offline-notice');
    const onAway = (event: Event) => {
      if (event.type === 'pointerdown' || event.type === 'focusin') {
        offlineRetryHadFocusRef.current = insideNotice(event.target);
      } else if (!insideNotice(event.target)
        && (event.type === 'wheel' || event.type === 'touchmove' || event.type === 'scroll')) {
        offlineRetryHadFocusRef.current = false;
      }
      if (!offlineRetryInFlightRef.current) return;
      // Returning INSIDE the notice clears a stale away record (the sticky
      // flag otherwise kept the retry's settle recovery cancelled forever).
      if (!insideNotice(event.target)) offlineRetryAwayRef.current = true;
      else offlineRetryAwayRef.current = false;
    };
    // Keyboard scroll away (focus sits on <body>) during the retry flight
    // cancels its search recovery too, like the sibling trackers above.
    const onScrollKey = (event: Event) => {
      const key = (event as KeyboardEvent).key;
      if (key !== 'ArrowLeft' && key !== 'ArrowRight' && key !== 'ArrowUp' && key !== 'ArrowDown'
        && key !== 'PageDown' && key !== 'PageUp' && key !== 'Home' && key !== 'End' && key !== ' ' && key !== 'Spacebar') return;
      if (!safeFocusIsBody() && !safeIsDocumentBody(event.target)) return;
      offlineRetryHadFocusRef.current = false;
      onAway(event);
    };
    document.addEventListener('pointerdown', onAway, true);
    document.addEventListener('wheel', onAway, true);
    // Touch-scroll / page-scroll away cancels the retry's search recovery.
    document.addEventListener('touchmove', onAway, true);
    document.addEventListener('scroll', onAway, true);
    document.addEventListener('keydown', onScrollKey, true);
    document.addEventListener('focusin', onAway, true);
    return () => {
      document.removeEventListener('pointerdown', onAway, true);
      document.removeEventListener('wheel', onAway, true);
      document.removeEventListener('touchmove', onAway, true);
      document.removeEventListener('scroll', onAway, true);
      document.removeEventListener('keydown', onScrollKey, true);
      document.removeEventListener('focusin', onAway, true);
    };
  }, []);

  const canApply = !!activeMonitorId;
  const loaded = useAppStore((s) => s.loaded);
  const loadFailed = useAppStore((s) => s.loadFailed);
  const playlistsLoaded = useAppStore((s) => s.playlistsLoaded);
  // Not "empty besides Photography" when playlists exist, and not when the
  // playlist list is still unknown (playlistsLoaded false — soft failure
  // or not yet landed): both would assert an emptiness we cannot know.
  // Only LIVE downloads (downloading/error, from the sanitized snapshot)
  // keep the library non-empty: a completed/cancelled/unknown entry is
  // terminal and must not suppress the empty state.
  const emptyLibrary = loaded && !loadFailed && playlistsLoaded && safeWallpapersCount === 0 && safePlaylistsCount === 0
    && ![...sanitizedDownloadStates(downloadsById).values()].some((d) => d?.state === 'downloading' || d?.state === 'error');
  // When the empty state unmounts (e.g. after an import from it), focus would fall to
  // <body>; move it to the search box instead.
  const wasEmptyLibrary = useRef(false);
  // Per-block had-focus records for the reclaim effects below: each block
  // (empty state / load-error / soft playlist failure) may reclaim focus
  // on unmount ONLY when its own control actually held focus — a body
  // focus left by a click-away elsewhere must not be stolen to search.
  const emptyHadFocusRef = useRef(false);
  const loadFailedHadFocusRef = useRef(false);
  const softFailedHadFocusRef = useRef(false);
  // Initiation snapshots for the load-retry buttons: captured at the
  // Retry click from ground truth (activeElement === the clicked
  // button), because the live records above are cleared by the tracker
  // below on wheel/scroll outside the block — including the reveal
  // scroll tabbing to Retry fires before Enter — which must not strand
  // a successful retry's unmount on <body>. Genuine away moves still
  // clear the snapshots in the tracker; focusin does not (a
  // focusin+blur is how a disable/unmount drop is experienced).
  const loadFailedInitiationHadFocusRef = useRef(false);
  const softFailedInitiationHadFocusRef = useRef(false);
  // Retry-flight guards (mirroring the offline Retry above): while a
  // retry flight runs its button stays disabled and a second activation
  // (same tick, before the disabled render lands) must not fire a
  // concurrent duplicate `refreshAll` or overwrite the initiation
  // snapshot. A flight's reject may clear the initiation refs ONLY if it
  // still owns them (seq check in the finally below).
  const loadFailedRetrySeqRef = useRef(0);
  const loadFailedRetryInFlightRef = useRef(false);
  const [loadFailedRetrying, setLoadFailedRetrying] = useState(false);
  const softFailedRetrySeqRef = useRef(0);
  const softFailedRetryInFlightRef = useRef(false);
  const [softFailedRetrying, setSoftFailedRetrying] = useState(false);
  const onLoadFailedRetry = (event: React.MouseEvent<HTMLButtonElement>) => {
    // Guarded currentTarget + activeElement reads BEFORE setting the
    // in-flight guard: a throwing read must not strand the guard (every
    // later Retry dead). The captured button is reused for the settle
    // refocus — event.currentTarget is never re-read after the claim.
    const retryButton: HTMLButtonElement | null = (() => {
      try { return event.currentTarget ?? null; } catch { return null; }
    })();
    let activeElAtClick: unknown = null;
    try { activeElAtClick = document.activeElement; } catch { activeElAtClick = null; }
    if (loadFailedRetrying || loadFailedRetryInFlightRef.current) return;
    loadFailedRetryInFlightRef.current = true;
    const flight = ++loadFailedRetrySeqRef.current;
    const hadFocusAtInitiation = (!!retryButton && activeElAtClick === retryButton) || loadFailedHadFocusRef.current;
    loadFailedHadFocusRef.current = hadFocusAtInitiation;
    loadFailedInitiationHadFocusRef.current = hadFocusAtInitiation;
    setLoadFailedRetrying(true);
    let rejected = false;
    let refreshPromise: Promise<void>;
    try { refreshPromise = Promise.resolve(refreshAll()); } catch (err) { refreshPromise = Promise.reject(err); }
    void refreshPromise
      .catch(() => { rejected = true; })
      .finally(() => {
        if (loadFailedRetrySeqRef.current !== flight) return;
        loadFailedRetryInFlightRef.current = false;
        setLoadFailedRetrying(false);
        if (!rejected) {
          // Resolved but the block persists (loadFailed still standing in
          // the store — superseded/seeded): the success unmount path owns
          // nothing here, so fall through to the same refocus-Retry +
          // initiation-clear recovery as a rejection instead of stranding
          // focus on <body> with stale initiation refs.
          const persists = ((): boolean => { try { return !!useAppStore.getState().loadFailed; } catch { return false; } })();
          if (!persists) return;
        }
        // Disabled-now focus recovery on rejection (mirroring the
        // Workshop Installed retry): the focused button's disable-drop
        // stranded focus on <body>; hand it back to the re-enabled Retry
        // (else search) when the initiation snapshot still stands.
        // Re-minted through the frame so a post-settle away move cancels.
        const shouldRecover = hadFocusAtInitiation && loadFailedInitiationHadFocusRef.current;
        loadFailedHadFocusRef.current = false;
        loadFailedInitiationHadFocusRef.current = false;
        if (!shouldRecover) return;
        loadFailedInitiationHadFocusRef.current = true;
        requestAnimationFrame(() => {
          const stillOwed = loadFailedInitiationHadFocusRef.current;
          loadFailedInitiationHadFocusRef.current = false;
          loadFailedHadFocusRef.current = false;
          if (!stillOwed) return;
          if (!safeFocusIsBody()) return;
          if (safeIsConnectedEnabled(retryButton) && safeFocusElement(retryButton)) { /* handed back to Retry */ }
          else safeFocusElement(searchRef.current);
        });
      });
  };
  const onSoftFailedRetry = (event: React.MouseEvent<HTMLButtonElement>) => {
    // Guarded currentTarget + activeElement reads BEFORE setting the
    // in-flight guard (see onLoadFailedRetry): a throwing read must not
    // strand the guard. The captured button is reused at settle.
    const retryButton: HTMLButtonElement | null = (() => {
      try { return event.currentTarget ?? null; } catch { return null; }
    })();
    let activeElAtClick: unknown = null;
    try { activeElAtClick = document.activeElement; } catch { activeElAtClick = null; }
    if (softFailedRetrying || softFailedRetryInFlightRef.current) return;
    softFailedRetryInFlightRef.current = true;
    const flight = ++softFailedRetrySeqRef.current;
    const hadFocusAtInitiation = (!!retryButton && activeElAtClick === retryButton) || softFailedHadFocusRef.current;
    softFailedHadFocusRef.current = hadFocusAtInitiation;
    softFailedInitiationHadFocusRef.current = hadFocusAtInitiation;
    setSoftFailedRetrying(true);
    let rejected = false;
    let refreshPromise: Promise<void>;
    try { refreshPromise = Promise.resolve(refreshAll()); } catch (err) { refreshPromise = Promise.reject(err); }
    void refreshPromise
      .catch(() => { rejected = true; })
      .finally(() => {
        if (softFailedRetrySeqRef.current !== flight) return;
        softFailedRetryInFlightRef.current = false;
        setSoftFailedRetrying(false);
        if (!rejected) {
          // Resolved but the soft block persists (playlistsLoaded still
          // false in the fresh store state): same refocus-Retry +
          // initiation-clear recovery as a rejection (see load-failed).
          const persists = ((): boolean => {
            try {
              const s = useAppStore.getState();
              return !!s.loaded && !s.loadFailed && !s.playlistsLoaded;
            } catch { return false; }
          })();
          if (!persists) return;
        }
        const shouldRecover = hadFocusAtInitiation && softFailedInitiationHadFocusRef.current;
        softFailedHadFocusRef.current = false;
        softFailedInitiationHadFocusRef.current = false;
        if (!shouldRecover) return;
        softFailedInitiationHadFocusRef.current = true;
        requestAnimationFrame(() => {
          const stillOwed = softFailedInitiationHadFocusRef.current;
          softFailedInitiationHadFocusRef.current = false;
          softFailedHadFocusRef.current = false;
          if (!stillOwed) return;
          if (!safeFocusIsBody()) return;
          if (safeIsConnectedEnabled(retryButton) && safeFocusElement(retryButton)) { /* handed back to Retry */ }
          else safeFocusElement(searchRef.current);
        });
      });
  };
  useEffect(() => {
    const blockOf = (target: EventTarget | null): string | null =>
      target instanceof Element ? safeGetAttribute(safeClosestElement(target, '[data-focus-block]'), 'data-focus-block') : null;
    const clearExcept = (event: Event) => {
      // Reveal-scroll exemption: tabbing to a below-fold Retry makes
      // the browser scroll its scroller (the event target, outside the
      // block) while focus sits on the button inside the block.
      // Treating it as an away move wiped the had-focus refs before
      // Enter could read them. Only a scroll while focus is outside
      // every focus block clears.
      if (event.type === 'scroll') {
        const activeEl = safeActiveElement();
        if (safeClosestElement(activeEl, '[data-focus-block]')) return;
      }
      const block = blockOf(event.target);
      // A pointer PRESS inside a block counts as that block holding focus
      // (WKWebView clicks never focus, so onFocusCapture alone would miss
      // it and the block's later unmount would strand focus on <body>).
      if (event.type === 'pointerdown') {
        if (block === 'empty') emptyHadFocusRef.current = true;
        else if (block === 'load-failed') loadFailedHadFocusRef.current = true;
        else if (block === 'soft-failed') softFailedHadFocusRef.current = true;
      }
      if (block !== 'empty') emptyHadFocusRef.current = false;
      if (block !== 'load-failed') loadFailedHadFocusRef.current = false;
      if (block !== 'soft-failed') softFailedHadFocusRef.current = false;
      // Initiation snapshots: genuine away moves clear them, focusin
      // does not (the disable-drop is a focusin+blur and must not
      // self-cancel the recovery the settle exists to perform).
      if (event.type !== 'focusin') {
        if (block !== 'load-failed') loadFailedInitiationHadFocusRef.current = false;
        if (block !== 'soft-failed') softFailedInitiationHadFocusRef.current = false;
      }
    };
    // Keyboard scroll away (focus left on <body>) fires neither pointerdown
    // nor focusin, so without this the had-focus records stay set and the
    // reclaim effects below steal focus back to search on a background settle.
    const onScrollKey = (event: Event) => {
      const key = (event as KeyboardEvent).key;
      if (key !== 'ArrowLeft' && key !== 'ArrowRight' && key !== 'ArrowUp' && key !== 'ArrowDown'
        && key !== 'PageDown' && key !== 'PageUp' && key !== 'Home' && key !== 'End' && key !== ' ' && key !== 'Spacebar') return;
      if (!safeFocusIsBody() && !safeIsDocumentBody(event.target)) return;
      emptyHadFocusRef.current = false;
      loadFailedHadFocusRef.current = false;
      softFailedHadFocusRef.current = false;
      loadFailedInitiationHadFocusRef.current = false;
      softFailedInitiationHadFocusRef.current = false;
    };
    document.addEventListener('pointerdown', clearExcept, true);
    document.addEventListener('wheel', clearExcept, true);
    // Touch-scroll / page-scroll away clears the had-focus records too, so a
    // background settle does not steal focus back to search.
    document.addEventListener('touchmove', clearExcept, true);
    document.addEventListener('scroll', clearExcept, true);
    document.addEventListener('keydown', onScrollKey, true);
    document.addEventListener('focusin', clearExcept, true);
    return () => {
      document.removeEventListener('pointerdown', clearExcept, true);
      document.removeEventListener('wheel', clearExcept, true);
      document.removeEventListener('touchmove', clearExcept, true);
      document.removeEventListener('scroll', clearExcept, true);
      document.removeEventListener('keydown', onScrollKey, true);
      document.removeEventListener('focusin', clearExcept, true);
    };
  }, []);
  useEffect(() => {
    // Only reclaim focus actually lost to <body> FROM the empty state (its
    // control held focus) — never steal it from wherever the user moved since.
    if (wasEmptyLibrary.current && !emptyLibrary) {
      if (emptyHadFocusRef.current && safeFocusIsBody()) safeFocusElement(searchRef.current);
      emptyHadFocusRef.current = false;
    }
    wasEmptyLibrary.current = emptyLibrary;
  }, [emptyLibrary]);
  // The load-error block's Retry button unmounts when the retry succeeds:
  // move focus to the search box instead of dropping it on <body>.
  const wasLoadFailed = useRef(false);
  useEffect(() => {
    if (wasLoadFailed.current && !loadFailed) {
      if ((loadFailedInitiationHadFocusRef.current || loadFailedHadFocusRef.current) && safeFocusIsBody()) safeFocusElement(searchRef.current);
      loadFailedHadFocusRef.current = false;
      loadFailedInitiationHadFocusRef.current = false;
    }
    wasLoadFailed.current = loadFailed;
  }, [loadFailed]);
  // Soft playlist failure: the library loaded but playlist_list failed
  // (playlistsLoaded stays false, loadFailed false) — the playlists slice
  // gets its own Retry instead of silently showing a stale/empty list.
  const softPlaylistsFailed = loaded && !loadFailed && !playlistsLoaded;
  // The soft-failure alert belongs to the All/Playlists surfaces only:
  // under Favorites or a type filter the empty-state "no matches" shows.
  const showSoftPlaylistsFailed = softPlaylistsFailed && (filter === 'all' || filter === 'playlists');
  const wasSoftPlaylistsFailed = useRef(false);
  useEffect(() => {
    if (wasSoftPlaylistsFailed.current && !softPlaylistsFailed) {
      if ((softFailedInitiationHadFocusRef.current || softFailedHadFocusRef.current) && safeFocusIsBody()) safeFocusElement(searchRef.current);
      softFailedHadFocusRef.current = false;
      softFailedInitiationHadFocusRef.current = false;
    }
    wasSoftPlaylistsFailed.current = softPlaylistsFailed;
  }, [softPlaylistsFailed]);
  // `loaded && !loadFailed` is not proof the playlist list actually arrived:
  // the store loads playlist_list soft (a failure lands as null → the prior,
  // possibly empty, list), so a stored 'playlists' filter could be normalized
  // away over a failed playlist load. Gate on the store's playlistsLoaded
  // flag instead of a local probe. Subscribing to the flag doubles as the
  // Retry re-probe: the load-error Retry calls refreshAll, and when its
  // playlist fetch lands the flag flips true and the normalization effect
  // below re-runs against the fresh flag.
  // A stored type/playlist filter whose entries no longer exist displays as
  // "all" (see `filter` above) without updating state: normalize the stored
  // selection (persisting 'all') once the library has actually loaded, so a
  // later install cannot silently resurrect a filter the user no longer sees.
  useEffect(() => {
    // Only the playlists-filter normalization is gated on playlistsLoaded
    // (a soft playlist failure must not erase a stored playlists filter);
    // type-filter normalization proceeds regardless of the playlist slice.
    const gateOk = selectedFilter !== 'playlists' || playlistsLoaded;
    if (loaded && !loadFailed && gateOk && filter !== selectedFilter) setFilter(filter);
  }, [loaded, loadFailed, playlistsLoaded, filter, selectedFilter]);

  // A download card unmounting (completed, filtered out, windowed away)
  // clears the focused-id record for THAT card: a stale id would block a
  // different card's settle recovery (focusedId !== settling id).
  const handleDownloadCardUnmount = useCallback((workshopId: string) => {
    if (focusedDownloadIdRef.current === workshopId) focusedDownloadIdRef.current = null;
    // Keep the captured card element while this download's flight is
    // active: deleting it mid-flight defeats insideCardFor's
    // live-resolution (a remounted card's events would then read as
    // "inside" via the null fallback, on ANY card). The flight's own
    // endDownloadFlight cleanup deletes it once the flight settles.
    if (!downloadInFlightRef.current.has(workshopId)) downloadCardElRef.current.delete(workshopId);
  }, []);

  // Stable across renders that don't change what a tile shows, so memoized cards can skip.
  const renderEntry = useCallback((entry: Entry, cell: { index: number; tabIndex: 0 | -1 }) => entry.kind === 'download' ? (
    <DownloadCard workshopId={entry.download.workshopId} title={entry.download.title || `Workshop item ${entry.download.workshopId}`}
      preview={entry.download.previewUrl} percent={entry.download.progressPercent}
      failed={entry.download.state === 'error'} error={entry.download.error}
      cancelling={cancelling.has(entry.download.workshopId)} retrying={retryingDownloads.has(entry.download.workshopId)} tabIndex={cell.tabIndex}
      onCancel={cancelDownload} onRetry={retryDownload} onDismiss={dismissDownloadCard} onCardUnmount={handleDownloadCardUnmount} />
  ) : entry.kind === 'playlist' ? (
    // Entry-creation snapshots only (name/id/itemCount captured in
    // baseEntries): no live playlist re-reads at render time.
    <WallpaperCard id={entry.id} title={entry.name} preview={playlistPreviews.get(entry.playlistId)}
      kind={`Playlist · ${plural(entry.itemCount, 'item')}`}
      active={activeSource?.kind === 'playlist' && activeSource.playlistId === entry.playlistId}
      canApply={canApply} applying={applying === entry.id} tabIndex={cell.tabIndex} onApply={apply} onDetails={details} />
  ) : entry.kind === 'photos' ? (
    <WallpaperCard id={PHOTOS_ID} title="Ian Truong Photography" preview={photoPreview}
      kind="Photography · rotating photos"
      active={activeSource?.kind === 'photo_api'} canApply={canApply} applying={applying === PHOTOS_ID}
      tabIndex={cell.tabIndex} onApply={apply} onDetails={details} />
  ) : (
    // Entry-creation snapshots only (title/guarded preview/type label/flags
    // captured in baseEntries): no live item re-reads at render time.
    <WallpaperCard id={entry.id} title={entry.title} preview={entry.preview}
      kind={entry.typeLabel} badge={entry.windowsOnly ? 'Windows only' : undefined}
      audioReactive={entry.audioReactive} favorite={entry.favorite}
      active={activeSource?.kind === 'workshop' && activeSource.wallpaperId === entry.id}
      canApply={canApply} applying={applying === entry.id} tabIndex={cell.tabIndex}
      onApply={apply} onDetails={details} onFavorite={favorite} />
  ), [activeSource, applying, canApply, cancelling, cancelDownload, details, dismissDownloadCard, favorite, apply, photoPreview, playlistPreviews, retryDownload, retryingDownloads, handleDownloadCardUnmount]);

  return (
    <div onFocusCapture={handleRootFocusCapture} onPointerDownCapture={refreshLiveCardEls}>
      <ViewHeader title="Library" subtitle="Your wallpapers, all in one place."
        actions={<LocalImport onStatus={(m) => { if (m && !/^Copying/.test(m)) toast.info(m); }} onError={(m) => toast.error(m)} onImported={() => { setQuery(''); setFilter('all'); }} />} />
      {photoOffline && (
        <div role="status" className="offline-notice">
          <span>{OFFLINE_NOTICE}</span>
          <button type="button" className="button" disabled={offlineRetrying || photoRefilling} onClick={(event) => {
              // Busy guard: one retry flight at a time (disabled + in-flight
              // ref), and only the flight that owns the guard clears it — a
              // superseded flight's finally must not clear a newer flight's.
              // A photo refill in flight counts too (the mount-local flag
              // alone would re-enable Retry during a store-level refill).
              // Guarded pre-flight reads BEFORE the flight claim: a throwing
              // getState/photoStatus/isRefilling or activeElement/currentTarget
              // read must neither escape the click nor strand
              // offlineRetryInFlightRef=true with no flight following it.
              let refillingNow = false;
              try { refillingNow = useAppStore.getState().photoStatus?.isRefilling === true; } catch { refillingNow = false; }
              if (offlineRetryInFlightRef.current || refillingNow) return;
              const retryButton: HTMLButtonElement | null = (() => {
                try { return event.currentTarget ?? null; } catch { return null; }
              })();
              let hadFocus = false;
              try { hadFocus = document.activeElement === retryButton; } catch { hadFocus = false; }
              try { hadFocus = hadFocus || !!offlineRetryHadFocusRef.current; } catch { /* keep the activeElement verdict */ }
              const flight = ++offlineRetryFlightRef.current;
              offlineRetryInFlightRef.current = true;
              setOfflineRetrying(true);
              offlineRetryAwayRef.current = false;
              let rejected = false;
              let retryPromise2: Promise<void>;
              try { retryPromise2 = Promise.resolve(retryPhotoNow()); }
              catch (err) { retryPromise2 = Promise.reject(err); }
              void retryPromise2
                .catch((e) => { rejected = true; toast.error(e, 'Could not reconnect'); })
                .finally(() => {
                  if (offlineRetryFlightRef.current !== flight) return;
                  offlineRetryInFlightRef.current = false;
                  setOfflineRetrying(false);
                  // Success takes the offline notice (and this focused button) down:
                  // don't leave focus stranded on <body> — unless the user
                  // deliberately moved away during the flight (away tracking).
                  // Re-establish the record at settle time from the captured
                  // initiation snapshot (a focusin-outside + blur before the
                  // settle is the disable-drop simulation); away trackers
                  // clear it again on any move after this scheduling.
                  // Still offline / rejected: the notice (and its Retry)
                  // survives and re-enables — return focus to that Retry,
                  // and go to search ONLY on a landed success.
                  if (hadFocus) offlineRetryHadFocusRef.current = true;
                  if (hadFocus) requestAnimationFrame(() => {
                    // Whole frame guarded with clearMinted in finally
                    // (recoverDownloadFocus twin): a throwing frame read must
                    // not strand this flight's minted had-focus record to
                    // pair with a later unrelated settle.
                    const clearMinted = () => { offlineRetryHadFocusRef.current = false; };
                    try {
                    // Recheck the had-focus record at frame time: the flight
                    // flag was cleared above, so a post-settle outside
                    // pointerdown/focusin only clears this ref (the away
                    // flag, gated on the flight, never sees it).
                    if (!offlineRetryHadFocusRef.current) return;
                    if (!safeFocusIsBody() || offlineRetryAwayRef.current) return;
                    const stillOffline = ((): boolean => {
                      try { return useAppStore.getState().photoStatus?.offline === true; } catch { return false; }
                    })();
                    if ((rejected || stillOffline) && safeIsConnectedEnabled(retryButton) && safeFocusElement(retryButton)) { /* handed back to Retry */ }
                    else safeFocusElement(searchRef.current);
                    } finally {
                      clearMinted();
                    }
                  });
                });
            }}>Retry now</button>
        </div>
      )}
      <div className="library-toolbar">
        <label className="field-box library-search">
          <Search size={14} aria-hidden="true" />
          <input ref={searchRef} aria-label="Search library" placeholder="Search title or type  (press /)" value={query}
            onChange={(e) => setQuery(e.target.value)}
            onKeyDown={(e) => { if (e.key === 'Escape' && query && !e.nativeEvent.isComposing && e.nativeEvent.keyCode !== 229) { e.stopPropagation(); setQuery(''); } }} />
          {query && <button type="button" className="icon-button" aria-label="Clear search" onClick={() => { setQuery(''); safeFocusElement(searchRef.current); }}><X size={13} /></button>}
        </label>
        <div className="library-sort"><Dropdown<LibrarySort> label="Sort library" value={sort} options={SORT_OPTIONS} onChange={setSort} /></div>
      </div>
      <div className="library-filters">
        <SegmentedControl<LibraryFilter> label="Library filter" value={selectedFilter}
          options={[['all', 'All'], ['favorites', favoriteCount ? `Favorites (${favoriteCount})` : 'Favorites'],
            ...(safePlaylistsCount || selectedFilter === 'playlists' ? [['playlists', safePlaylistsCount ? `Playlists (${safePlaylistsCount})` : 'Playlists'] as const] : []), ...filters]} onChange={setFilter} />
      </div>
      {emptyLibrary && (
        <div className="empty-state" role="status" data-focus-block="empty" onFocusCapture={() => { emptyHadFocusRef.current = true; }}>
          <Images size={24} />
          <div>Your library is empty besides Photography.</div>
          <div className="empty-actions">
            <button type="button" className="button button-primary" onClick={() => onNavigate('workshop')}>Browse Workshop</button>
            <LocalImport label="Import a video or folder" onStatus={(m) => { if (m && !/^Copying/.test(m)) toast.info(m); }} onError={(m) => toast.error(m)} onImported={() => { setQuery(''); setFilter('all'); }} />
          </div>
        </div>
      )}
      {loadFailed && (
        <div className="view-loading" role="alert" data-focus-block="load-failed" onFocusCapture={() => { loadFailedHadFocusRef.current = true; }}>
          {loaded ? 'Could not refresh your library.' : 'Could not load your library.'}
          <button type="button" className="button" style={{ marginLeft: 10 }} disabled={loadFailedRetrying} aria-busy={loadFailedRetrying}
            onClick={onLoadFailedRetry}>Retry</button>
        </div>
      )}
      {showSoftPlaylistsFailed && (
        <div className="view-loading" role="alert" data-focus-block="soft-failed" onFocusCapture={() => { softFailedHadFocusRef.current = true; }}>
          Could not load your playlists.
          <button type="button" className="button" style={{ marginLeft: 10 }} disabled={softFailedRetrying} aria-busy={softFailedRetrying}
            onClick={onSoftFailedRetry}>Retry</button>
        </div>
      )}
      {!loaded && !loadFailed && <div className="view-loading" role="status">Loading…</div>}
      <VirtualGrid items={entries} getKey={(e) => e.id} label="Wallpapers" renderItem={renderEntry} />
      {loaded && !loadFailed && !showSoftPlaylistsFailed && !emptyLibrary && entries.length === 0 && (search || filter !== 'all') && (
        <div className="empty-state" role="status">
          {filter === 'favorites' && !search
            ? <>No favorites yet. Press the star on a wallpaper to keep it here.</>
            : <>No matches{search ? <> for “{deferredQuery.trim()}”</> : null}.</>}
          <div className="empty-actions">
            {search && <button type="button" className="button" onClick={() => { setQuery(''); safeFocusElement(searchRef.current); }}>Clear search</button>}
            {filter !== 'all' && <button type="button" className="button" onClick={() => { setFilter('all'); safeFocusElement(searchRef.current); }}>Show all</button>}
          </div>
        </div>
      )}
    </div>
  );
};
