import React, { useEffect, useRef, useState } from 'react';
import { Check, Star, Trash2, X } from 'lucide-react';
import { useShallow } from 'zustand/react/shallow';
import { PresetBar } from './PresetBar';
import { PropertyInspector } from './PropertyInspector';
import { SceneReport } from './SceneReport';
import { Thumb } from './ui';
import { currentWallpaperForMonitor, isApplicationWallpaperType, useAppStore } from '../store/useAppStore';
import { confirmAction, toast } from '../store/feedback';
import { WALLPAPER_TYPE_LABEL, formatBytes, photoPreviewSrc, plural, rustTrim, wallpaperPreviewSrc } from '../lib/format';
import { PhotoSourceSettings, PlaylistDetails } from './SourceDetails';
import { ensureApplicationTrusted } from './applicationTrust';
import { anyModalOpenInDom, beginWallpaperFavorite, beginWallpaperRemoving, endWallpaperFavorite, endWallpaperRemoving, isWallpaperRemoving, useAnyModalOpen, useWallpaperFavoritePending } from './WallpaperCard';
import type { PhotoItem, ProjectJsonSchema, UniversalAdjustments, WallpaperItem, WallpaperSource } from '../types/ipc';
import type { StudioTab } from '../App';
import { geometryOriginMonitor, isSpanEligibleMonitor, routedSpanPhoto, spanSourceMonitor } from './views/MonitorsView';
import { isWorkshopPreviewApplyInFlight } from './WorkshopPreviewModal';

/** Guarded error text for the Remove catch: a throwing `message` getter
 *  or throwing toString must not escape the catch (skipping the
 *  post-row-deletion handling and its toast). Empty extracted text
 *  falls back so the info/error toast always lands with words. */
const safeErrorText = (err: unknown): string => {
  try {
    if (err instanceof Error) {
      try {
        const message: unknown = err.message;
        // Whitespace-only extracted text counts as blank (it would
        // render an empty toast) — fall through to the generic text.
        if (typeof message === 'string' && message.trim() !== '') return message;
      } catch { /* fall through to String(err) */ }
    }
  } catch { /* fall through to String(err) */ }
  try {
    const text = String(err);
    if (typeof text === 'string' && text.trim() !== '') return text;
  } catch { /* generic fallback below */ }
  return 'Unknown error';
};

/** Canonical display label for a (possibly padded/cased/unknown) stored
 *  wallpaper type: Rust-trim + case-fold, then the known label for its
 *  canonical key (own-property only, so 'constructor'/'toString' cannot
 *  resolve through Object.prototype to a function), else the raw type. */
const canonicalWallpaperTypeLabel = (type: unknown): string => {
  const key = typeof type === 'string' ? rustTrim(type).toLowerCase() : '';
  if (key && Object.hasOwn(WALLPAPER_TYPE_LABEL, key)) return WALLPAPER_TYPE_LABEL[key as keyof typeof WALLPAPER_TYPE_LABEL];
  return typeof type === 'string' && type ? type : key;
};

/** Trim-match for ids (Rust trim BOTH sides): a padded stored id still
 *  matches its trimmed counterpart; a blank/empty trimmed id never
 *  matches (two empty ids are not the same entity). */
const trimmedIdEquals = (a: unknown, b: unknown): boolean => {
  try {
    return typeof a === 'string' && typeof b === 'string' && rustTrim(a) !== '' && rustTrim(a) === rustTrim(b);
  } catch { return false; }
};

/** Captured-id match for settle/delete-close checks (round-48): exact
 *  equality first (preserving the empty-id captured-context semantics),
 *  else trim-match — a captured padded id and a live trimmed id are
 *  the same wallpaper/playlist. */
const idsMatchTrimmed = (a: unknown, b: unknown): boolean => {
  try { return a === b || trimmedIdEquals(a, b); } catch { return a === b; }
};

/** Guarded live-selection snapshot (round-49, per-field partial
 *  snapshot round-50): a throwing getState yields null instead of
 *  escaping the delete-success/settle close decisions below (where
 *  the throw read as a failed delete / crashed the settle effect) —
 *  callers fall back to their START-captured selection then. When
 *  the state itself is readable, EACH field is read in its own
 *  guarded leg: one throwing getter yields `undefined` for THAT
 *  field only, preserving the readable fields — a mid-flight switch
 *  to a playlist/photo selection (readable) must still veto the
 *  close even when another field's getter throws now, instead of
 *  the whole-null fallback resurrecting the start selection. */
const captureLiveSelection = (): { wallpaperId: unknown; playlistId: unknown; photo: unknown } | null => {
  let s: ReturnType<typeof useAppStore.getState> | null = null;
  try { s = useAppStore.getState(); } catch { return null; }
  if (!s) return null;
  const field = (read: () => unknown): unknown => { try { return read(); } catch { return undefined; } };
  return {
    wallpaperId: field(() => s.selectedWallpaperId),
    playlistId: field(() => s.selectedPlaylistId),
    photo: field(() => s.selectedPhotoSource),
  };
};

/** Per-field fallback merge (round-50): an unreadable live field
 *  (`undefined` from captureLiveSelection) falls back to that field's
 *  START-captured value, while every readable live field is judged
 *  live — the per-field form of the old whole-snapshot fallback. */
const withStartFallback = (
  live: { wallpaperId: unknown; playlistId: unknown; photo: unknown },
  start: { wallpaperId: unknown; playlistId: unknown; photo: unknown },
): { wallpaperId: unknown; playlistId: unknown; photo: unknown } => ({
  wallpaperId: live.wallpaperId !== undefined ? live.wallpaperId : start.wallpaperId,
  playlistId: live.playlistId !== undefined ? live.playlistId : start.playlistId,
  photo: live.photo !== undefined ? live.photo : start.photo,
});

/** Shared apply-in-flight registry for THIS drawer, keyed by wallpaper
 *  id (the WallpaperCard favorite/removing registry pattern): a drawer
 *  apply started by an instance that has since unmounted (selection
 *  switch mid-flight) still marks the wallpaper while its flight runs,
 *  so a remounted drawer's Remove must see it — the instance-local
 *  `applying` state alone resets on remount and the race check missed
 *  the still-running apply. */
/** Refcounted per wallpaper id: overlapping applies for the same id
 *  (a remounted drawer instance + the original still finishing) must
 *  not clear each other's mark when the first one ends — the bare Set
 *  deleted on first end while the second flight still ran, so a
 *  Remove racing the second flight saw no apply in flight. */
const drawerApplyingCounts = new Map<string, number>();
/** Entry guard (beginWallpaperFavorite/Removing parity): returns false
 *  WITHOUT registering when an apply for this wallpaper is already in
 *  flight, so a second apply cannot start (or double-register) over
 *  the first. */
const beginDrawerApply = (wallpaperId: string): boolean => {
  const current = drawerApplyingCounts.get(wallpaperId) ?? 0;
  if (current > 0) return false;
  drawerApplyingCounts.set(wallpaperId, current + 1);
  return true;
};
const endDrawerApply = (wallpaperId: string): void => {
  const current = drawerApplyingCounts.get(wallpaperId) ?? 0;
  if (current <= 1) drawerApplyingCounts.delete(wallpaperId);
  else drawerApplyingCounts.set(wallpaperId, current - 1);
};
const isDrawerApplyInFlight = (wallpaperId: string): boolean => (drawerApplyingCounts.get(wallpaperId) ?? 0) > 0;

/** Any apply in flight for this wallpaper, across surfaces: this drawer's
 *  shared registry, a store-level applying marker when the store exposes
 *  one (guarded reads; absent fields read false), and the Workshop
 *  preview modal's apply flight for the same workshop id. */
const isApplyInFlightForWallpaper = (wallpaperId: string, workshopId?: string): boolean => {
  try { if (isDrawerApplyInFlight(wallpaperId)) return true; } catch { /* keep checking */ }
  try {
    const state = useAppStore.getState() as unknown as Record<string, unknown>;
    const byIdField: unknown = state.applyingByWallpaperId;
    if (byIdField instanceof Set && byIdField.has(wallpaperId)) return true;
    if (Array.isArray(byIdField) && byIdField.includes(wallpaperId)) return true;
    if (byIdField && typeof byIdField === 'object' && (byIdField as Record<string, unknown>)[wallpaperId]) return true;
    if (state.applyingWallpaperId === wallpaperId) return true;
  } catch { /* unreadable store: registry checks above/below stand */ }
  try { if (workshopId && isWorkshopPreviewApplyInFlight(workshopId)) return true; } catch { /* guarded */ }
  return false;
};

/** Shared-registry tracking for CARD/other-surface applies: the
 *  WallpaperCard apply flight lives in its parent view's local state
 *  and registers nowhere, so a drawer Remove could race it (the
 *  registry consults above only saw DRAWER applies). Wrap the store's
 *  applyMonitorSource (the setPhotoFilter-tracking precedent in
 *  SourceDetails): every workshop apply from any surface increments
 *  the refcount for its wallpaper id for the flight's duration and
 *  delegates exactly once. Re-wrapped whenever the store action
 *  identity changes (a replaced action is tracked too); the wrapper
 *  always delegates — the entry guard is the drawer's own apply. */
type ApplyMonitorSourceFn = ReturnType<typeof useAppStore.getState>['applyMonitorSource'];
let wrappedApplyMonitorSource: ApplyMonitorSourceFn | null = null;
const wrapApplyMonitorSource = (): void => {
  try {
    const current: unknown = useAppStore.getState().applyMonitorSource;
    if (typeof current !== 'function') return;
    if (current === wrappedApplyMonitorSource) return;
    const original = current as ApplyMonitorSourceFn;
    const wrapped: ApplyMonitorSourceFn = async (monitorId, source) => {
      let wid: string | undefined;
      try {
        const s = source as { kind?: unknown; wallpaperId?: unknown } | null;
        if (s && s.kind === 'workshop' && typeof s.wallpaperId === 'string' && s.wallpaperId !== '') wid = s.wallpaperId;
      } catch { wid = undefined; }
      if (wid) {
        try { drawerApplyingCounts.set(wid, (drawerApplyingCounts.get(wid) ?? 0) + 1); } catch { /* registry best-effort */ }
      }
      try {
        return await original(monitorId, source);
      } finally {
        if (wid) { try { endDrawerApply(wid); } catch { /* registry best-effort */ } }
      }
    };
    wrappedApplyMonitorSource = wrapped;
    useAppStore.setState({ applyMonitorSource: wrapped });
  } catch { /* tracking best-effort: applies still delegate unwrapped */ }
};
wrapApplyMonitorSource();
try {
  useAppStore.subscribe((state) => {
    try {
      const current: unknown = (state as { applyMonitorSource?: unknown } | null)?.applyMonitorSource;
      if (typeof current === 'function' && current !== wrappedApplyMonitorSource) wrapApplyMonitorSource();
    } catch { /* subscription check best-effort */ }
  });
} catch { /* subscription unavailable: module-load wrap stands */ }

/** Canonical pinned-native test (PlaybackBar `isPinnedNativePlaybackType`
 *  parity): video/web by Rust-trimmed case-folded type, application via
 *  the store's trust classifier — a padded/cased stored type still pins. */
const isPinnedNativeType = (type: unknown): boolean => {
  const canonical = typeof type === 'string' ? rustTrim(type).toLowerCase() : '';
  return canonical === 'video' || canonical === 'web' || isApplicationWallpaperType(type);
};

/** Strong-evidence span gate (PlaybackBar `drawnPlaybackFor` parity):
 *  `spanSourceMonitor`'s bare-primary return is a last-resort fallback
 *  with no backend/geometry/group evidence landed yet, so switching the
 *  drawn photo on it alone would present the primary's photo on a
 *  display that may draw its own. Switch only on strong evidence: a
 *  backend `spanSourceId` EQUALS the resolved source, the geometry
 *  origin is the resolved source, or a routed group (≥2 non-pinned
 *  displays on the source's exact non-default source — never a default
 *  `photo_api`/`none` group) shares it. */
/** Guarded source key for the routed-group recount (PlaybackBar
 *  `playbackSourceKeyOf` parity): known kinds only (workshop/playlist
 *  need a non-empty string id; photo_api/none key by kind) — an
 *  unknown kind or a missing/non-string id reads as NO key (null),
 *  never a bogus `w:undefined`/`p:undefined` group key. */
const spanEvidenceSourceKeyOf = (entry: unknown): string | null => {
  try {
    const source: unknown = (entry as { activeSource?: unknown } | null | undefined)?.activeSource;
    if (!source || typeof source !== 'object' || Array.isArray(source)) return null;
    const kind: unknown = (source as { kind?: unknown }).kind;
    if (kind === 'photo_api' || kind === 'none') return kind;
    if (kind === 'workshop') {
      const id: unknown = (source as { wallpaperId?: unknown }).wallpaperId;
      return typeof id === 'string' && id ? `w:${id}` : null;
    }
    if (kind === 'playlist') {
      const id: unknown = (source as { playlistId?: unknown }).playlistId;
      return typeof id === 'string' && id ? `p:${id}` : null;
    }
    return null;
  } catch { return null; }
};

const hasStrongSpanEvidence = (state: ReturnType<typeof useAppStore.getState>, spanSource: NonNullable<ReturnType<typeof spanSourceMonitor>>): boolean => {
  const backendStampMatches = state.monitors.some((m) => { try { return !!m && !!m.spanSourceId && m.spanSourceId === spanSource.monitorId; } catch { return false; } });
  const spanKind = (() => { try { return spanSource.activeSource?.kind; } catch { return undefined; } })();
  const spanKey = spanEvidenceSourceKeyOf(spanSource);
  // Eligible-only recount (round-54, PlaybackBar parity): skip
  // undefined-identity members (no usable string monitorId — two
  // id-less displays must not masquerade as a ≥2 group) and key-less
  // members, then count only ELIGIBLE non-pinned members — an
  // eligibility-blind recount let an ineligible member strong-evidence
  // a span source PlaybackBar would never switch to.
  const routedGroupSize = spanKind && spanKind !== 'none' && spanKind !== 'photo_api' && spanKey !== null
    ? state.monitors.filter((m) => {
        try {
          if (!m) return false;
          const memberId: unknown = (m as { monitorId?: unknown }).monitorId;
          if (typeof memberId !== 'string' || !memberId) return false;
          if (spanEvidenceSourceKeyOf(m) !== spanKey) return false;
          const memberItem = currentWallpaperForMonitor(m, state.wallpapers, state.photoStatus).wallpaper;
          if (memberItem && isPinnedNativeType(memberItem.type)) return false;
          return isSpanEligibleMonitor(m, state.monitors, state.wallpapers, state.photoStatus);
        } catch { return false; }
      }).length
    : 0;
  // Non-empty-string guard on the geometry clause (round-55): an
  // unreadable origin (or an origin/source monitor without an id, or
  // with an EMPTY-string id) must never read as a match — undefined ===
  // undefined (and '' === '') would otherwise manufacture strong span
  // evidence out of two missing ids.
  let geometryOriginId: unknown;
  try { geometryOriginId = geometryOriginMonitor(state.monitors)?.monitorId; } catch { geometryOriginId = undefined; }
  return backendStampMatches
    || (typeof geometryOriginId === 'string' && geometryOriginId !== ''
      && typeof spanSource.monitorId === 'string' && spanSource.monitorId !== ''
      && geometryOriginId === spanSource.monitorId)
    || routedGroupSize >= 2;
};

/** The photo a display actually DRAWS, span-routed (PlaybackBar
 *  `drawnPlaybackFor` parity): in span mode the routed span source's
 *  entry (unless this display is pinned to its own native runtime),
 *  with the routedSpanPhoto fallback for a photo keyed by its
 *  apply-target carrier. The drawer's own-entry-only lookup missed a
 *  routed photo and fell through to the unused queue's head — a wrong
 *  picture labelled "Current photo". */
const drawnPhotoForMonitor = (
  state: ReturnType<typeof useAppStore.getState>,
  monitorId: string | undefined,
) => {
  try {
    if (!monitorId || !Array.isArray(state.monitors)) return null;
    const monitor = state.monitors.find((m) => { try { return !!m && m.monitorId === monitorId; } catch { return false; } });
    if (!monitor) return null;
    let drawn = monitor;
    let drawsSpan = false;
    if (state.settings?.multiMonitorMode === 'span') {
      const spanSource = spanSourceMonitor(state.monitors, state.wallpapers, state.photoStatus, state.settings?.multiMonitorMode === 'span');
      // Strong-evidence gate (see hasStrongSpanEvidence): the bare-primary
      // fallback span source is NOT treated as drawn.
      if (spanSource && hasStrongSpanEvidence(state, spanSource)) {
        if (spanSource.monitorId === monitor.monitorId) {
          drawn = spanSource;
          drawsSpan = true;
        } else {
          const ownItem = currentWallpaperForMonitor(monitor, state.wallpapers, state.photoStatus).wallpaper;
          const pinnedNative = !!ownItem && isPinnedNativeType(ownItem.type);
          if (!pinnedNative && isSpanEligibleMonitor(spanSource, state.monitors, state.wallpapers, state.photoStatus)) {
            drawn = spanSource;
            drawsSpan = true;
          }
        }
      }
    }
    const resolved = currentWallpaperForMonitor(drawn, state.wallpapers, state.photoStatus);
    if (resolved.photo) return resolved.photo;
    if (drawsSpan && !resolved.wallpaper) return routedSpanPhoto(drawn, state.monitors, state.wallpapers, state.photoStatus);
    return null;
  } catch { return null; }
};

/** The details drawer content for the selected wallpaper or the Photography source. */
export const DetailsDrawer: React.FC<{
  closeRef: React.RefObject<HTMLButtonElement | null>;
  onClose: () => void;
  onNavigate: (tab: StudioTab) => void;
  /** False while the drawer is closed (inert but still mounted): document-level
   *  captures inside (usershortcut key capture) must disarm while closed. */
  active?: boolean;
  /** A playlist deleted in the drawer: lets App clear the Playlists tab's
   *  lifted draft for that playlist. */
  onPlaylistDeleted?: (playlistId: string) => void;
}> = ({ closeRef, onClose, onNavigate, active = true, onPlaylistDeleted }) => {
  // Guarded selector (round-50): a throwing selectedPhotoSource getter
  // (foreign seeded state) degrades to "not the photo source" instead
  // of throwing out of the selector and taking the drawer down.
  const photoSource = useAppStore((s) => {
    try { return !!(s as { selectedPhotoSource?: unknown } | null)?.selectedPhotoSource; } catch { return false; }
  });
  // Guarded selectors: foreign seeded slices (non-array lists, null/
  // partial/throwing entries, a missing diagnostics map) must degrade
  // to "no selection" instead of throwing out of the selector and
  // taking the whole drawer down.
  const selected = useAppStore((s) => {
    try {
      const list: unknown = s.wallpapers;
      if (!Array.isArray(list)) return undefined;
      const id = s.selectedWallpaperId;
      // Trim-match (both sides): a padded selected/stored id still
      // resolves to its wallpaper instead of dropping the selection.
      return list.find((w) => { try { return !!w && trimmedIdEquals((w as { wallpaperId?: unknown }).wallpaperId, id); } catch { return false; } }) as typeof s.wallpapers[number] | undefined;
    } catch { return undefined; }
  });
  const playlist = useAppStore((s) => {
    try {
      const list: unknown = s.playlists;
      if (!Array.isArray(list)) return undefined;
      const id = s.selectedPlaylistId;
      return list.find((p) => { try { return !!p && trimmedIdEquals((p as { playlistId?: unknown }).playlistId, id); } catch { return false; } }) as typeof s.playlists[number] | undefined;
    } catch { return undefined; }
  });
  // Store-selected wallpaper id (round-53 fallback): the `selected`
  // selector above only resolves an entry whose wallpaperId TRIM-
  // matches `selectedWallpaperId`, so that raw store string is the
  // matched identity when the entry's own getter throws/varies.
  const storeSelectedWallpaperId = useAppStore((s) => {
    try {
      const v: unknown = s.selectedWallpaperId;
      return typeof v === 'string' ? v : undefined;
    } catch { return undefined; }
  });
  // Guarded wallpaper-id local (round-48, moved above the effects/deps
  // that key on it): a throwing `wallpaperId` getter falls back to the
  // store trim-matched id (round-53) instead of escaping
  // selectionKey/the settle effects' dep arrays as ''.
  const selectedWallpaperId = ((): string => {
    try {
      const v: unknown = selected?.wallpaperId;
      if (typeof v === 'string' && rustTrim(v) !== '') return v;
    } catch { /* fall through to the store-matched fallback */ }
    try {
      if (selected && typeof storeSelectedWallpaperId === 'string' && rustTrim(storeSelectedWallpaperId) !== '') return storeSelectedWallpaperId;
    } catch { /* fall through */ }
    return '';
  })();
  // Selector-matched playlist id (round-52): the `playlist` selector
  // above only resolves an entry whose playlistId TRIM-matches
  // `selectedPlaylistId`, so that raw selected string is the matched
  // identity — the snapshot fallback when the entry's own getter
  // throws/varies on the snapshot re-read (never undefined/'').
  const selectedPlaylistId = useAppStore((s) => {
    try {
      const v: unknown = s.selectedPlaylistId;
      return typeof v === 'string' ? v : undefined;
    } catch { return undefined; }
  });
  // Single guarded playlistId snapshot (round-51): read ONCE per render —
  // selectionKey, the apply source, and the PlaylistDetails key below all
  // reuse it instead of re-reading a throwing/per-read-varying getter.
  // A readable matched string is kept verbatim (round-52); only an
  // unreadable/blank read falls back to the selector-matched id above.
  const playlistIdSnapshot: string | undefined = ((): string | undefined => {
    try {
      const v: unknown = playlist?.playlistId;
      if (typeof v === 'string' && rustTrim(v) !== '') return v;
    } catch { /* fall through to the selector-matched fallback */ }
    try {
      if (playlist && typeof selectedPlaylistId === 'string' && rustTrim(selectedPlaylistId) !== '') return selectedPlaylistId;
    } catch { /* fall through */ }
    return undefined;
  })();
  const monitor = useAppStore(useShallow((s) => {
    try {
      const list = Array.isArray(s.monitors) ? s.monitors : [];
      const m = list.find((x) => { try { return !!x && x.monitorId === s.selectedMonitorId; } catch { return false; } }) ?? list[0];
      let sourceKind: unknown;
      let sourceWallpaperId: string | undefined;
      let sourcePlaylistId: string | undefined;
      try {
        const src = m?.activeSource;
        // Single-read kind (round-53): read ONCE into sourceKind and
        // branch on the variable — re-reading `src.kind` per leg let a
        // per-read-varying getter pair one read's kind with another
        // read's id field.
        sourceKind = src?.kind;
        if (src && sourceKind === 'workshop') sourceWallpaperId = (src as { wallpaperId?: string }).wallpaperId;
        else if (src && sourceKind === 'playlist') sourcePlaylistId = (src as { playlistId?: string }).playlistId;
      } catch { sourceKind = undefined; sourceWallpaperId = undefined; sourcePlaylistId = undefined; }
      return {
        id: m?.monitorId, sourceKind,
        sourceWallpaperId,
        sourcePlaylistId,
      };
    } catch {
      return { id: undefined, sourceKind: undefined, sourceWallpaperId: undefined, sourcePlaylistId: undefined };
    }
  }));
  const photoPreview = useAppStore((s) => {
    try {
      const list = Array.isArray(s.monitors) ? s.monitors : [];
      const m = list.find((x) => { try { return !!x && x.monitorId === s.selectedMonitorId; } catch { return false; } }) ?? list[0];
      // Span-routed drawn photo first (see drawnPhotoForMonitor); the
      // unused queue head is only the nothing-drawn-yet preview fallback.
      let queued: PhotoItem | undefined;
      try { queued = s.photoStatus?.unusedQueue?.[0]; } catch { queued = undefined; }
      return photoPreviewSrc(drawnPhotoForMonitor(s, m?.monitorId) ?? queued);
    } catch { return undefined; }
  });
  // Memoized filtered diagnostics (round-49, content fingerprint
  // round-50): a mixed array's filtered copy must keep IDENTITY across
  // selector calls — returning a fresh array per getSnapshot defeats
  // useSyncExternalStore's cache and loops the render ("getSnapshot
  // should be cached"). Keyed by the source array identity + wallpaper
  // id + length + an element-wise content fingerprint.
  const diagnosticsCacheRef = useRef<{ wid: string; source: unknown; length: number; fingerprint: unknown[]; result: string[] } | null>(null);
  const diagnostics = useAppStore((s) => {
    try {
      if (!selected) return undefined;
      const map: unknown = s.diagnosticsByWallpaper;
      if (!map || typeof map !== 'object') return undefined;
      let wid: unknown;
      try { wid = selected.wallpaperId; } catch { return undefined; }
      if (typeof wid !== 'string') return undefined;
      const rec = map as Record<string, unknown>;
      // Own-property only (an inherited 'constructor'/'toString' entry
      // is not diagnostics) and array only (a non-array value must not
      // pose as string[] for the render below).
      // Trim-matched lookup (round-54): the diagnostics map keys by
      // the trimmed wallpaper id while `selected.wallpaperId` may
      // carry padding — an exact-only lookup missed padded selections
      // entirely. Fall back to the own key whose trimmed form equals
      // the trimmed wid (and key the cache by the matched map key).
      let mapKey = wid;
      if (!Object.hasOwn(rec, wid)) {
        const trimmedWid = rustTrim(wid);
        if (!trimmedWid) return undefined;
        let foundKey: string | undefined;
        try {
          foundKey = Object.keys(rec).find((k) => { try { return rustTrim(k) === trimmedWid; } catch { return false; } });
        } catch { return undefined; }
        if (foundKey === undefined) return undefined;
        mapKey = foundKey;
      }
      const value: unknown = rec[mapKey];
      if (!Array.isArray(value)) return undefined;
      // String-elements only: a foreign-seeded array carrying
      // objects/numbers/null must not reach SceneReport's render
      // (non-string children throw there). A clean all-string array
      // keeps its identity (selector stability); a mixed one filters
      // ONCE per source array and reuses that filtered array.
      if (value.every((el) => typeof el === 'string')) return value as string[];
      const cached = diagnosticsCacheRef.current;
      // Content fingerprint (round-50): identity + length alone would
      // serve a stale filtered copy when the SAME array is mutated in
      // place (an element swapped string<->non-string at the same
      // length) — require element-wise equality with the snapshot
      // taken at filter time.
      if (cached && cached.wid === mapKey && cached.source === value && cached.length === value.length
        && Array.isArray(cached.fingerprint) && cached.fingerprint.length === value.length
        // Object.is (round-51): a NaN element compares equal to itself, so
        // a NaN-carrying array keeps a STABLE fingerprint hit instead of
        // refiltering (and changing identity) on every selector call.
        && value.every((el, i) => Object.is(el, cached.fingerprint[i]))) return cached.result;
      const filtered = value.filter((el): el is string => typeof el === 'string');
      // Cache keyed by the MATCHED map key (round-55), not the raw
      // selected id: a padded selection (' w1 ') and its trimmed
      // twin ('w1') resolve to the same map entry, and keying by the
      // raw spelling missed/refiltered on every spelling flip.
      diagnosticsCacheRef.current = { wid: mapKey, source: value, length: value.length, fingerprint: [...value], result: filtered };
      return filtered;
    } catch { return undefined; }
  });
  const applyMonitorSource = useAppStore((s) => s.applyMonitorSource);
  const deleteWallpaper = useAppStore((s) => s.deleteWallpaper);
  const setWallpaperFavorite = useAppStore((s) => s.setWallpaperFavorite);
  const recoverFromWriteError = useAppStore((s) => s.recoverFromWriteError);
  const setLocalWallpaperProperty = useAppStore((s) => s.setLocalWallpaperProperty);
  const setLocalWallpaperAdjustments = useAppStore((s) => s.setLocalWallpaperAdjustments);
  const [applying, setApplying] = useState(false);
  const [removing, setRemoving] = useState(false);
  const removingRef = useRef(false);
  // Set-as-wallpaper focus recovery: applying disables (then, on success,
  // unmounts, swapping in the "Current" span) the focused button, dropping
  // focus to <body>. When the flight settles, hand focus to the same button
  // (failure), the favorite button, or the drawer close button (success swap).
  const applyBtnRef = useRef<HTMLButtonElement>(null);
  const favoriteBtnRef = useRef<HTMLButtonElement>(null);
  const applyHadFocusRef = useRef(false);
  const applyingRenderRef = useRef(false);
  applyingRenderRef.current = applying;
  const prevApplyingRef = useRef(false);
  // Apply away flag + modal deferral mirror the card star: a click/scroll
  // away during the flight cancels the settle refocus, and a settle under
  // an open modal (trust prompt) defers instead of forfeiting.
  const applyAwayRef = useRef(false);
  const applyModalSuppressedRef = useRef(false);
  // Settle is keyed to the wallpaper/source/monitor captured at apply
  // start: if the selection changed mid-flight, the settle must not drop
  // focus on the NEW selection's button.
  const selectionKey = photoSource ? '__photo__' : playlist ? `playlist:${playlistIdSnapshot}` : selectedWallpaperId;
  // Whether this selection is CURRENT on the selected display. Computed here
  // (before the apply-settle effect below) so the effect can depend on it: an
  // EXTERNAL apply (another surface) flips this while Apply is focused,
  // swapping the button for the "Current" span with no settle of our own.
  const current = ((): boolean => {
    try {
      if (photoSource) return monitor.sourceKind === 'photo_api';
      if (playlist) return trimmedIdEquals(monitor.sourcePlaylistId, playlistIdSnapshot);
      return monitor.sourceKind === 'workshop' && trimmedIdEquals(monitor.sourceWallpaperId, selectedWallpaperId);
    } catch { return false; }
  })();
  const prevCurrentRef = useRef<{ key: string; monitorId: string | undefined; current: boolean }>({ key: selectionKey, monitorId: monitor.id, current });
  const externalCurrentRef = useRef(false);
  // Selection/monitor the external flip was RECORDED under: consumption
  // (possibly deferred across a modal/selection/monitor change, during
  // which the stale-clear effect preserves the records expecting this
  // check) may only refocus when that recorded context is still current.
  const externalCurrentContextRef = useRef<{ key: string; monitorId: string | undefined } | null>(null);
  const applyContextRef = useRef<{ key: string; monitorId: string | undefined } | null>(null);
  // Remove settle is likewise keyed (captured wallpaper) + away-aware.
  const removeAwayRef = useRef(false);
  // Start-captured selection rides along (round-49) so the settle's
  // success read can fall back to it when the live selection read is
  // unreadable (throwing getter) instead of crashing the effect.
  const removeContextRef = useRef<{ wallpaperId: string; startWallpaperId?: string | null; startPlaylistId?: string | null; startPhoto?: boolean } | null>(null);
  const modalOpenPresentApply = useAnyModalOpen();
  useEffect(() => {
    const wasApplying = prevApplyingRef.current;
    prevApplyingRef.current = applying;
    // Cycle-start reset: a stale away record must not block this cycle.
    if (!wasApplying && applying) applyAwayRef.current = false;
    const settled = wasApplying && !applying;
    // External-current flip (same selection + display): Apply swaps to the
    // Current span without any settle of our own. Record it (a modal may
    // suppress the refocus below, like a settle) instead of missing it.
    const prevCurrent = prevCurrentRef.current;
    // Regardless of monitor identity: a disconnect can swap the selected
    // monitor for the fallback display that ALREADY shows this selection,
    // flipping current across the monitor change — the Apply unmounts
    // either way and its focus recovery must still fire.
    if (prevCurrent.key === selectionKey && !prevCurrent.current && current && !externalCurrentRef.current) {
      externalCurrentRef.current = true;
      externalCurrentContextRef.current = { key: selectionKey, monitorId: monitor.id };
    }
    prevCurrentRef.current = { key: selectionKey, monitorId: monitor.id, current };
    if (modalOpenPresentApply || anyModalOpenInDom()) {
      if (settled) applyModalSuppressedRef.current = true;
      return;
    }
    // Refocus for the external flip: the focused Apply button unmounted, so
    // land on Close (or the view heading) rather than stranding focus on
    // <body> — only when focus was actually lost there and not moved away.
    if (externalCurrentRef.current) {
      externalCurrentRef.current = false;
      const flipCtx = externalCurrentContextRef.current;
      externalCurrentContextRef.current = null;
      // Recorded-context check (the settle branch's key/monitor check,
      // for flips): a flip recorded under another selection/monitor —
      // preserved across the change by the stale-clear effect below —
      // must drop the records instead of refocusing this selection.
      if (flipCtx && (flipCtx.key !== selectionKey || flipCtx.monitorId !== monitor.id)) {
        applyHadFocusRef.current = false;
        applyAwayRef.current = false;
      } else if (applyHadFocusRef.current && document.activeElement === document.body && !applyAwayRef.current) {
        applyHadFocusRef.current = false;
        applyAwayRef.current = false;
        (closeRef.current ?? document.querySelector<HTMLElement>('.view-content h2[tabindex="-1"]'))?.focus();
        // This early return consumed the external flip: also clear the
        // modal-suppressed settle record here, or the stale record drives
        // the settle branch (`due`) on a later commit.
        applyModalSuppressedRef.current = false;
        return;
      } else if (applyHadFocusRef.current && document.activeElement !== document.body) {
        applyHadFocusRef.current = false;
      }
    }
    const due = settled || applyModalSuppressedRef.current;
    applyModalSuppressedRef.current = false;
    if (!due) return;
    // WKWebView mouse Apply: the click never focuses Apply, so focus stays
    // on Remove — whose disable (applying) dropped it to <body> and whose
    // own settle effect only watches `removing`. Refocus Remove here when
    // it held focus (leaving the record if Remove is still disabled by a
    // favorite flight, for that settle to consume).
    if (!applyHadFocusRef.current && removeHadFocusRef.current) {
      // Keyed settle (mirrors the Apply branch below): a selection/monitor
      // change mid-flight must not pair this settle with the new Remove.
      // The focus record itself is wallpaper-keyed too.
      if (removeHadFocusRef.current !== selectedWallpaperId) {
        removeHadFocusRef.current = null;
        return;
      }
      const removeCtx = applyContextRef.current;
      if (removeCtx && (removeCtx.key !== selectionKey || removeCtx.monitorId !== monitor.id)) {
        removeHadFocusRef.current = null;
        return;
      }
      if (document.activeElement === document.body && !applyAwayRef.current && !removeAwayRef.current) {
        const removeBtn = removeBtnRef.current;
        if (removeBtn && !removeBtn.disabled) {
          removeHadFocusRef.current = null;
          applyAwayRef.current = false;
          removeBtn.focus();
          return;
        }
        // Button still disabled by another flight: the ONE legitimate
        // defer — that flight's settle consumes the record. Every other
        // return path below (focus elsewhere, away recorded, button gone)
        // must clear it, or a stale pair steals focus at a later settle.
        if (removeBtn && removeBtn.disabled) return;
      }
      removeHadFocusRef.current = null;
      return;
    }
    if (!applyHadFocusRef.current) return;
    // Focus never left the Apply button (still the active element):
    // preserve the record instead of consuming it (WallpaperCard star
    // mirror) — no onFocus will re-arm it while the button simply stays
    // focused, and clearing it here ate the recovery a later
    // disable-drop/external flip needs.
    if (applyBtnRef.current && document.activeElement === applyBtnRef.current) return;
    applyHadFocusRef.current = false;
    const ctx = applyContextRef.current;
    if (ctx && (ctx.key !== selectionKey || ctx.monitorId !== monitor.id)) { applyAwayRef.current = false; return; }
    if (document.activeElement !== document.body) return;
    if (applyAwayRef.current) { applyAwayRef.current = false; return; }
    const btn = applyBtnRef.current;
    const favBtn = favoriteBtnRef.current;
    // Skip a disabled favorite button (a favorite write in flight at apply
    // settle): fall through to the close button, then the view heading.
    const target = (btn && !btn.disabled ? btn : null)
      ?? (favBtn && !favBtn.disabled ? favBtn : null)
      ?? closeRef.current
      ?? document.querySelector<HTMLElement>('.view-content h2[tabindex="-1"]');
    target?.focus();
  }, [applying, closeRef, modalOpenPresentApply, selectionKey, monitor.id, current, monitor.sourceKind]);
  // Stale external-current record clearing: the settle effect above runs
  // FIRST on a selection/monitor-change commit (consuming a genuine
  // same-selection flip); this effect then clears any surviving
  // applyHadFocus record from the PREVIOUS selection/monitor, so it can
  // never pair with a later external flip on the new selection.
  const prevApplyFocusContextRef = useRef({ key: selectionKey, monitorId: monitor.id });
  useEffect(() => {
    const prev = prevApplyFocusContextRef.current;
    prevApplyFocusContextRef.current = { key: selectionKey, monitorId: monitor.id };
    // Defer the clear while a settle is pending consumption: a settle
    // under an open modal records applyModalSuppressed (and an external
    // flip records externalCurrent) and the settle effect above returns
    // WITHOUT consuming applyHadFocusRef — wiping it here on a monitor
    // change would strand the deferred recovery when the modal closes.
    // The settle effect clears the record itself when it finally runs
    // (its key/monitor context check rejects cross-selection pairing).
    if (applyModalSuppressedRef.current || externalCurrentRef.current) return;
    if (prev.key !== selectionKey || prev.monitorId !== monitor.id) {
      // A monitor switch reuses the same Apply button node: when it still
      // HOLDS focus the record is live, not stale — wiping it here lost the
      // settle/external-flip recovery for a button the user is still on.
      // Re-derive from the element instead of blanket-clearing.
      const btn = applyBtnRef.current;
      applyHadFocusRef.current = !!btn && document.activeElement === btn;
    }
  }, [selectionKey, monitor.id]);
  // Favorite toggle: guarded by the shared pending registry (a card star
  // write in flight disables this toggle and vice versa).
  const favPending = useWallpaperFavoritePending(selectedWallpaperId);
  const favPendingRenderRef = useRef(false);
  favPendingRenderRef.current = favPending;
  const favHadFocusRef = useRef(false);
  // Keyed by wallpaperId: selection switching mid-write must not pair one
  // wallpaper's pending transition with another's settle.
  const prevFavPendingRef = useRef<{ id: string; pending: boolean }>({ id: '', pending: false });
  const favAwayRef = useRef(false);
  const favModalSuppressedRef = useRef(false);
  const drawerRef = useRef<HTMLElement>(null);
  // Drawer-open tracking for the remove settle: a user close during the
  // flight must not get a second onClose (App's closeDetails restores
  // opener focus over wherever the user has since moved). activeRef
  // reads the CURRENT open state at settle; the flag latches any close
  // during the flight, even if the drawer reopened afterwards.
  const activeRef = useRef(active);
  activeRef.current = active;
  const deleteClosedWhileFlightRef = useRef(false);
  useEffect(() => {
    if (!active) deleteClosedWhileFlightRef.current = true;
  }, [active]);
  const modalOpenPresent = useAnyModalOpen();
  const inModal = (node: Node | null | undefined): boolean =>
    anyModalOpenInDom() || (node instanceof Element && !!node.closest?.('[aria-modal="true"], .modal-backdrop'));
  // Away tracking mirroring WallpaperCard's star: pointer/wheel/keyboard
  // scroll/arrows away during the favorite flight, and a real focus move
  // outside the drawer, end recovery; a modal merely suppresses it.
  useEffect(() => {
    const onFocusIn = (event: FocusEvent) => {
      const target = event.target;
      if (!(target instanceof Node) || !drawerRef.current) return;
      if (drawerRef.current.contains(target)) { favAwayRef.current = false; applyAwayRef.current = false; removeAwayRef.current = false; return; }
      if (!inModal(target)) {
        favHadFocusRef.current = false; favAwayRef.current = false;
        applyHadFocusRef.current = false; applyAwayRef.current = false;
        removeHadFocusRef.current = null; removeAwayRef.current = false;
      }
    };
    const onPointerDown = (event: Event) => {
      const target = event.target;
      const outside = !!(target instanceof Node && drawerRef.current && !drawerRef.current.contains(target));
      if (outside) {
        if (!inModal(target)) {
          favAwayRef.current = true;
          if (applyingRenderRef.current) applyAwayRef.current = true;
          if (removingRenderRef.current) removeAwayRef.current = true;
        }
      } else {
        favAwayRef.current = false; applyAwayRef.current = false; removeAwayRef.current = false;
      }
    };
    const onWheel = (event: Event) => {
      const target = event.target;
      if (target instanceof Node && drawerRef.current && !drawerRef.current.contains(target) && !inModal(target)) {
        favAwayRef.current = true;
        if (applyingRenderRef.current) applyAwayRef.current = true;
        if (removingRenderRef.current) removeAwayRef.current = true;
      }
    };
    const onKeyDown = (event: Event) => {
      const key = (event as KeyboardEvent).key;
      if (key !== 'PageDown' && key !== 'PageUp' && key !== 'Home' && key !== 'End' && key !== ' ' && key !== 'Spacebar'
        && key !== 'ArrowLeft' && key !== 'ArrowRight' && key !== 'ArrowUp' && key !== 'ArrowDown') return;
      if (document.activeElement !== document.body && event.target !== document.body) return;
      if (inModal(event.target as Node)) return;
      if (favPendingRenderRef.current) favAwayRef.current = true;
      if (applyingRenderRef.current) applyAwayRef.current = true;
      if (removingRenderRef.current) removeAwayRef.current = true;
    };
    document.addEventListener('focusin', onFocusIn);
    document.addEventListener('pointerdown', onPointerDown, true);
    document.addEventListener('wheel', onWheel, true);
    document.addEventListener('keydown', onKeyDown, true);
    return () => {
      document.removeEventListener('focusin', onFocusIn);
      document.removeEventListener('pointerdown', onPointerDown, true);
      document.removeEventListener('wheel', onWheel, true);
      document.removeEventListener('keydown', onKeyDown, true);
    };
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, []);
  useEffect(() => {
    const currentId = selectedWallpaperId;
    const prev = prevFavPendingRef.current;
    const sameId = prev.id === currentId;
    const cycleStart = sameId && !prev.pending && favPending;
    const settled = sameId && prev.pending && !favPending;
    prevFavPendingRef.current = { id: currentId, pending: favPending };
    if (cycleStart) favAwayRef.current = false;
    // Selection reset: the previous wallpaper's had-focus/away records must
    // not pair with the new wallpaper's settle.
    if (!sameId) { favModalSuppressedRef.current = false; favHadFocusRef.current = false; favAwayRef.current = false; removeHadFocusRef.current = null; }
    if (modalOpenPresent || anyModalOpenInDom()) {
      if (settled) favModalSuppressedRef.current = true;
      return;
    }
    const due = settled || favModalSuppressedRef.current;
    favModalSuppressedRef.current = false;
    if (!due) return;
    // WKWebView mouse Favorite: focus stayed on Remove, whose disable
    // (favPending) dropped it to <body> — the favorite settle must hand
    // focus back to Remove when it held focus (leaving the record if an
    // apply flight still disables it, for that settle to consume).
    if (!favHadFocusRef.current && removeHadFocusRef.current) {
      // Selection-keyed (see removeHadFocusRef): a record keyed to another
      // wallpaper must not pair with this settle and yank focus to the
      // new selection's Remove button.
      if (removeHadFocusRef.current !== currentId) {
        removeHadFocusRef.current = null;
        return;
      }
      if (document.activeElement === document.body && !favAwayRef.current && !removeAwayRef.current) {
        const removeBtn = removeBtnRef.current;
        if (removeBtn && !removeBtn.disabled) {
          removeHadFocusRef.current = null;
          favAwayRef.current = false;
          removeBtn.focus();
          return;
        }
        // Button still disabled by another flight: legitimately defer to
        // that settle. Focus-elsewhere/away/button-gone clears instead,
        // so no stale pair survives into a later settle.
        if (removeBtn && removeBtn.disabled) return;
      }
      removeHadFocusRef.current = null;
      return;
    }
    if (!favHadFocusRef.current) return;
    // Focus never left the Favorite button: preserve the record instead
    // of consuming it (WallpaperCard star mirror — see the Apply settle
    // above), or a later disable-drop settle loses its recovery rights.
    if (favoriteBtnRef.current && document.activeElement === favoriteBtnRef.current) return;
    favHadFocusRef.current = false;
    const activeEl = document.activeElement;
    if (activeEl !== document.body && activeEl !== favoriteBtnRef.current) { favAwayRef.current = false; return; }
    if (favAwayRef.current) { favAwayRef.current = false; return; }
    if (activeEl !== document.body) return;
    const btn = favoriteBtnRef.current;
    if (btn && !btn.disabled) btn.focus();
  }, [favPending, modalOpenPresent, selectedWallpaperId]);
  // Remove settle refocus: cancel/failure → the Remove button; success →
  // the drawer close button (or view heading when the drawer is gone).
  const removeBtnRef = useRef<HTMLButtonElement>(null);
  // Keyed by wallpaper id (null = no record): a plain boolean for
  // wallpaper A survived a selection switch and let B's favorite/apply
  // settle yank focus to B's Remove. Only a record for the CURRENT
  // wallpaper may pair with a settle.
  const removeHadFocusRef = useRef<string | null>(null);
  const removingRenderRef = useRef(false);
  removingRenderRef.current = removing;
  const removeOutcomeRef = useRef<'cancel' | 'failure' | 'success' | null>(null);
  // WKWebView mouse Remove: the click does not focus Remove, so focus
  // stays on Favorite/Apply — whose disable (removing) then drops it to
  // <body> (Favorite's blur also clears its had-focus record). Captured
  // AT REMOVE START (pre-disable): on a cancel/failure settle with focus
  // stranded on <body>, refocus this element instead of stranding.
  const removePreFocusRef = useRef<HTMLElement | null>(null);
  const removeModalSuppressedRef = useRef(false);
  const prevRemovingRef = useRef(false);
  useEffect(() => {
    const wasRemoving = prevRemovingRef.current;
    prevRemovingRef.current = removing;
    const settled = wasRemoving && !removing;
    // Modal deferral (mirrors apply/favorite): a settle landing under an
    // open modal is suppressed, not forfeited — outcome and had-focus
    // survive until the modal closes and this effect re-runs.
    if (modalOpenPresent || anyModalOpenInDom()) {
      if (settled) removeModalSuppressedRef.current = true;
      return;
    }
    const due = settled || removeModalSuppressedRef.current;
    removeModalSuppressedRef.current = false;
    if (!due) return;
    const outcome = removeOutcomeRef.current;
    removeOutcomeRef.current = null;
    if (document.activeElement !== document.body) {
      // Still focused on Remove itself: preserve the had-focus record
      // (round-55, Apply/Favorite settle parity above) so a later
      // favorite/apply settle can still reclaim it; a real move
      // elsewhere clears it as before.
      if (!(removeBtnRef.current && document.activeElement === removeBtnRef.current)) {
        removeHadFocusRef.current = null; removeAwayRef.current = false; removePreFocusRef.current = null;
      }
      return;
    }
    // Away-aware: a click/scroll away during the remove flight cancels the
    // refocus (success included — App's drawer-close restore owns that path).
    if (removeAwayRef.current) { removeAwayRef.current = false; removeHadFocusRef.current = null; removePreFocusRef.current = null; return; }
    if (outcome === 'success') {
      removeHadFocusRef.current = null;
      removePreFocusRef.current = null;
      // Same context check as the cancel/failure branch below (:378
      // pattern), widened to the live selection: a selection switch
      // mid-flight (to another wallpaper, a playlist, or the photo source)
      // must not steal focus to the NEW selection drawer's Close button.
      // The two legitimate success contexts are still-showing-captured and
      // our own delete scrub (every selection cleared) — both keep the
      // Close/heading landing.
      const successCtx = removeContextRef.current;
      if (successCtx) {
        // Guarded settle read (round-49): a throwing live-selection
        // read must not crash the settle effect — fall back to the
        // START-captured selection carried in the remove context
        // (delete started on the captured wallpaper, nothing else
        // selected → our own scrub).
        const liveRaw = captureLiveSelection();
        if (!liveRaw) {
          const startWasOwnScrub = idsMatchTrimmed(successCtx.startWallpaperId ?? null, successCtx.wallpaperId)
            && !successCtx.startPlaylistId && !successCtx.startPhoto;
          if (!startWasOwnScrub) return;
        } else {
          // Per-field partial snapshot (round-50): readable live
          // fields judge live; unreadable ones fall back per-field
          // to the start capture carried in the remove context.
          const live = withStartFallback(liveRaw, {
            wallpaperId: successCtx.startWallpaperId ?? null,
            playlistId: successCtx.startPlaylistId ?? null,
            photo: successCtx.startPhoto ?? false,
          });
          const stillCaptured = idsMatchTrimmed(live.wallpaperId, successCtx.wallpaperId) && !live.playlistId && !live.photo;
          const ownScrub = !live.wallpaperId && !live.playlistId && !live.photo;
          if (!stillCaptured && !ownScrub) return;
        }
      }
      (closeRef.current ?? document.querySelector<HTMLElement>('.view-content h2[tabindex="-1"]'))?.focus();
      return;
    }
    if (!removeHadFocusRef.current) {
      // WKWebView mouse Remove: focus was on Favorite/Apply at remove
      // start (captured pre-disable) and Remove's own record never fired.
      // Refocus the captured element when it is still usable for THIS
      // wallpaper; fall back to Close/heading rather than stranding on
      // <body> when it unmounted or is still disabled.
      const restoreEl = removePreFocusRef.current;
      removePreFocusRef.current = null;
      if (!restoreEl) return;
      const ctx = removeContextRef.current;
      if (ctx && !idsMatchTrimmed(ctx.wallpaperId, selectedWallpaperId)) return;
      if (restoreEl.isConnected && !(restoreEl as HTMLButtonElement).disabled) { restoreEl.focus(); return; }
      (closeRef.current ?? document.querySelector<HTMLElement>('.view-content h2[tabindex="-1"]'))?.focus();
      return;
    }
    removeHadFocusRef.current = null;
    removePreFocusRef.current = null;
    // Keyed settle: selection changed mid-flight — drop instead of focusing
    // the new wallpaper's Remove button.
    const ctx = removeContextRef.current;
    if (ctx && !idsMatchTrimmed(ctx.wallpaperId, selectedWallpaperId)) return;
    const btn = removeBtnRef.current;
    if (btn && !btn.disabled) btn.focus();
    else (closeRef.current ?? document.querySelector<HTMLElement>('.view-content h2[tabindex="-1"]'))?.focus();
  }, [removing, closeRef, selectedWallpaperId, modalOpenPresent]);

  if (!photoSource && !selected && !playlist) return null;
  // Guarded item count: a foreign playlist entry with missing/non-array
  // (or throwing) `items` reads as 0 instead of throwing at render.
  const playlistItemCount = ((): number => {
    try { return playlist && Array.isArray(playlist.items) ? playlist.items.length : 0; } catch { return 0; }
  })();
  // Non-string guard: a foreign playlist/wallpaper entry with a numeric/
  // object (or throwing-getter) name/title must fall back to a generic
  // label instead of crashing the <h3> render (or toasting "[object
  // Object]" on apply).
  const title = ((): string => {
    try {
      if (photoSource) return 'Ian Truong Photography';
      if (playlist) {
        const playlistName: unknown = playlist.name;
        return typeof playlistName === 'string' && playlistName !== '' ? playlistName : 'Playlist';
      }
      const wallpaperTitle: unknown = selected!.title;
      return typeof wallpaperTitle === 'string' && wallpaperTitle !== '' ? wallpaperTitle : 'Wallpaper';
    } catch { return photoSource ? 'Ian Truong Photography' : playlist ? 'Playlist' : 'Wallpaper'; }
  })();
  // Guarded facts reads: a foreign wallpaper entry with throwing
  // `type`/`bytes`/`windowsOnly` getters must degrade to empty
  // labels instead of throwing out of the render.
  const factsTypeLabel = ((): string => {
    try { return canonicalWallpaperTypeLabel(selected?.type); } catch { return ''; }
  })();
  // Guarded raw type for the apply entry's trust classification
  // (round-48): a throwing `type` read at apply entry must not escape
  // apply() before its try/finally registry arms.
  const selectedType: unknown = ((): unknown => {
    try { return selected?.type; } catch { return undefined; }
  })();
  const factsBytesLabel = ((): string => {
    try { return formatBytes(selected?.bytes as number); } catch { return '0 MB'; }
  })();
  const factsWindowsOnly = ((): boolean => {
    try { return !!selected?.windowsOnly; } catch { return false; }
  })();
  // Guarded remaining selected reads (round-47): throwing getters for
  // isFavorite/previewPath/projectJson/installDir/userProperties/
  // adjustments/wallpaperId must degrade to neutral fallbacks instead
  // of throwing out of render (the JSX below reads only these locals).
  // selectedWallpaperId is the guarded local defined above (with the
  // selectors) so the settle effects/deps could key on it.
  const selectedIsFavorite = ((): boolean => {
    try { return !!selected?.isFavorite; } catch { return false; }
  })();
  const selectedPreviewSrc = ((): string | undefined => {
    try { return selected ? wallpaperPreviewSrc(selected) : undefined; } catch { return undefined; }
  })();
  const selectedProjectJson = ((): ProjectJsonSchema => {
    try {
      const v: unknown = selected?.projectJson;
      return v && typeof v === 'object' && !Array.isArray(v) ? v as ProjectJsonSchema : {} as ProjectJsonSchema;
    } catch { return {} as ProjectJsonSchema; }
  })();
  const selectedInstallDir = ((): string | undefined => {
    try {
      const v: unknown = selected?.installDir;
      return typeof v === 'string' ? v : undefined;
    } catch { return undefined; }
  })();
  const selectedUserProperties = ((): Record<string, string | number | boolean> => {
    try {
      const v: unknown = selected?.userProperties;
      return v && typeof v === 'object' && !Array.isArray(v) ? v as Record<string, string | number | boolean> : {};
    } catch { return {}; }
  })();
  const selectedAdjustments = ((): UniversalAdjustments => {
    try {
      const v: unknown = selected?.adjustments;
      if (v && typeof v === 'object' && !Array.isArray(v)) return v as UniversalAdjustments;
    } catch { /* fall through to defaults */ }
    return {
      volume: 1, muted: false, audioSensitivity: 1, playbackSpeed: 1, fitMode: 'fill',
      zoom: 1, offsetX: 0, offsetY: 0, brightness: 0, contrast: 1, saturation: 1, hueShift: 0,
    };
  })();
  const selectedWorkshopId = ((): string | undefined => {
    try {
      const v: unknown = selected?.workshopId;
      return typeof v === 'string' && v !== '' ? v : undefined;
    } catch { return undefined; }
  })();
  const source: WallpaperSource = photoSource ? { kind: 'photo_api' }
    : playlist ? { kind: 'playlist', playlistId: playlistIdSnapshot as string } : { kind: 'workshop', wallpaperId: selectedWallpaperId };
  const apply = async () => {
    // Shared removing registry (WallpaperCard parity): a removal in
    // flight from ANY surface (card, another drawer instance) refuses
    // this apply at entry, not only this instance's local removing flag.
    const entryWallpaperId = selected ? selectedWallpaperId : undefined;
    if (!monitor.id || current || applying || removingRef.current
      || (entryWallpaperId !== undefined && isWallpaperRemoving(entryWallpaperId))) return;
    applyContextRef.current = { key: selectionKey, monitorId: monitor.id };
    // Shared registry (see isApplyInFlightForWallpaper): a Remove started
    // from a remounted drawer instance must see this flight even after
    // this instance's local `applying` state is gone.
    const applyingWallpaperId = selected ? selectedWallpaperId : undefined;
    // Entry guard on the shared registry: an apply already in flight
    // for this wallpaper (another drawer instance) refuses this start
    // instead of double-applying over it (local `applying` above only
    // sees THIS instance).
    let beganDrawerApply = false;
    if (applyingWallpaperId) {
      beganDrawerApply = beginDrawerApply(applyingWallpaperId);
      if (!beganDrawerApply) return;
    }
    setApplying(true);
    try {
      // Plain snapshot to the trust check (round-53): the live store
      // entry's getters must not be re-read (and possibly vary/throw)
      // across the prompt/fingerprint awaits inside
      // ensureApplicationTrusted — it gets one plain
      // {wallpaperId,title,type} copy from the render-time locals.
      const trustedSnapshot: Pick<WallpaperItem, 'wallpaperId' | 'title' | 'type'> = {
        wallpaperId: applyingWallpaperId ?? selectedWallpaperId,
        title,
        type: selectedType as WallpaperItem['type'],
      };
      if (selected && isApplicationWallpaperType(selectedType) && !await ensureApplicationTrusted(trustedSnapshot)) {
        // Guarded title (the render-time `title` above): a throwing
        // `title` getter must not turn this info toast into the
        // catch's error toast.
        toast.info(`“${title}” was not run — it needs your trust first.`);
        return;
      }
      // A removal may have started while the trust prompt was up: never
      // apply a wallpaper that is being removed (contradictory toasts).
      // Consult the shared registry too — a removal started from another
      // surface/instance leaves this instance's removingRef false.
      if (removingRef.current || (applyingWallpaperId !== undefined && isWallpaperRemoving(applyingWallpaperId))) return;
      await applyMonitorSource(monitor.id, source);
      toast.success(`Now showing ${title}`);
    } catch (err) { toast.error(err, `Could not set ${title}`); }
    finally {
      if (beganDrawerApply && applyingWallpaperId) endDrawerApply(applyingWallpaperId);
      setApplying(false);
    }
  };
  const remove = async () => {
    // Guarded entry reads (round-47): wallpaperId/workshopId come from
    // the render-time guarded locals — a throwing getter on the entry
    // must not escape remove() before its try/finally registry arms.
    if (!selected || removingRef.current || favPendingRenderRef.current || applyingRenderRef.current
      || isApplyInFlightForWallpaper(selectedWallpaperId, selectedWorkshopId)) return;
    const capturedWallpaperId = selectedWallpaperId;
    // Title snapshot at remove entry (round-48): the confirm and the
    // success toast name the guarded render-time title — a live
    // `selected.title` re-read could throw (malformed entry) or name
    // a different wallpaper after a mid-flight selection switch.
    const removeTitleSnapshot = title;
    // Selection at remove start: the delete's own scrub clears
    // selectedWallpaperId BEFORE the success check below, so the close
    // decision must recognise "selection null because OUR delete scrubbed
    // it" (captured selection, now empty) as still-showing-captured —
    // otherwise onClose never fires, App's detailsOpen latch stays set,
    // and a later selection resurrects the drawer (focus to Close).
    const selectionAtStart = ((): { wallpaperId: string | null; playlistId: string | null; photo: boolean } => {
      // Guarded capture (round-48, per-field round-49): a throwing
      // getState/selection read must not escape remove() before its
      // registry arms — an unreadable field reads as null (no
      // own-scrub for that field) instead of voiding the capture.
      let s: ReturnType<typeof useAppStore.getState> | null = null;
      try { s = useAppStore.getState(); } catch { s = null; }
      const field = <T,>(read: () => T, fallback: T): T => { try { return read(); } catch { return fallback; } };
      return {
        wallpaperId: s ? field(() => s.selectedWallpaperId, null) : null,
        playlistId: s ? field(() => s.selectedPlaylistId, null) : null,
        photo: s ? field(() => s.selectedPhotoSource, false) : false,
      };
    })();
    // Drawer-open gate for the success onClose: captured at remove
    // start and rechecked at settle (still open + never closed during
    // the flight), so a user close mid-delete is not followed by a
    // second closeDetails restoring App's opener focus.
    const drawerOpenAtDeleteStart = active;
    deleteClosedWhileFlightRef.current = !active;
    const shouldCloseAfterDelete = (stillCaptured: boolean, ownScrub: boolean): boolean =>
      (stillCaptured || ownScrub) && drawerOpenAtDeleteStart && activeRef.current && !deleteClosedWhileFlightRef.current;
    // Shared removing registry: this card's star (and any other surface's
    // remove for the same wallpaper) must see the removal in flight.
    if (!beginWallpaperRemoving(capturedWallpaperId)) return;
    // Capture the WKWebView mouse-Remove focus holder (Favorite/Apply)
    // BEFORE the removing disable drops it to <body> (see the settle
    // effect's removePreFocusRef branch).
    {
      const activeAtStart = document.activeElement;
      removePreFocusRef.current = (activeAtStart === favoriteBtnRef.current || activeAtStart === applyBtnRef.current)
        ? activeAtStart as HTMLElement
        : null;
    }
    removeContextRef.current = {
      wallpaperId: capturedWallpaperId,
      startWallpaperId: selectionAtStart.wallpaperId,
      startPlaylistId: selectionAtStart.playlistId,
      startPhoto: selectionAtStart.photo,
    };
    removeAwayRef.current = false;
    removingRef.current = true;
    setRemoving(true);
    removeOutcomeRef.current = 'cancel';
    // Content fingerprint captured AT CONFIRM time (round-55,
    // SourceDetails playlist-delete parity): the fingerprint of the
    // LIVE store copy (falling back to the captured render selection —
    // the current-or-captured copy) lets the post-confirm recheck
    // below abort when the live entry changed while the confirm was
    // up (edited/replaced elsewhere) instead of deleting a different
    // incarnation by id alone. Guarded reads: an unreadable entry
    // yields no copy / an unprovable (undefined) fingerprint.
    const findLiveWallpaperById = (id: string): unknown => {
      try {
        const list: unknown = useAppStore.getState().wallpapers;
        if (!Array.isArray(list)) return undefined;
        return list.find((w) => { try { return !!w && trimmedIdEquals((w as { wallpaperId?: unknown }).wallpaperId, id); } catch { return false; } });
      } catch { return undefined; }
    };
    const fingerprintOfWallpaper = (entry: unknown): string | undefined => {
      try { return JSON.stringify(entry); } catch { return undefined; }
    };
    const liveCopyAtConfirm = findLiveWallpaperById(capturedWallpaperId);
    const capturedDeleteFingerprint = fingerprintOfWallpaper(liveCopyAtConfirm ?? selected);
    try {
      const ok = await confirmAction(`Remove “${removeTitleSnapshot}” from your library?`, 'Remove', 'This deletes its files from this computer.');
      if (!ok) return;
      // A favorite write may have started (card star) while the confirm was open.
      if (favPendingRenderRef.current) { removeOutcomeRef.current = 'cancel'; return; }
      // An apply may have started while the confirm was open: removing then
      // would race it and produce contradictory Removed/Now-showing toasts.
      // Check the shared/card apply-in-flight registry too, not only this
      // instance's local applying flag (an apply from another surface, or
      // a previous drawer instance, leaves the local flag false).
      if (applyingRenderRef.current || isApplyInFlightForWallpaper(capturedWallpaperId, selectedWorkshopId)) { removeOutcomeRef.current = 'cancel'; return; }
      // Post-confirm existence recheck (round-55): the wallpaper may
      // have been removed elsewhere while the confirm was up — abort
      // BEFORE the backend delete instead of erroring on a missing id.
      // Only a fully readable list with no trim-match proves absence;
      // an unreadable/non-array list proves nothing (fail-closed
      // exists, the backend owns the verdict).
      let wallpaperProvablyGone = false;
      try {
        const liveList: unknown = useAppStore.getState().wallpapers;
        if (Array.isArray(liveList)) {
          wallpaperProvablyGone = !liveList.some((w) => { try { return !!w && trimmedIdEquals((w as { wallpaperId?: unknown }).wallpaperId, capturedWallpaperId); } catch { return false; } });
        }
      } catch { wallpaperProvablyGone = false; }
      if (wallpaperProvablyGone) {
        toast.error(new Error('This wallpaper was already removed from your library, so it was not removed again.'), 'Wallpaper removed elsewhere');
        return;
      }
      // Content-fingerprint recheck (round-55): the live entry changed
      // under the same id while the confirm was up — abort instead of
      // deleting an incarnation the user never confirmed against. An
      // unprovable capture (undefined) keeps the plain existence
      // semantics above.
      if (capturedDeleteFingerprint !== undefined) {
        const liveCopyNow = findLiveWallpaperById(capturedWallpaperId);
        if (liveCopyNow !== undefined && fingerprintOfWallpaper(liveCopyNow) !== capturedDeleteFingerprint) {
          toast.error(new Error('This wallpaper was changed elsewhere, so it was not removed.'), 'Wallpaper changed elsewhere');
          return;
        }
      }
      removeOutcomeRef.current = 'failure';
      await deleteWallpaper(capturedWallpaperId);
      removeOutcomeRef.current = 'success';
      toast.success(`Removed ${removeTitleSnapshot}`);
      // Close if the drawer still shows the captured wallpaper — OR the
      // selection is now null because OUR delete scrubbed it (the scrub
      // lands before this check, so ===captured alone never fires). A
      // mid-flight switch to a DIFFERENT selection (another wallpaper,
      // playlist, or the photo source) must not close its drawer.
      // Guarded settle read (round-49): a throwing live-selection
      // read must not escape into the catch as a failed delete —
      // fall back to the START-captured selection (delete started on
      // the captured wallpaper, nothing else selected → own scrub).
      // Trim-key close comparisons: captured/start/live ids may carry
      // different padding for the same wallpaper.
      const liveSelRaw = captureLiveSelection();
      let stillCaptured = false;
      let ownScrub = false;
      if (!liveSelRaw) {
        ownScrub = trimmedIdEquals(selectionAtStart.wallpaperId, capturedWallpaperId)
          && !selectionAtStart.playlistId && !selectionAtStart.photo;
      } else {
        // Per-field partial snapshot (round-50): readable live fields
        // judge live; unreadable ones fall back to the start capture.
        const liveSel = withStartFallback(liveSelRaw, selectionAtStart);
        stillCaptured = trimmedIdEquals(liveSel.wallpaperId, capturedWallpaperId) && !liveSel.photo && !liveSel.playlistId;
        ownScrub = !liveSel.wallpaperId && !liveSel.photo && !liveSel.playlistId
          && trimmedIdEquals(selectionAtStart.wallpaperId, capturedWallpaperId);
      }
      if (shouldCloseAfterDelete(stillCaptured, ownScrub)) onClose();
    } catch (err) {
      // Post-row backend failure ("Removed from library but deleting
      // files …" — the library row is already gone and the store already
      // scrubbed local state before rethrowing): the wallpaper WAS
      // removed, so treat it as deleted (info toast + close decision,
      // settle outcome success) like the playlist post-row handling —
      // a plain "Could not remove" would mislead and strand the outcome
      // as failure. Row-gone in the store is the other proof (the store
      // scrubs only on a confirmed post-row deletion).
      const message = safeErrorText(err);
      let rowGone = false;
      try {
        const liveWallpapers: unknown = useAppStore.getState().wallpapers;
        rowGone = Array.isArray(liveWallpapers)
          && !liveWallpapers.some((w) => { try { return !!w && trimmedIdEquals((w as { wallpaperId?: unknown }).wallpaperId, capturedWallpaperId); } catch { return false; } });
      } catch { rowGone = false; }
      if (message.startsWith('Removed from library but') || rowGone) {
        removeOutcomeRef.current = 'success';
        toast.info(message);
        const liveSelCatchRaw = captureLiveSelection();
        let stillCaptured = false;
        let ownScrub = false;
        if (!liveSelCatchRaw) {
          ownScrub = trimmedIdEquals(selectionAtStart.wallpaperId, capturedWallpaperId)
            && !selectionAtStart.playlistId && !selectionAtStart.photo;
        } else {
          // Per-field partial snapshot (round-50 parity, see above).
          const liveSelCatch = withStartFallback(liveSelCatchRaw, selectionAtStart);
          stillCaptured = trimmedIdEquals(liveSelCatch.wallpaperId, capturedWallpaperId) && !liveSelCatch.photo && !liveSelCatch.playlistId;
          ownScrub = !liveSelCatch.wallpaperId && !liveSelCatch.photo && !liveSelCatch.playlistId
            && trimmedIdEquals(selectionAtStart.wallpaperId, capturedWallpaperId);
        }
        if (shouldCloseAfterDelete(stillCaptured, ownScrub)) onClose();
      } else {
        toast.error(err, 'Could not remove');
      }
    }
    finally {
      endWallpaperRemoving(capturedWallpaperId);
      removingRef.current = false;
      setRemoving(false);
    }
  };

  return (
    <aside ref={drawerRef} className="inspector-drawer" aria-label="Wallpaper details">
      <div className="inspector-heading">
        <span>Wallpaper details</span>
        <button type="button" ref={closeRef} className="icon-button" aria-label="Close wallpaper details" onClick={onClose}><X size={16} /></button>
      </div>
      <div className="inspector-selection">
        <h3>{title}</h3>
        {playlist && <div className="inspector-facts">Playlist · {plural(playlistItemCount, 'item')}</div>}
        {selected && (
          <div className="inspector-facts">
            {factsTypeLabel} · {factsBytesLabel}{factsWindowsOnly ? ' · Windows only' : ''}
          </div>
        )}
        <div className="inspector-buttons">
          {current ? (
            <span className="inspector-current"><Check size={14} /> Current on this display</span>
          ) : (
            <button type="button" ref={applyBtnRef} className="button button-primary" disabled={!monitor.id || applying || removing}
              onFocus={() => { applyHadFocusRef.current = true; favHadFocusRef.current = false; removeHadFocusRef.current = null; }}
              onBlur={(event) => {
                if (applyingRenderRef.current) return;
                // Blur to <body> (relatedTarget null) is focus LOST to a
                // swap/unmount — keep the record so the settle / external-
                // current refocus above can still fire. A blur INTO another
                // element is a deliberate move away and clears it.
                if (event.relatedTarget === null) return;
                if (!(event.relatedTarget instanceof Node && event.currentTarget.contains(event.relatedTarget))) applyHadFocusRef.current = false;
              }}
              onClick={() => void apply()}>
              {applying ? 'Applying…' : 'Set as wallpaper'}
            </button>
          )}
          {selected && (
            <button type="button" ref={favoriteBtnRef} className="button" aria-pressed={selectedIsFavorite} disabled={favPending || removing} aria-busy={favPending || undefined}
              onFocus={() => { favHadFocusRef.current = true; favAwayRef.current = false; applyHadFocusRef.current = false; removeHadFocusRef.current = null; }}
              onBlur={(event) => {
                if (favPendingRenderRef.current) return;
                if (!(event.relatedTarget instanceof Node && event.currentTarget.contains(event.relatedTarget))) favHadFocusRef.current = false;
              }}
              onClick={async () => {
                // Shared removing registry (card-star parity): a removal
                // in flight from any surface refuses this favorite at
                // entry, not only this instance's local removing flag.
                if (removingRef.current || isWallpaperRemoving(selectedWallpaperId)) return;
                const wallpaperId = selectedWallpaperId;
                if (!wallpaperId || !beginWallpaperFavorite(wallpaperId)) return;
                try { await setWallpaperFavorite(wallpaperId, !selectedIsFavorite); }
                catch (e) { toast.error(e, 'Could not update favorites'); }
                finally { endWallpaperFavorite(wallpaperId); }
              }}>
              <Star size={14} fill={selectedIsFavorite ? 'currentColor' : 'none'} />{selectedIsFavorite ? 'Favorited' : 'Add to favorites'}
            </button>
          )}
        </div>
      </div>
      {photoSource ? (
        <div className="photo-source-inspector">
          {photoPreview && <Thumb src={photoPreview} alt="Current photo" height={144} contain />}
          <PhotoSourceSettings onMore={() => onNavigate('photos')} />
        </div>
      ) : playlist ? (
        <PlaylistDetails key={playlistIdSnapshot} playlist={playlist} onClose={onClose} onMore={() => onNavigate('playlists')} onPlaylistDeleted={onPlaylistDeleted} active={active} />
      ) : selected && (
        <>
          <div className="inspector-preview"><Thumb src={selectedPreviewSrc} alt={title} height={150} /></div>
          <SceneReport messages={diagnostics} />
          <PresetBar key={`presets:${selectedWallpaperId}`} wallpaperId={selectedWallpaperId} />
          <PropertyInspector key={`properties:${selectedWallpaperId}`} active={active} wallpaperId={selectedWallpaperId}
            project={selectedProjectJson} installDir={selectedInstallDir} values={selectedUserProperties} adjustments={selectedAdjustments}
            onWriteError={(error) => void recoverFromWriteError(error, selectedWallpaperId)}
            onDialogError={(error) => toast.error(error, 'Could not open file picker')}
            onPropertyChange={(k, v) => setLocalWallpaperProperty(selectedWallpaperId, k, v)}
            onAdjustmentChange={(next) => setLocalWallpaperAdjustments(selectedWallpaperId, next)} />
          <div className="inspector-danger">
            <button type="button" ref={removeBtnRef} className="button button-danger-quiet" disabled={removing || favPending || applying} aria-busy={removing}
              onFocus={() => { removeHadFocusRef.current = selectedWallpaperId; applyHadFocusRef.current = false; favHadFocusRef.current = false; }}
              onBlur={(event) => {
                // Disable-blurs from ANY flight that disables Remove
                // (removing, applying, favPending — e.g. a WKWebView mouse
                // Apply/Fav click that left focus here) must keep the
                // record: those settles refocus Remove above.
                if (removingRenderRef.current || applyingRenderRef.current || favPendingRenderRef.current) return;
                if (!(event.relatedTarget instanceof Node && event.currentTarget.contains(event.relatedTarget))) removeHadFocusRef.current = null;
              }}
              onClick={() => void remove()}>
              <Trash2 size={14} /> {removing ? 'Removing…' : 'Remove from library…'}
            </button>
          </div>
        </>
      )}
    </aside>
  );
};
