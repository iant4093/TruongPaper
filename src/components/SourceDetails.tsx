// Details-drawer panels for the Photography source and for playlists, so their settings can be
// changed right there instead of on another page.
import React, { useEffect, useRef, useState, useSyncExternalStore } from 'react';
import { SkipForward, Trash2 } from 'lucide-react';
import { FIT_MODE_HINT, FIT_MODE_LABEL, PHOTO_POOL_OPTIONS, PHOTO_ROTATION_INTERVALS, TRANSITION_LABEL, plural, rustTrim } from '../lib/format';
import { currentWallpaperForMonitor, isApplicationWallpaperType, useAppStore } from '../store/useAppStore';
import { confirmAction, toast } from '../store/feedback';
import type { AppSettings, FilterMode, FitMode, Playlist, TransitionType } from '../types/ipc';
import { bumpSavingCount, isBackupImporting, useSettingsBusy } from './settingsBusy';
import { Dropdown } from './Dropdown';
import { PlaylistEditor, TRANSITION_LENGTHS, playlistIsValid, type PlaylistModeStash } from './PlaylistEditor';
import { isAnyPlaylistsBusy, setPlaylistsBusy, usePlaylistsBusy } from './playlistsBusy';
import { ToggleRow } from './ui';
import { geometryOriginMonitor, isSpanEligibleMonitor, routedSpanPhoto, spanSourceMonitor } from './views/MonitorsView';

const saved = (action: Promise<unknown>) => action.then(() => toast.success('Saved'), (err) => toast.error(err));

/** Settings write through the backup-import gate (see settingsBusy): a
 *  backup restore replaces settings wholesale, so a write landing
 *  mid-restore must reject instead of reporting success and being
 *  overwritten. Bumps the shared saving counter around the write. */
const gatedSettingsSave = async (
  save: (patch: Partial<AppSettings>) => Promise<void>,
  patch: Partial<AppSettings>,
): Promise<void> => {
  if (isBackupImporting()) {
    throw new Error('A backup is being restored — wait for it to finish before changing settings');
  }
  bumpSavingCount(1);
  try {
    await save(patch);
  } finally {
    bumpSavingCount(-1);
  }
};

/**
 * The persisted albums-mode "featured only" preference, independent of the
 * current filter mode. PhotoStatus.featuredOnly cannot seed it directly:
 * the backend derives that flag per mode (forced false in All, true in
 * Featured), so seeding from it outside albums mode would clobber the
 * remembered preference. Preference order: an independent store/status
 * field if one is exposed, otherwise the albums-mode value remembered here
 * (module state across unmounts, localStorage across restarts — the
 * frontend mirror of the backend-persisted albums preference) whenever an
 * albums-mode status/toggle is observed.
 */
const ALBUMS_FEATURED_ONLY_KEY = 'truongpaper.albumsFeaturedOnly';
let rememberedAlbumsFeaturedOnly: boolean | null = (() => {
  try {
    const raw = localStorage.getItem(ALBUMS_FEATURED_ONLY_KEY);
    return raw === '1' ? true : raw === '0' ? false : null;
  } catch { return null; }
})();
export const rememberAlbumsFeaturedOnly = (value: boolean): void => {
  rememberedAlbumsFeaturedOnly = value;
  try { localStorage.setItem(ALBUMS_FEATURED_ONLY_KEY, value ? '1' : '0'); } catch { /* storage unavailable: module memory still applies */ }
};
/**
 * The backend-persisted albums-mode preference from a photo status, when the
 * status carries it (`featuredOnlyPersisted` camelCase, or its backend
 * snake_case name). This mode-independent field — not the derived
 * `featuredOnly`, which the filter mode forces — is the authority; the
 * localStorage mirror is only a fallback before the first such status.
 */
export const persistedAlbumsFeaturedOnly = (status: unknown): boolean | null => {
  try {
    if (!status || typeof status !== 'object') return null;
    const s = status as { featuredOnlyPersisted?: unknown; featured_only_persisted?: unknown; albumsFeaturedOnly?: unknown };
    if (typeof s.featuredOnlyPersisted === 'boolean') return s.featuredOnlyPersisted;
    if (typeof s.featured_only_persisted === 'boolean') return s.featured_only_persisted;
    if (typeof s.albumsFeaturedOnly === 'boolean') return s.albumsFeaturedOnly;
    return null;
  } catch { return null; }
};
export const storedAlbumsFeaturedOnly = (): boolean | null => {
  // Guarded photo-status read (round-48): a throwing getState/photoStatus
  // getter must degrade to the remembered mirror, not escape the
  // selector/effect that consulted it.
  try {
    const persisted = persistedAlbumsFeaturedOnly(useAppStore.getState().photoStatus);
    if (persisted !== null) return persisted;
  } catch { /* fall through to the remembered mirror */ }
  return rememberedAlbumsFeaturedOnly;
};

/**
 * Shared pending registry for albums-featured writes (settingsBusy-style):
 * every `setPhotoFilter` write — the Photos view's Featured-only toggle
 * and mode writes, and this drawer's Photos-from writes — is tracked
 * here, so a drawer pick landing while a view toggle write is still in
 * flight is gated instead of re-sending the stale stored preference
 * over the toggle's optimistic value.
 *
 * Tracking wraps the store's `setPhotoFilter` action (installed at
 * module load and re-checked on drawer mount, so a replaced action is
 * wrapped too): the wrapper records the pending count and the last
 * value SENT synchronously before delegating, restores the previous
 * sent value on failure, and mirrors a successful send into
 * `rememberAlbumsFeaturedOnly`. It delegates exactly once with the
 * caller's arguments.
 */
let albumsFeaturedWritePendingCount = 0;
let albumsFeaturedWritePendingSnapshot = false;
let lastSentAlbumsFeaturedOnly: boolean | null = null;
/** Shared monotonic clock for the sent-vs-status preference stamps below:
 *  every tracked send/land and every landed photoStatus snapshot takes the
 *  next tick, so "sent newer than status" is a plain stamp comparison. */
let albumsFeaturedClock = 0;
let lastSentAlbumsFeaturedStamp = 0;
let photoStatusLandedStamp = 0;
/** Per-write sequence token for tracked featured writes: the latest
 *  write's token identifies the current send, so a superseded write
 *  (even a newer SAME-value one, which boolean equality cannot tell
 *  apart from the older) never restamps or restores over it.
 *  The per-write records below chain each send to the mirror it
 *  replaced (value + stamp): a failure restore walks that chain past
 *  any already-failed predecessors, because the newest write's
 *  "previous sent" may itself be a failed optimistic send (two
 *  overlapping failures must land back on the pre-chain value, in
 *  either settle order). Records are dropped when no write is in
 *  flight — no unsettled write can reference them any more. */
let albumsFeaturedWriteSeq = 0;
const albumsFeaturedWritePrevBySeq = new Map<number, { sentStamp: number; previousSent: boolean | null; previousStamp: number }>();
const albumsFeaturedFailedWriteSeqs = new Set<number>();
try {
  if (useAppStore.getState().photoStatus) photoStatusLandedStamp = ++albumsFeaturedClock;
} catch { /* no status yet: stamp 0 (older than any send) */ }
const albumsFeaturedWriteListeners = new Set<() => void>();
const notifyAlbumsFeaturedWrite = (): void => {
  const pending = albumsFeaturedWritePendingCount > 0;
  if (pending !== albumsFeaturedWritePendingSnapshot) albumsFeaturedWritePendingSnapshot = pending;
  // Per-listener guarded notify over a snapshot: one throwing
  // subscriber must never escape into the tracked write (finally
  // included) or starve the remaining listeners.
  for (const listener of [...albumsFeaturedWriteListeners]) {
    try { listener(); } catch { /* one bad listener must not block the rest */ }
  }
};
export const isAlbumsFeaturedWritePending = (): boolean => albumsFeaturedWritePendingCount > 0;
const subscribeAlbumsFeaturedWrite = (listener: () => void): (() => void) => {
  albumsFeaturedWriteListeners.add(listener);
  return () => { albumsFeaturedWriteListeners.delete(listener); };
};
const getAlbumsFeaturedWriteSnapshot = (): boolean => albumsFeaturedWritePendingSnapshot;
export const useAlbumsFeaturedWritePending = (): boolean =>
  useSyncExternalStore(subscribeAlbumsFeaturedWrite, getAlbumsFeaturedWriteSnapshot, getAlbumsFeaturedWriteSnapshot);
/** The featured value to send with a mode write NOW: the sent mirror when
 *  the last tracked send LANDED newer than the current photoStatus
 *  snapshot did — after a landed write whose status refresh failed, the
 *  store still holds the pre-write status, and preferring its stale
 *  persisted flag over the sent/mirrored value would re-send the old
 *  preference and revert a landed write. Otherwise the persisted/
 *  remembered preference, falling back to the last sent value. Callers
 *  gate on `isAlbumsFeaturedWritePending` first, so a send never races an
 *  in-flight toggle with a stale read. */
export const albumsFeaturedOnlyAtSend = (): boolean | null => {
  if (lastSentAlbumsFeaturedOnly !== null && lastSentAlbumsFeaturedStamp > photoStatusLandedStamp) {
    return lastSentAlbumsFeaturedOnly;
  }
  return storedAlbumsFeaturedOnly() ?? lastSentAlbumsFeaturedOnly;
};
const photoFilterTrackingMark = Symbol('albums-featured-write-tracked');
const ensurePhotoFilterWriteTracking = (): void => {
  try {
    const current = useAppStore.getState().setPhotoFilter;
    if (!current || (current as unknown as Record<symbol, unknown>)[photoFilterTrackingMark]) return;
    const wrapped = async (mode: FilterMode, featuredOnly: boolean): Promise<void> => {
      const writeSeq = ++albumsFeaturedWriteSeq;
      const previousSent = lastSentAlbumsFeaturedOnly;
      const previousStamp = lastSentAlbumsFeaturedStamp;
      const landedStampAtSend = photoStatusLandedStamp;
      const sentStamp = ++albumsFeaturedClock;
      albumsFeaturedWritePrevBySeq.set(writeSeq, { sentStamp, previousSent, previousStamp });
      lastSentAlbumsFeaturedOnly = featuredOnly;
      lastSentAlbumsFeaturedStamp = sentStamp;
      albumsFeaturedWritePendingCount += 1;
      notifyAlbumsFeaturedWrite();
      try {
        await current(mode, featuredOnly);
        // A status that landed DURING this write's flight (e.g. a
        // backup restore in the window) with a DIFFERENT preference
        // wins over this send: restamping the sent mirror newer
        // would outrank it and the next send would revert the
        // restore. The landed pref comes from the landed status
        // (persisted field, albums-mode derived flag, or the stored
        // preference it carries).
        let landedValue: boolean | null = null;
        try {
          if (photoStatusLandedStamp !== landedStampAtSend) {
            const landedStatus = useAppStore.getState().photoStatus;
            // NO remembered-mirror fallback (round-49): a landed status
            // without a persisted preference (and outside albums mode)
            // carries NO landed preference — falling back to
            // `storedAlbumsFeaturedOnly()` manufactured a landed-wins
            // verdict out of the stale mirror (the pre-send value),
            // which then remembered that stale value and skipped the
            // restamp below, reverting a genuinely landed write.
            landedValue = persistedAlbumsFeaturedOnly(landedStatus)
              ?? (landedStatus?.filterMode === 'albums' ? landedStatus.featuredOnly : null);
          }
        } catch { landedValue = null; }
        const landedWins = landedValue !== null && landedValue !== featuredOnly;
        if (landedWins) {
          rememberAlbumsFeaturedOnly(landedValue as boolean);
        } else {
          rememberAlbumsFeaturedOnly(featuredOnly);
          // Landed: restamp the sent mirror so it stays newer than a status
          // snapshot landed during the write's own (possibly stale/failed)
          // refresh — the landed write is the preference until a genuinely
          // later status lands. Only when this write is still the latest
          // (per-write token, not value equality: a newer same-value
          // write must not be restamped over by this older completion).
          if (writeSeq === albumsFeaturedWriteSeq) lastSentAlbumsFeaturedStamp = ++albumsFeaturedClock;
        }
      } catch (err) {
        // Failed write: its optimistic sent value must not linger as
        // the preference. Restore when this write still OWNS the
        // mirror — either it is the latest send, or a newer write's
        // failure already restored the mirror back to THIS write's
        // sent stamp (the mirror stamp is compared, not the value:
        // boolean equality cannot distinguish same-value writes).
        // The restore target walks the previous-sent chain past any
        // predecessor already marked failed: with two overlapping
        // failures the newest failure's "previous" is the older
        // write's optimistic send, which must not become the
        // preference once that older write fails too — in either
        // settle order the chain lands on the pre-chain value.
        albumsFeaturedFailedWriteSeqs.add(writeSeq);
        const ownRecord = albumsFeaturedWritePrevBySeq.get(writeSeq);
        if (writeSeq === albumsFeaturedWriteSeq || (ownRecord !== undefined && lastSentAlbumsFeaturedStamp === ownRecord.sentStamp)) {
          let targetSent: boolean | null = previousSent;
          let targetStamp = previousStamp;
          let originSeq = writeSeq - 1;
          while (originSeq >= 1 && albumsFeaturedFailedWriteSeqs.has(originSeq)) {
            const origin = albumsFeaturedWritePrevBySeq.get(originSeq);
            if (!origin) break;
            targetSent = origin.previousSent;
            targetStamp = origin.previousStamp;
            originSeq -= 1;
          }
          lastSentAlbumsFeaturedOnly = targetSent;
          lastSentAlbumsFeaturedStamp = targetStamp;
        }
        throw err;
      } finally {
        albumsFeaturedWritePendingCount = Math.max(0, albumsFeaturedWritePendingCount - 1);
        if (albumsFeaturedWritePendingCount === 0) {
          // No write in flight: no unsettled failure can walk these
          // records, and the next send re-derives its previous from
          // the settled mirror — drop the chain.
          albumsFeaturedWritePrevBySeq.clear();
          albumsFeaturedFailedWriteSeqs.clear();
        }
        notifyAlbumsFeaturedWrite();
      }
    };
    (wrapped as unknown as Record<symbol, unknown>)[photoFilterTrackingMark] = true;
    useAppStore.setState({ setPhotoFilter: wrapped });
  } catch { /* tracking is best-effort: writes still delegate unwrapped */ }
};
try { ensurePhotoFilterWriteTracking(); } catch { /* store unavailable at import: drawer mount re-checks */ }
// Re-wrap immediately whenever the store's setPhotoFilter action is
// replaced (never wait for a drawer mount): the Photos view's toggle /
// mode writes must bump this registry from the moment they are sent, and
// a replacement action sent before the next drawer mount would otherwise
// race untracked — the drawer gate would read "no write in flight" over
// the view's stale-prefixed send. (The drawer-mount re-check above stays
// as a belt-and-braces path.)
try {
  useAppStore.subscribe((state, prevState) => {
    // Guarded reads (round-56): a throwing setPhotoFilter getter on
    // either snapshot must not escape the subscription into the store's
    // setState — unreadable reads attempt the (internally guarded)
    // re-wrap check instead of silently skipping it.
    let filterChanged = false;
    try { filterChanged = state.setPhotoFilter !== prevState.setPhotoFilter; } catch { filterChanged = true; }
    if (filterChanged) ensurePhotoFilterWriteTracking();
    // Stamp each landed status snapshot (identity change): the sent
    // mirror only outranks the status while its stamp is newer.
    try {
      if (state.photoStatus !== prevState.photoStatus) photoStatusLandedStamp = ++albumsFeaturedClock;
    } catch { /* status stamp is best-effort */ }
  });
} catch { /* store subscribe unavailable: import-time wrap + mount re-check stand */ }

/**
 * Shared playback-Next pending registry, keyed by monitor id (like the
 * playlistsBusy registry): the details drawer's Next, the PlaybackBar's
 * Next and the context menu's Next are separate component instances with
 * separate local pending flags, so two surfaces could each fire a
 * `playbackNext` for the same display in flight and advance it twice.
 * One claim per monitor: `tryBeginPlaybackNext` returns a token (or null
 * when a Next for that monitor is already in flight), and only the token
 * holder may release it (`endPlaybackNext`). Subscribers re-render so
 * every surface's Next disables while another's advance is pending.
 */
const playbackNextPendingByMonitor = new Map<string, number>();
let playbackNextSeq = 0;
let playbackNextPendingSnapshot: ReadonlySet<string> = new Set();
const playbackNextPendingListeners = new Set<() => void>();
const notifyPlaybackNextPending = (): void => {
  playbackNextPendingSnapshot = new Set(playbackNextPendingByMonitor.keys());
  // Per-listener guarded notify over a snapshot (featured-registry
  // parity): one throwing subscriber must never escape the claim
  // begin/end or starve the remaining listeners.
  for (const listener of [...playbackNextPendingListeners]) {
    try { listener(); } catch { /* one bad listener must not block the rest */ }
  }
};
export const tryBeginPlaybackNext = (monitorId: string): number | null => {
  if (!monitorId || playbackNextPendingByMonitor.has(monitorId)) return null;
  const token = ++playbackNextSeq;
  playbackNextPendingByMonitor.set(monitorId, token);
  notifyPlaybackNextPending();
  return token;
};
export const endPlaybackNext = (monitorId: string, token?: number | null): void => {
  if (!monitorId) return;
  if (token !== undefined && token !== null && playbackNextPendingByMonitor.get(monitorId) !== token) return;
  if (!playbackNextPendingByMonitor.delete(monitorId)) return;
  notifyPlaybackNextPending();
};
export const isPlaybackNextPending = (monitorId: string | null | undefined): boolean =>
  !!monitorId && playbackNextPendingByMonitor.has(monitorId);
const subscribePlaybackNextPending = (listener: () => void): (() => void) => {
  playbackNextPendingListeners.add(listener);
  return () => { playbackNextPendingListeners.delete(listener); };
};
const getPlaybackNextPendingSnapshot = (): ReadonlySet<string> => playbackNextPendingSnapshot;
/** Whether a Next advance is in flight for `monitorId` (shared registry). */
export const usePlaybackNextPending = (monitorId: string | null | undefined): boolean => {
  const pending = useSyncExternalStore(subscribePlaybackNextPending, getPlaybackNextPendingSnapshot, getPlaybackNextPendingSnapshot);
  return monitorId ? pending.has(monitorId) : false;
};

/** Shape-guarded trimmed playlist id for STORE entries (PlaylistsView
 *  parity): a null/partial/throwing-getter entry yields null instead of
 *  a TypeError from `rustTrim(entry.playlistId)`. */
const safeTrimmedPlaylistId = (entry: unknown): string | null => {
  try {
    if (typeof entry === 'string') return rustTrim(entry);
    if (!entry || typeof entry !== 'object') return null;
    const id = (entry as { playlistId?: unknown }).playlistId;
    return typeof id === 'string' ? rustTrim(id) : null;
  } catch { return null; }
};

/** Trim-key playlist-id equality (round-48): exact equality, else
 *  Rust-trimmed equality for non-blank string ids — captured/start/live
 *  ids may carry different padding for the same playlist. A blank
 *  trimmed id never matches by trim (exact '' === '' still does). */
const trimmedPlaylistIdsEqual = (a: unknown, b: unknown): boolean => {
  try {
    if (a === b) return true;
    return typeof a === 'string' && typeof b === 'string'
      && rustTrim(a) !== '' && rustTrim(a) === rustTrim(b);
  } catch { return a === b; }
};

/** Fail-CLOSED playlist existence (PlaylistsView parity): an unreadable
 *  list (non-array, a throwing read, a throwing iteration) or an
 *  unreadable/blank target id reads as EXISTS — it cannot prove the
 *  playlist absent, so undo refuses to overwrite a possibly-recreated
 *  playlist, the post-row check declines the deleted-but-offer-Undo
 *  path, and the unmount park keeps its draft. Only a fully readable
 *  list with no trimmed-id match proves absence. */
const playlistStillExistsInStore = (target: unknown): boolean => {
  try {
    const targetId = safeTrimmedPlaylistId(target);
    if (!targetId) return true;
    const rawPlaylists = useAppStore.getState().playlists;
    if (!Array.isArray(rawPlaylists)) return true;
    return rawPlaylists.some((existing) => safeTrimmedPlaylistId(existing) === targetId);
  } catch { return true; }
};

/** Live playlists load gate (PlaylistsView `playlistsLoadGateOk` parity):
 *  save/remove act on the store list as an edit base / delete target, so
 *  a stale/unloaded/failed list must refuse instead of overwriting or
 *  deleting from a snapshot the backend may have moved past. */
const playlistsLoadGateOk = (): boolean => {
  try {
    const live = useAppStore.getState() as unknown as { loaded?: unknown; playlistsLoaded?: unknown; loadFailed?: unknown };
    return !!live.loaded && !!live.playlistsLoaded && !live.loadFailed;
  } catch { return false; }
};

/** Guarded JSON stringify (PlaylistsView parity): a circular/throwing
 *  value yields undefined instead of throwing out of the pre-try save
 *  reconciliation (where it escaped as a silent unhandled rejection). */
const safeJsonStringify = (value: unknown): string | undefined => {
  try { return JSON.stringify(value); } catch { return undefined; }
};

/** Shape-guarded stored-playlist lookup (PlaylistsView parity): a
 *  non-array list reads as no copy, and a null/partial/throwing entry
 *  is skipped instead of throwing out of `.find` before the save's try. */
const findStoredPlaylistById = (playlistId: unknown): Playlist | undefined => {
  try {
    // Trim-match (Rust trim BOTH sides): a padded stored playlistId still
    // matches a padded lookup, like every other playlist-id comparison.
    const targetId = typeof playlistId === 'string' ? rustTrim(playlistId) : '';
    if (!targetId) return undefined;
    const list = useAppStore.getState().playlists;
    if (!Array.isArray(list)) return undefined;
    const found = list.find((entry) => {
      try {
        if (!entry || typeof entry !== 'object') return false;
        const entryId: unknown = (entry as { playlistId?: unknown }).playlistId;
        return typeof entryId === 'string' && rustTrim(entryId) === targetId;
      } catch { return false; }
    });
    return found as Playlist | undefined;
  } catch { return undefined; }
};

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
 *  drawn entry on it alone would present the primary's picture on a
 *  display that may draw its own runtime. Switch only on strong
 *  evidence: a backend `spanSourceId` EQUALS the resolved source, the
 *  geometry origin is the resolved source, or a routed group (≥2
 *  non-pinned displays on the source's exact non-default source — never
 *  a default `photo_api`/`none` group) shares it. */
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

/** Non-blank item-id normalization (PlaybackBar `normalizeItemId`
 *  parity, round-54): only a non-blank string is an identity — a blank
 *  ('')/whitespace-only/non-string activeWallpaperId reads as ABSENT
 *  so the snapshot falls through to the resolved photo id instead of
 *  capturing '' (which no later photo identity could ever match). */
const nonBlankItemId = (value: unknown): string | null => {
  try { return typeof value === 'string' && rustTrim(value) !== '' ? value : null; } catch { return null; }
};

/** The item identity a display actually DRAWS, span-routed (PlaybackBar
 *  `drawnPlaybackFor` parity): itself, or — in span mode, when the routed
 *  span source is span-eligible and this display is not pinned to its own
 *  video/web/application runtime — the span source's entry, with the
 *  routedSpanPhoto fallback for a photo keyed by its apply-target carrier.
 *  The Next claim capture/subscription/catch identity must use THIS, not
 *  the display's own lookup: under span routing the own entry misses (or
 *  names a stale item), so the claim released on the wrong change. */
const drawnItemIdForMonitor = (state: ReturnType<typeof useAppStore.getState>, monitorId: string): string | null => {
  const ownItemId = (): string | null => {
    try {
      if (!Array.isArray(state.monitors)) return null;
      const own = state.monitors.find((m) => { try { return !!m && m.monitorId === monitorId; } catch { return false; } });
      if (!own) return null;
      try {
        const activeId = nonBlankItemId(own.activeWallpaperId);
        if (activeId !== null) return activeId;
        return nonBlankItemId(currentWallpaperForMonitor(own, state.wallpapers, state.photoStatus).photo?.id);
      } catch { return nonBlankItemId(own.activeWallpaperId); }
    } catch { return null; }
  };
  try {
    if (!Array.isArray(state.monitors)) return null;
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
    let photo = resolved.photo ?? null;
    if (drawsSpan && !photo && !resolved.wallpaper) {
      photo = routedSpanPhoto(drawn, state.monitors, state.wallpapers, state.photoStatus);
    }
    // Blank active id falls through to the photo id (round-54).
    return nonBlankItemId(drawn.activeWallpaperId) ?? nonBlankItemId(photo?.id);
  } catch { return ownItemId(); }
};

/** Claim-time routing snapshot (PlaybackBar `NextSnapshot` parity): the
 *  drawn entry this display routes to AT CLAIM TIME, its span flag, a
 *  routing epoch (drawn entry id + its source key then), and the item
 *  identity drawn then. Subscription/catch clearance compares against
 *  THIS snapshot via `capturedDrawnItemId` — it never recomputes current
 *  routing mid-flight, so a routing flip (span toggled, source changed,
 *  pin landed) cannot falsely clear (or strand) the pending Next: only
 *  the captured entry's own item moving counts. */
export interface DrawnRoutingSnapshot {
  drawnMonitorId: string | null;
  drawsSpan: boolean;
  routingEpoch: string;
  itemId: string | null;
}
export const drawnRoutingSnapshotForMonitor = (state: ReturnType<typeof useAppStore.getState>, monitorId: string): DrawnRoutingSnapshot => {
  try {
    if (!Array.isArray(state.monitors)) return { drawnMonitorId: null, drawsSpan: false, routingEpoch: `${monitorId}:null`, itemId: null };
    const monitor = state.monitors.find((m) => { try { return !!m && m.monitorId === monitorId; } catch { return false; } });
    if (!monitor) return { drawnMonitorId: null, drawsSpan: false, routingEpoch: `${monitorId}:null`, itemId: null };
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
    let photo = resolved.photo ?? null;
    if (drawsSpan && !photo && !resolved.wallpaper) {
      photo = routedSpanPhoto(drawn, state.monitors, state.wallpapers, state.photoStatus);
    }
    let drawnMonitorId: string | null = null;
    let itemId: string | null = null;
    // '' fallback to the carrier (round-55, PlaybackBar parity): an
    // empty/non-string drawn monitorId would ride through every
    // consumer's `?? carrier` fallback verbatim ('' never falls back),
    // keying the Next claim on '' — which tryBeginPlaybackNext refuses
    // — instead of the clicked carrier monitorId.
    try {
      const rawDrawnId: unknown = drawn.monitorId;
      drawnMonitorId = typeof rawDrawnId === 'string' && rawDrawnId !== '' ? rawDrawnId : monitorId;
    } catch { drawnMonitorId = monitorId; }
    // Blank active id falls through to the photo id (round-54): a
    // blank '' activeWallpaperId captured verbatim could never match
    // a later cleared identity and falsely released/held the claim.
    try { itemId = nonBlankItemId(drawn.activeWallpaperId) ?? nonBlankItemId(photo?.id); }
    catch { itemId = nonBlankItemId(photo?.id); }
    let routingEpoch = `${drawnMonitorId ?? ''}:?`;
    try { routingEpoch = `${drawnMonitorId ?? ''}:${JSON.stringify(drawn.activeSource ?? null)}`; } catch { /* keep the ? epoch */ }
    return { drawnMonitorId, drawsSpan, routingEpoch, itemId };
  } catch {
    return { drawnMonitorId: monitorId, drawsSpan: false, routingEpoch: `${monitorId}:?`, itemId: drawnItemIdForMonitor(state, monitorId) };
  }
};

/** Item identity of the CAPTURED drawn entry in a (possibly much later)
 *  state: the captured entry's own reported identity (activeWallpaperId,
 *  else its resolved/routed photo id under the CAPTURED drawsSpan flag)
 *  — current routing is never recomputed (PlaybackBar parity). */
export const capturedDrawnItemId = (state: ReturnType<typeof useAppStore.getState>, snap: DrawnRoutingSnapshot): string | null => {
  try {
    if (!snap.drawnMonitorId || !Array.isArray(state.monitors)) return null;
    const entry = state.monitors.find((m) => { try { return !!m && m.monitorId === snap.drawnMonitorId; } catch { return false; } });
    if (!entry) return null;
    // Blank-fallthrough parity with the claim snapshot (round-54,
    // superseding the round-50 ''-verbatim rule): the claim's itemId
    // normalizes a blank/non-string activeWallpaperId to ABSENT and
    // falls through to the photo id, so the clearance read must do
    // the same — a blank active id here falls through to the resolved
    // (then routed) photo id, exactly like the snapshot captured.
    try {
      const claimedId = nonBlankItemId(entry.activeWallpaperId);
      if (claimedId !== null) return claimedId;
    } catch { /* fall through to resolved */ }
    const resolved = currentWallpaperForMonitor(entry, state.wallpapers, state.photoStatus);
    const resolvedPhotoId = nonBlankItemId(resolved.photo?.id);
    if (resolvedPhotoId !== null) return resolvedPhotoId;
    if (snap.drawsSpan && !resolved.wallpaper) {
      const routed = routedSpanPhoto(entry, state.monitors, state.wallpapers, state.photoStatus);
      const routedId = nonBlankItemId(routed?.id);
      if (routedId !== null) return routedId;
    }
    return null;
  } catch {
    // An unreadable state must not read as "item changed" (null !== the
    // captured id would falsely release the claim): fall back to the
    // captured identity so the claim stays held until a readable
    // snapshot shows a real change (or the failsafe releases it).
    try { return snap.itemId; } catch { return null; }
  }
};

/** One refreshLive attempt that reports whether its snapshot actually
 *  LANDED for the TARGET monitor (PlaybackBar `refreshLiveLanded`
 *  mirror): refreshLive resolves even when its snapshot was dropped as
 *  superseded, in which case the store is untouched. A rejection or an
 *  unreadable store reads inconclusive (false); a target monitor GONE
 *  after a readable landing is conclusive (a disconnect). */
export const refreshLiveLandedForNext = async (monitorId: string): Promise<boolean> => {
  let beforeTuple: string | null = null;
  try {
    const before = useAppStore.getState();
    if (!Array.isArray(before.monitors)) return false;
    const beforeMonitor = before.monitors.find((m) => { try { return !!m && m.monitorId === monitorId; } catch { return false; } });
    try { beforeTuple = beforeMonitor ? JSON.stringify(beforeMonitor) : null; } catch { beforeTuple = null; }
  } catch { return false; }
  try { await useAppStore.getState().refreshLive(); } catch { return false; }
  try {
    const after = useAppStore.getState();
    if (!Array.isArray(after.monitors)) return false;
    const afterMonitor = after.monitors.find((m) => { try { return !!m && m.monitorId === monitorId; } catch { return false; } });
    if (!afterMonitor) return true; // disconnect: conclusive gone
    let afterTuple: string;
    try { afterTuple = JSON.stringify(afterMonitor); } catch { return false; }
    return afterTuple !== beforeTuple;
  } catch { return false; }
};

/** The Photography transition (playlists can pick their own). */
export const PhotoTransitionControls: React.FC = () => {
  // Guarded selector: a throwing `settings` getter degrades to the
  // null (loading) fallback instead of throwing out of render.
  const settings = useAppStore((s) => { try { return s.settings; } catch { return null; } });
  // Settings not loaded yet: show loading placeholders (values absent from
  // the options) and disable, instead of posing as the defaults.
  const loading = settings === null;
  // Guarded field reads: a throwing transitionType/duration getter on a
  // foreign settings object degrades to the same defaults the nullish
  // path uses, never a render throw.
  const rawType = ((): TransitionType | undefined => {
    try { return settings?.transitionType; } catch { return undefined; }
  })() ?? 'liquid_glass';
  const type = (Object.keys(TRANSITION_LABEL) as TransitionType[]).includes(rawType) ? rawType : 'liquid_glass';
  const typeOptions = (Object.keys(TRANSITION_LABEL) as Array<keyof typeof TRANSITION_LABEL>).map((k) => [k, TRANSITION_LABEL[k]] as const);
  const seconds = ((): number => {
    try {
      const v = settings?.transitionDurationSeconds;
      return typeof v === 'number' && Number.isFinite(v) ? v : 1.2;
    } catch { return 1.2; }
  })();
  const updateSettings = useAppStore((s) => s.updateSettings);
  const saveSettings = (patch: Partial<AppSettings>): Promise<void> => gatedSettingsSave(updateSettings, patch);
  // Show the exact current value (as a custom option) instead of snapping the picker
  // to the nearest preset while the stored duration is something else (e.g. 1.2s).
  const lengthOptions: ReadonlyArray<readonly [number, string]> = TRANSITION_LENGTHS.some(([s]) => s === seconds)
    ? TRANSITION_LENGTHS
    : [...TRANSITION_LENGTHS, [seconds, `${seconds} s (custom)`] as const];
  return (
    <div className="playlist-editor-row">
      <div className="settings-field">
        <span>Transition</span>
        <Dropdown<TransitionType> label="Photo transition" value={loading ? '__loading_settings__' as TransitionType : type}
          placeholder={loading ? 'Loading settings…' : undefined} disabled={loading}
          options={typeOptions}
          onChange={(transitionType) => { if (!loading) void saved(saveSettings({ transitionType })); }} />
      </div>
      <div className="settings-field">
        <span>Effect length</span>
        <Dropdown<number> label="Photo effect length" value={loading ? -1 : seconds} options={lengthOptions}
          placeholder={loading ? 'Loading settings…' : undefined} disabled={loading}
          onChange={(transitionDurationSeconds) => { if (!loading) void saved(saveSettings({ transitionDurationSeconds })); }} />
      </div>
    </div>
  );
};

export const PhotoSourceSettings: React.FC<{ onMore: () => void }> = ({ onMore }) => {
  // Guarded selectors: a throwing settings/photoStatus/isRefilling
  // getter degrades to the loading/false fallbacks instead of
  // throwing out of the selector and taking the drawer down.
  const settings = useAppStore((s) => { try { return s.settings; } catch { return null; } });
  const hasPhotoStatus = useAppStore((s) => { try { return s.photoStatus !== null && s.photoStatus !== undefined; } catch { return false; } });
  const photoRefilling = useAppStore((s) => { try { return !!s.photoStatus?.isRefilling; } catch { return false; } });
  // Shared settings-busy state (backup import / save in flight): the
  // "Photos from" write is gated like every other write in this panel
  // instead of landing ungated mid-restore / mid-refill.
  const settingsBusy = useSettingsBusy();
  // Guarded busy reads (round-48): an unreadable snapshot field
  // degrades to the not-busy fallback instead of throwing the render.
  const backupImporting = ((): boolean => { try { return settingsBusy?.backupAction === 'import'; } catch { return false; } })();
  const settingsSavePending = ((): boolean => { try { return typeof settingsBusy?.savingCount === 'number' && settingsBusy.savingCount > 0; } catch { return false; } })();
  const mode = useAppStore((s) => { try { return s.photoStatus?.filterMode ?? 'all'; } catch { return 'all' as FilterMode; } });
  const featuredOnly = useAppStore((s) => { try { return !!s.photoStatus?.featuredOnly; } catch { return false; } });
  const persistedFeaturedOnly = useAppStore((s) => { try { return persistedAlbumsFeaturedOnly(s.photoStatus); } catch { return null; } });
  const albumCount = useAppStore((s) => {
    try {
      const list: unknown = s.savedAlbums;
      if (!Array.isArray(list)) return 0;
      return list.filter((a) => { try { return !!(a as { isEnabled?: unknown } | null)?.isEnabled; } catch { return false; } }).length;
    } catch { return 0; }
  });
  const updateSettings = useAppStore((s) => s.updateSettings);
  const setPhotoFilter = useAppStore((s) => s.setPhotoFilter);
  // A featured/mode write from the Photos view (or this drawer) is in
  // flight: the Photos-from pick must wait instead of re-sending the
  // stale stored preference over it. Re-wrap the current action on
  // mount/identity change so a replaced setPhotoFilter is tracked too.
  const featuredWritePending = useAlbumsFeaturedWritePending();
  useEffect(() => { ensurePhotoFilterWriteTracking(); }, [setPhotoFilter]);
  // The derived status flag is forced in All/Featured modes; remember the albums-mode
  // preference so switching modes does not overwrite it with the derived value. Only
  // sync while already in albums mode: entering albums from All/Featured would
  // otherwise overwrite the remembered preference with that mode's derived flag.
  // Seed from the persisted preference (mode-independent, see
  // storedAlbumsFeaturedOnly above) rather than the mode-derived status flag:
  // outside albums mode the derived flag says nothing about the albums
  // preference, and seeding from it (or from a hardcoded false) loses a
  // preference set in a previous session.
  const [albumsFeaturedOnly, setAlbumsFeaturedOnly] = useState<boolean>(() =>
    storedAlbumsFeaturedOnly() ?? (mode === 'albums' ? featuredOnly : false));
  const prevModeRef = useRef(mode);
  const seenStatusRef = useRef(mode === 'albums');
  useEffect(() => {
    if (persistedFeaturedOnly !== null) {
      // The persisted field wins over the mirror in every mode: seed from
      // it and reconcile the mirror to it on arrival.
      rememberAlbumsFeaturedOnly(persistedFeaturedOnly);
      seenStatusRef.current = true;
      setAlbumsFeaturedOnly(persistedFeaturedOnly);
    } else if (mode === 'albums') {
      // In albums mode the derived flag IS the persisted preference: remember it.
      rememberAlbumsFeaturedOnly(featuredOnly);
      // Status arriving after mount while already in albums mode seeds once.
      if (!seenStatusRef.current) { seenStatusRef.current = true; setAlbumsFeaturedOnly(featuredOnly); }
      if (prevModeRef.current === 'albums') { seenStatusRef.current = true; setAlbumsFeaturedOnly(featuredOnly); }
    } else {
      // Outside albums mode, follow only a mode-independent stored preference.
      const stored = storedAlbumsFeaturedOnly();
      if (stored !== null) setAlbumsFeaturedOnly(stored);
    }
    prevModeRef.current = mode;
  }, [mode, featuredOnly, persistedFeaturedOnly]);
  const saveSettings = (patch: Partial<AppSettings>): Promise<void> => gatedSettingsSave(updateSettings, patch);
  // The photo-filter write through the same backup-import gate (like
  // PhotosApiView's runPhotoAction): a restore replaces settings/photo
  // state wholesale, so a filter change landing mid-restore must reject
  // with the reason instead of reporting success over the restore.
  const savePhotoFilter = async (next: FilterMode, featured: boolean): Promise<void> => {
    if (isBackupImporting()) {
      throw new Error('A backup is being restored — wait for it to finish before changing photos');
    }
    let isRefillingNow = false;
    try { isRefillingNow = !!useAppStore.getState().photoStatus?.isRefilling; } catch { isRefillingNow = false; }
    if (isRefillingNow) {
      throw new Error('Photos are still downloading — wait for it to finish before changing photos');
    }
    bumpSavingCount(1);
    try {
      await setPhotoFilter(next, featured);
    } finally {
      bumpSavingCount(-1);
    }
  };
  // Settings not loaded yet: show loading placeholders (values absent from
  // the options) and disable, instead of posing as the defaults — like
  // PhotoTransitionControls above. Fake defaults (1800s, Fill + hint,
  // orientation checked) must not be editable — or posed as values —
  // while settings are null; likewise "Photos from" poses no mode while
  // photoStatus is null (loading placeholder below).
  const loading = settings === null;
  // "Photos from" settle refocus: the dropdown's own saving bump (and the
  // backup-import / refilling gates) disable its trigger, dropping a
  // focused trigger's focus to <body> with no recovery. Record focus on
  // the trigger (the Dropdown refocuses it after a pick, so a keyboard
  // pick is captured here) and hand it back when the dropdown re-enables.
  const photosFromDisabled = !hasPhotoStatus || backupImporting || settingsSavePending || photoRefilling || featuredWritePending;
  const photosFromWrapRef = useRef<HTMLDivElement>(null);
  const photosFromHadFocusRef = useRef(false);
  const photosFromDisabledRenderRef = useRef(photosFromDisabled);
  photosFromDisabledRenderRef.current = photosFromDisabled;
  // Away tracking (ToggleRow pattern): a pointer/wheel/touch/scroll/
  // keyboard-scroll/focus move outside the "Photos from" field while it is
  // disabled ends the settle refocus below — focus stranded on <body> by
  // the disable must not be yanked back after the user scrolled/clicked
  // away (a click on a non-focusable element fires no focusin to clear
  // the had-focus record on its own).
  useEffect(() => {
    const outside = (event: Event) => {
      const target = event.target;
      return !(target instanceof Node && photosFromWrapRef.current?.contains(target));
    };
    const onAway = (event: Event) => {
      if (!photosFromDisabledRenderRef.current) return;
      if (outside(event)) photosFromHadFocusRef.current = false;
    };
    const onWheelAway = (event: Event) => {
      if (!photosFromDisabledRenderRef.current) return;
      if (outside(event)) photosFromHadFocusRef.current = false;
    };
    const onKeyDown = (event: Event) => {
      if (!photosFromDisabledRenderRef.current) return;
      const key = (event as KeyboardEvent).key;
      if (key !== 'ArrowLeft' && key !== 'ArrowRight' && key !== 'ArrowUp' && key !== 'ArrowDown'
        && key !== 'PageDown' && key !== 'PageUp' && key !== 'Home' && key !== 'End' && key !== ' ' && key !== 'Spacebar') return;
      if (outside(event)) photosFromHadFocusRef.current = false;
    };
    const onFocusIn = (event: Event) => {
      if (!photosFromDisabledRenderRef.current) return;
      if (outside(event)) photosFromHadFocusRef.current = false;
    };
    document.addEventListener('pointerdown', onAway, true);
    document.addEventListener('wheel', onWheelAway, true);
    document.addEventListener('touchmove', onWheelAway, true);
    document.addEventListener('scroll', onWheelAway, true);
    document.addEventListener('keydown', onKeyDown, true);
    document.addEventListener('focusin', onFocusIn, true);
    return () => {
      document.removeEventListener('pointerdown', onAway, true);
      document.removeEventListener('wheel', onWheelAway, true);
      document.removeEventListener('touchmove', onWheelAway, true);
      document.removeEventListener('scroll', onWheelAway, true);
      document.removeEventListener('keydown', onKeyDown, true);
      document.removeEventListener('focusin', onFocusIn, true);
    };
  }, []);
  const prevPhotosFromDisabledRef = useRef(photosFromDisabled);
  useEffect(() => {
    const wasDisabled = prevPhotosFromDisabledRef.current;
    prevPhotosFromDisabledRef.current = photosFromDisabled;
    if (!wasDisabled || photosFromDisabled || !photosFromHadFocusRef.current) return;
    // Focus never left the trigger: preserve the record instead of
    // consuming it (round-56, DetailsDrawer favorite mirror), or a
    // later disable-drop settle loses its recovery rights.
    const trigger = photosFromWrapRef.current?.querySelector<HTMLElement>('.dropdown-trigger');
    if (trigger && document.activeElement === trigger) return;
    photosFromHadFocusRef.current = false;
    if (document.activeElement !== document.body) return;
    photosFromWrapRef.current?.querySelector<HTMLElement>('.dropdown-trigger:not(:disabled)')?.focus();
  }, [photosFromDisabled]);
  // Guarded settings field reads: a throwing getter degrades to the
  // same fallbacks the nullish path uses (fill / 1800s).
  const rawFit = ((): FitMode | undefined => {
    try { return settings?.defaultFitMode; } catch { return undefined; }
  })();
  const fit = rawFit && Object.hasOwn(FIT_MODE_LABEL, rawFit) ? rawFit : 'fill';
  const rotationSeconds = ((): number => {
    try {
      const v = settings?.rotationIntervalSeconds;
      return typeof v === 'number' && Number.isFinite(v) ? v : 1800;
    } catch { return 1800; }
  })();
  const skipMismatchedOrientation = ((): boolean => {
    try {
      const v = settings?.skipMismatchedOrientation;
      return v === undefined || v === null ? true : !!v;
    } catch { return true; }
  })();
  const rotationOptions = PHOTO_ROTATION_INTERVALS.some((r) => r.seconds === rotationSeconds)
    ? PHOTO_ROTATION_INTERVALS
    : [...PHOTO_ROTATION_INTERVALS, { seconds: rotationSeconds, label: `${rotationSeconds}s` }];
  return (
    <div className="source-settings">
      <div className="settings-field" ref={photosFromWrapRef}
        onFocusCapture={(event) => {
          if ((event.target as HTMLElement).closest?.('.dropdown-trigger')) photosFromHadFocusRef.current = true;
        }}
        onBlurCapture={(event) => {
          if (photosFromDisabledRenderRef.current) return;
          const next = event.relatedTarget as Node | null;
          if (!(next instanceof Node && photosFromWrapRef.current?.contains(next))) photosFromHadFocusRef.current = false;
        }}>
        <span>Photos from</span>
        {/* A dropdown: three long labels wrap unevenly as buttons in the narrow drawer. */}
        <Dropdown<FilterMode> label="Photos from" value={hasPhotoStatus ? mode : '__loading_photo_status__' as FilterMode}
          placeholder={hasPhotoStatus ? undefined : 'Loading…'} options={PHOTO_POOL_OPTIONS} disabled={photosFromDisabled}
          onChange={(next) => {
            if (backupImporting || photoRefilling || isAlbumsFeaturedWritePending()) return;
            // Re-read the featured preference at SEND time (never a
            // render-captured copy): after a tracked write settles this
            // is its landed value, not the pre-toggle stale read.
            void saved(savePhotoFilter(next, albumsFeaturedOnlyAtSend() ?? albumsFeaturedOnly));
          }} />
        {mode === 'albums' && (
          <span className="view-subtitle">{albumCount ? plural(albumCount, 'album') + ' turned on.' : 'No albums turned on yet.'}</span>
        )}
      </div>
      <div className="settings-field">
        <span>Change photo every</span>
        <Dropdown<number> label="Change photo every" value={loading ? -1 : rotationSeconds}
          placeholder={loading ? 'Loading settings…' : undefined} disabled={loading}
          options={rotationOptions.map((r) => [r.seconds, r.label] as const)}
          onChange={(rotationIntervalSeconds) => { if (!loading) void saved(saveSettings({ rotationIntervalSeconds })); }} />
      </div>
      <div className="settings-field">
        <span>Photo fit</span>
        <Dropdown<FitMode> label="Photo fit" value={loading ? '__loading_settings__' as FitMode : fit}
          placeholder={loading ? 'Loading settings…' : undefined} disabled={loading}
          options={(Object.keys(FIT_MODE_LABEL) as FitMode[]).map((k) => [k, FIT_MODE_LABEL[k]] as const)}
          onChange={(defaultFitMode) => { if (!loading) void saved(saveSettings({ defaultFitMode })); }} />
        <span className="view-subtitle">{loading ? 'Loading settings…' : FIT_MODE_HINT[fit]}</span>
      </div>
      <PhotoTransitionControls />
      <ToggleRow label="Match photo orientation to display"
        checked={!loading && skipMismatchedOrientation}
        disabled={loading}
        onChange={(skipMismatchedOrientation) => { if (!loading) void saved(saveSettings({ skipMismatchedOrientation })); }} />
      <button type="button" className="button" onClick={onMore}>Albums, storage and history…</button>
    </div>
  );
};

/**
 * Drafts parked across unmount, keyed by playlist id: this panel unmounts
 * whenever the selection switches away (another wallpaper/photo in the
 * drawer), and reseeding from the stored playlist on return silently
 * discarded unsaved edits. Unmount parks the live draft (+ its edit base);
 * remount reseeds from the park when it diverges from the stored copy, so
 * a store change made while away still trips the changed-elsewhere save
 * guard via the parked base. A clean park (identical to the stored copy)
 * is consumed without seeding.
 */
interface ParkedPlaylistDraft {
  draft: Playlist;
  baseJson: string;
  stash?: PlaylistModeStash | null;
  /** True for a save-landing repaired park (a mid-flight save's returned
   *  copy/base), as opposed to a plain unmount park. Only save parks count
   *  as own-save proof / preferred unmount bases. */
  isSavePark?: boolean;
  /** Global tick of the base advance that produced `baseJson` (shared
   *  counter space with writeTick, so ticks order across instances). */
  baseTick?: number;
  /** Global tick at which this park was WRITTEN. A later base advance by
   *  the still-mounted instance carries a HIGHER tick — that is how the
   *  unmount park knows a save park went stale (no base advance since the
   *  park was written <=> writeTick >= the instance's last base tick). */
  writeTick?: number;
  /** Playlist incarnation seq at park-write time (see
   *  playlistIncarnationById): a park written for an incarnation that has
   *  since been deleted (and possibly recreated under the same id) must
   *  not reseed — its edits belong to the deleted incarnation. */
  incarnationSeq?: number;
}
const parkedPlaylistDrafts = new Map<string, ParkedPlaylistDraft>();
/** Trim-keyed park lookup (round-48): parks are keyed by the RAW draft
 *  id of the writing instance (possibly padded) while a later instance
 *  may look up the trimmed store id (or vice versa) — an exact-key get
 *  missed the park and discarded its edits. Exact key wins, then the
 *  trimmed key, then any key trimming equal. */
const parkedDraftFor = (playlistId: unknown): ParkedPlaylistDraft | null => {
  try {
    if (typeof playlistId !== 'string') return null;
    const trimmed = rustTrim(playlistId);
    if (trimmed === '') return null;
    // Highest-writeTick wins across ALL trim variants (round-49): the
    // exact key used to shadow a NEWER park written under a padded/
    // trimmed spelling (a stale park reseeded over the fresh one).
    // Candidates are collected exact → trimmed → remaining variants
    // (exact preference breaks ties, including all-unstamped parks).
    const candidates: ParkedPlaylistDraft[] = [];
    const consider = (park: ParkedPlaylistDraft | undefined): void => {
      if (park && !candidates.includes(park)) candidates.push(park);
    };
    consider(parkedPlaylistDrafts.get(playlistId));
    if (trimmed !== playlistId) consider(parkedPlaylistDrafts.get(trimmed));
    for (const [key, park] of parkedPlaylistDrafts) {
      try { if (typeof key === 'string' && rustTrim(key) === trimmed) consider(park); } catch { /* skip the unreadable key */ }
    }
    if (candidates.length === 0) return null;
    let best = candidates[0];
    let bestTick = typeof best.writeTick === 'number' && Number.isFinite(best.writeTick) ? best.writeTick : 0;
    for (const park of candidates.slice(1)) {
      const tick = typeof park.writeTick === 'number' && Number.isFinite(park.writeTick) ? park.writeTick : 0;
      if (tick > bestTick) { best = park; bestTick = tick; }
    }
    return best;
  } catch { return null; }
};

/** Purge every park keyed by a trim-variant of `keepKey` (round-49):
 *  a park WRITE under one spelling must not leave a stale park under
 *  another spelling of the same id for a later lookup to resurrect
 *  (the lookup now picks the highest writeTick, so a surviving older
 *  variant could still win after the fresh park is consumed). */
const purgeTrimVariantParksExcept = (keepKey: string): void => {
  try {
    if (typeof keepKey !== 'string') return;
    const trimmed = rustTrim(keepKey);
    if (trimmed === '') return;
    for (const key of [...parkedPlaylistDrafts.keys()]) {
      if (key === keepKey) continue;
      try { if (typeof key === 'string' && rustTrim(key) === trimmed) parkedPlaylistDrafts.delete(key); } catch { /* skip the unreadable key */ }
    }
  } catch { /* park purge is best-effort */ }
};
/** Trim-keyed park purge (round-48): deletes the exact key, the trimmed
 *  key, and every park keyed by a padding variant of the same id — a
 *  bare delete(rawId) left a trimmed-keyed park to reseed a deleted
 *  incarnation after a same-id recreate. */
const deleteParkedPlaylistDraftFor = (playlistId: unknown): void => {
  try {
    if (typeof playlistId !== 'string') return;
    parkedPlaylistDrafts.delete(playlistId);
    let trimmed = '';
    try { trimmed = rustTrim(playlistId); } catch { return; }
    if (trimmed !== '' && trimmed !== playlistId) parkedPlaylistDrafts.delete(trimmed);
    if (trimmed === '') return;
    for (const key of [...parkedPlaylistDrafts.keys()]) {
      try { if (typeof key === 'string' && rustTrim(key) === trimmed) parkedPlaylistDrafts.delete(key); } catch { /* skip the unreadable key */ }
    }
  } catch { /* park purge is best-effort */ }
};
/** Park invalidation watcher: a playlist deleted from the Playlists tab
 *  while this panel is UNMOUNTED (away) must purge its park — otherwise a
 *  later recreate under the same id reseeds the deleted incarnation's
 *  edits. (The drawer-delete and unmount-park paths already handle their
 *  own cases; this covers the away case, where neither runs.) Installed
 *  once at module load and never uninstalled, so it observes removals
 *  while unmounted. A non-array/unreadable list keeps the previous id
 *  set (no purge on an unprovable removal). */
let parkWatcherPrevIds: Set<string> | null = null;
/** Per-playlist incarnation seqs (id-presence continuity): the watcher
 *  bumps an id's seq when it DISAPPEARS from the store list (tombstone)
 *  and again when it (re)APPEARS, so a park stamped with an older seq
 *  belongs to a deleted incarnation even if the park itself survived
 *  the purge (e.g. written by a save landing after the deletion was
 *  observed, or a delete+recreate the watcher saw as disappearance +
 *  reappearance across two updates). Reseed checks compare the park's
 *  stamp against the CURRENT seq for the id. */
let playlistIncarnationSeq = 0;
const playlistIncarnationById = new Map<string, number>();
const currentPlaylistIncarnation = (playlistId: string): number => {
  // Trim-keyed lookup: incarnation seqs are recorded under the TRIMMED
  // store id, so a padded caller id must resolve to that same entry
  // (raw-key fallback kept for any legacy padded seeding).
  try {
    const trimmed = typeof playlistId === 'string' ? rustTrim(playlistId) : playlistId;
    return playlistIncarnationById.get(trimmed) ?? playlistIncarnationById.get(playlistId) ?? 0;
  } catch { return 0; }
};
const parkIncarnationStale = (park: ParkedPlaylistDraft, playlistId: string): boolean => {
  try {
    return park.incarnationSeq !== undefined && park.incarnationSeq !== currentPlaylistIncarnation(playlistId);
  } catch { return false; }
};
const playlistIdsInStore = (): Set<string> | null => {
  try {
    const list = useAppStore.getState().playlists;
    if (!Array.isArray(list)) return null;
    const ids = new Set<string>();
    for (const entry of list) {
      const id = safeTrimmedPlaylistId(entry);
      if (id) ids.add(id);
    }
    return ids;
  } catch { return null; }
};
let parkWatcherInstalled = false;
const ensureParkInvalidationWatcher = (): void => {
  if (parkWatcherInstalled) return;
  parkWatcherInstalled = true;
  parkWatcherPrevIds = playlistIdsInStore();
  // Seed incarnation seqs for ids already present at install.
  try {
    if (parkWatcherPrevIds) {
      for (const id of parkWatcherPrevIds) playlistIncarnationById.set(id, ++playlistIncarnationSeq);
    }
  } catch { /* incarnation seeding best-effort */ }
  try {
    useAppStore.subscribe(() => {
      try {
        const currentIds = playlistIdsInStore();
        if (!currentIds) return;
        const prevIds = parkWatcherPrevIds;
        parkWatcherPrevIds = currentIds;
        if (!prevIds) return;
        for (const id of prevIds) {
          if (!currentIds.has(id)) {
            // Disappearance: tombstone-bump the incarnation (a later
            // recreate gets a fresh seq, so any park stamped before the
            // deletion reads stale at reseed) and purge its park.
            // Trim-keyed purge: parks are keyed by the RAW draft id
            // (possibly padded) while store ids here are trimmed, so
            // purge every park whose key trims to the vanished id —
            // a bare delete(id) missed padded-key parks entirely.
            try { playlistIncarnationById.set(id, ++playlistIncarnationSeq); } catch { /* best-effort */ }
            try {
              for (const parkKey of [...parkedPlaylistDrafts.keys()]) {
                try {
                  if (typeof parkKey === 'string' && rustTrim(parkKey) === id) parkedPlaylistDrafts.delete(parkKey);
                } catch { /* skip the unreadable key */ }
              }
            } catch { /* purge is best-effort */ }
          }
        }
        for (const id of currentIds) {
          if (!prevIds.has(id)) {
            try { playlistIncarnationById.set(id, ++playlistIncarnationSeq); } catch { /* best-effort */ }
          }
        }
      } catch { /* watcher must never break the store dispatch */ }
    });
  } catch { /* subscription unavailable: parks just lack away-invalidation */ }
};
ensureParkInvalidationWatcher();
/** Monotonic tick shared by base advances and park writes, module-wide:
 *  cross-instance ordering (a replaced instance's save landing vs the
 *  remounted instance's base) needs ONE counter, not per-instance ones. */
let playlistParkTickSeq = 0;
const nextPlaylistParkTick = (): number => ++playlistParkTickSeq;
/** Latest base-advance tick per playlist (the tick that set the CURRENT
 *  base somewhere). A save park is current own-save proof only while its
 *  baseTick still equals this — any later advance to a different base
 *  (including a legitimate elsewhere change) moves it past the park. */
const playlistLatestBaseTickById = new Map<string, number>();
/** Trim-keyed latest-base-tick lookup (round-48, park-watcher parity):
 *  ticks are recorded under the writing instance's raw id, so a padded
 *  lookup must still resolve the trimmed entry (raw fallback kept). */
const latestPlaylistBaseTickIfAny = (playlistId: string): number | undefined => {
  try {
    // Trimmed-key MAX vs exact (round-49): ticks are mirrored under
    // both spellings at advance time, but a later advance under ONE
    // spelling (its mirror is the other) can leave the exact key
    // holding an OLDER tick — returning exact first under-reported
    // the latest base advance. The max over exact, trimmed, and
    // every trim-variant key is the true latest tick.
    let best: number | undefined;
    const consider = (value: unknown): void => {
      if (typeof value === 'number' && Number.isFinite(value) && (best === undefined || value > best)) best = value;
    };
    consider(playlistLatestBaseTickById.get(playlistId));
    const trimmed = typeof playlistId === 'string' ? rustTrim(playlistId) : '';
    if (trimmed !== '' && trimmed !== playlistId) consider(playlistLatestBaseTickById.get(trimmed));
    if (trimmed !== '') {
      for (const [key, tick] of playlistLatestBaseTickById) {
        try { if (typeof key === 'string' && rustTrim(key) === trimmed) consider(tick); } catch { /* skip the unreadable key */ }
      }
    }
    return best;
  } catch { return undefined; }
};
const latestPlaylistBaseTick = (playlistId: string): number => latestPlaylistBaseTickIfAny(playlistId) ?? 0;
/** Guarded playlist-item list: a non-array reads as empty (or the
 *  fallback's list), and only plain valid picks survive (photo draws and
 *  workshop picks with a string id) — a malformed item (null, a throwing
 *  `kind`, a non-string wallpaperId) is dropped instead of crashing the
 *  editor's `.filter`/`.some` passes over the seeded draft. Valid items
 *  are shallow-copied so field order/JSON equality with a well-formed
 *  source is preserved. */
const sanitizePlaylistItems = (raw: unknown): Playlist['items'] => {
  const out: Playlist['items'] = [];
  try {
    if (!Array.isArray(raw)) return out;
    for (const item of raw) {
      try {
        if (!item || typeof item !== 'object') continue;
        const kind = (item as { kind?: unknown }).kind;
        if (kind === 'photo_api_draw') out.push({ ...(item as object) } as Playlist['items'][number]);
        else if (kind === 'workshop' && typeof (item as { wallpaperId?: unknown }).wallpaperId === 'string') {
          out.push({ ...(item as object) } as Playlist['items'][number]);
        }
      } catch { /* skip the malformed item */ }
    }
  } catch { /* unreadable list reads as empty */ }
  return out;
};

/** Draft seed sanitize (items array / string name guards): a foreign or
 *  malformed playlist (non-string name, non-array items, invalid mode,
 *  throwing getters) seeds a draft the editor can render, falling back
 *  to the stored playlist's own fields where they are valid. Well-formed
 *  input passes through JSON-equal (seeded clean stays clean). */
const sanitizePlaylistDraft = (value: unknown, fallback?: Playlist): Playlist => {
  const read = (rec: Record<string, unknown>, key: string): unknown => {
    try { return rec[key]; } catch { return undefined; }
  };
  const asRec = (v: unknown): Record<string, unknown> =>
    v && typeof v === 'object' ? v as Record<string, unknown> : {};
  const rec = asRec(value);
  const fb = asRec(fallback);
  let out: Record<string, unknown>;
  try { out = { ...rec }; } catch {
    try { out = { ...fb }; } catch { out = {}; }
  }
  const idRaw = read(rec, 'playlistId');
  const fbId = read(fb, 'playlistId');
  if (typeof idRaw !== 'string') out.playlistId = typeof fbId === 'string' ? fbId : '';
  const nameRaw = read(rec, 'name');
  const fbName = read(fb, 'name');
  if (typeof nameRaw !== 'string') out.name = typeof fbName === 'string' ? fbName : 'Playlist';
  const validMode = (m: unknown): m is Playlist['mode'] => m === 'photos_only' || m === 'workshop_only' || m === 'mixed';
  const modeRaw = read(rec, 'mode');
  if (!validMode(modeRaw)) {
    const fbMode = read(fb, 'mode');
    out.mode = validMode(fbMode) ? fbMode : 'mixed';
  }
  const intervalRaw = read(rec, 'intervalSeconds');
  if (intervalRaw !== undefined && !(typeof intervalRaw === 'number' && Number.isFinite(intervalRaw))) {
    const fbInterval = read(fb, 'intervalSeconds');
    out.intervalSeconds = typeof fbInterval === 'number' && Number.isFinite(fbInterval) ? fbInterval : 0;
  }
  const itemsRaw = read(rec, 'items');
  out.items = sanitizePlaylistItems(Array.isArray(itemsRaw) ? itemsRaw : read(fb, 'items'));
  return out as unknown as Playlist;
};

/** Stash seed sanitize (PlaylistEditor parity): non-array workshop/photos
 *  lists fall back to the fallback stash's lists (else empty), malformed
 *  items drop, and a non-string playlistId reads as ''. */
const sanitizePlaylistStash = (value: unknown, fallback?: PlaylistModeStash | null): PlaylistModeStash | null => {
  if (!value || typeof value !== 'object') return null;
  const read = (rec: Record<string, unknown>, key: string): unknown => {
    try { return rec[key]; } catch { return undefined; }
  };
  const rec = value as Record<string, unknown>;
  const fb = fallback && typeof fallback === 'object' ? fallback as unknown as Record<string, unknown> : {};
  let out: Record<string, unknown>;
  try { out = { ...rec }; } catch {
    try { out = { ...fb }; } catch { out = {}; }
  }
  if (typeof read(rec, 'playlistId') !== 'string') {
    const fbId = read(fb, 'playlistId');
    out.playlistId = typeof fbId === 'string' ? fbId : '';
  }
  const workshopRaw = read(rec, 'workshop');
  out.workshop = sanitizePlaylistItems(Array.isArray(workshopRaw) ? workshopRaw : read(fb, 'workshop'));
  const photosRaw = read(rec, 'photos');
  out.photos = sanitizePlaylistItems(Array.isArray(photosRaw) ? photosRaw : read(fb, 'photos'));
  return out as unknown as PlaylistModeStash;
};

const clonePlaylistDraft = (p: Playlist, fallback?: Playlist): Playlist => {
  // Deep clone a well-formed draft; a circular/throwing one falls back
  // to the field-by-field sanitize instead of throwing out of the park.
  const json = safeJsonStringify(p);
  if (json !== undefined) {
    try { return sanitizePlaylistDraft(JSON.parse(json) as Playlist, fallback); } catch { /* fall through */ }
  }
  return sanitizePlaylistDraft(p, fallback);
};
const clonePlaylistStash = (s: PlaylistModeStash | null | undefined): PlaylistModeStash | null => {
  if (!s) return null;
  const json = safeJsonStringify(s);
  if (json !== undefined) {
    try { return sanitizePlaylistStash(JSON.parse(json) as PlaylistModeStash); } catch { /* fall through */ }
  }
  return sanitizePlaylistStash(s);
};
const sanitizeStashForPlaylist = (stash: PlaylistModeStash | null | undefined, playlistId: string): PlaylistModeStash | null => {
  const clean = clonePlaylistStash(stash);
  try { return clean && trimmedPlaylistIdsEqual(clean.playlistId, playlistId) ? clean : null; } catch { return null; }
};
/** String form for base/draft comparisons: safeJsonStringify with an ''
 *  sentinel for unstringifiable values (both sides unstringifiable
 *  compare equal-clean; either side alone differs). */
const playlistJson = (value: unknown): string => safeJsonStringify(value) ?? '';

/** Whether a mode stash diverges from the stash derived from a base
 *  playlist (the editor's seed: kind-filtered item lists, photosExplicit =
 *  any photo pick or a mixed mode — the PlaylistsView draftDirty mirror).
 *  A null/stale-playlist stash is exactly that derived seed (clean); a
 *  diverged stash carries other-mode picks the draft alone does not show. */
const stashDiffersFromDerived = (stash: PlaylistModeStash | null | undefined, base: Playlist): boolean => {
  if (!stash || !trimmedPlaylistIdsEqual(stash.playlistId, base.playlistId)) return false;
  // Malformed sides DIFFER, never read clean: a non-object/array-less
  // base (or a stash whose pick lists are not arrays) cannot prove the
  // stash equals the derived seed, so the park must reseed as dirty
  // rather than being consumed as a clean stored copy.
  if (!base || typeof base !== 'object' || !Array.isArray(base.items)) return true;
  if ((stash.workshop !== undefined && stash.workshop !== null && !Array.isArray(stash.workshop))
    || (stash.photos !== undefined && stash.photos !== null && !Array.isArray(stash.photos))) return true;
  const derivedPhotosExplicit = base.items.some((i) => i.kind === 'photo_api_draw') || base.mode === 'mixed';
  // Normalize a lone synthetic fallback draw out of BOTH sides (the
  // PlaylistsView draftDirty mirror): workshop_only -> mixed inserts a
  // forced draw, and returning to workshop_only captures it as
  // photos=[draw] / explicit — behaviourally the derived seed ([] /
  // not explicit), not a stash edit. Explicit-zero ([] / explicit)
  // stays distinct.
  const norm = (workshop: Playlist['items'], photos: Playlist['items'], photosExplicit: boolean | undefined) => {
    const loneDraw = photos.length === 1 && photos[0].kind === 'photo_api_draw';
    return JSON.stringify({
      workshop,
      photos: loneDraw ? [] : photos,
      photosExplicit: loneDraw ? false : (photosExplicit ?? derivedPhotosExplicit),
    });
  };
  return norm(stash.workshop ?? [], stash.photos ?? [], stash.photosExplicit)
    !== norm(
      base.items.filter((i) => i.kind === 'workshop'),
      base.items.filter((i) => i.kind === 'photo_api_draw'),
      derivedPhotosExplicit,
    );
};
const stashDiffersFromDerivedJson = (stash: PlaylistModeStash | null | undefined, baseJson: string): boolean => {
  if (!stash) return false;
  try {
    return stashDiffersFromDerived(stash, JSON.parse(baseJson) as Playlist);
  } catch {
    // Malformed base (unparseable JSON / throwing getters): the stash
    // cannot be proven equal to the derived seed, so it DIFFERS — a
    // clean verdict here would silently consume a dirty park.
    return true;
  }
};
/** Park dirtiness is draft-vs-base OR stash-vs-derived-from-base: a stash-only
 *  divergence (other-mode picks with an untouched draft) is genuinely dirty
 *  and must reseed (with its stash) instead of being consumed as clean. */
const parkIsDirty = (park: { draft: Playlist; baseJson: string; stash?: PlaylistModeStash | null }): boolean =>
  safeJsonStringify(park.draft) !== park.baseJson || stashDiffersFromDerivedJson(park.stash ?? null, park.baseJson);

export const PlaylistDetails: React.FC<{ playlist: Playlist; onClose: () => void; onMore: () => void; onPlaylistDeleted?: (playlistId: string) => void; active?: boolean }> = ({ playlist, onClose, onMore, onPlaylistDeleted, active = true }) => {
  // Single guarded playlistId snapshot (round-51): read ONCE per render here
  // and reused by every keying/park/base-tick derivation below — a throwing
  // or per-read-varying getter can no longer pair one id's park/base tick
  // with another id's identity.
  const playlistIdSnapshot: string = ((): string => {
    try {
      const v: unknown = playlist?.playlistId;
      return typeof v === 'string' ? v : '';
    } catch { return ''; }
  })();
  const savePlaylist = useAppStore((s) => s.savePlaylist);
  const deletePlaylist = useAppStore((s) => s.deletePlaylist);
  const playbackNext = useAppStore((s) => s.playbackNext);
  const monitorId = useAppStore((s) => {
    try {
      const list = Array.isArray(s.monitors) ? s.monitors : [];
      const m = list.find((x) => { try { return !!x && x.monitorId === s.selectedMonitorId; } catch { return false; } }) ?? list[0];
      try { return m?.monitorId; } catch { return undefined; }
    } catch { return undefined; }
  });
  // The DRAWN (span-routed) monitor for Next: in span mode the selected
  // carrier draws the span source's entry, and the shared Next claim is
  // keyed by that drawn source (PlaybackBar parity) — keying the carrier
  // let a Next from another surface for the drawn source (and vice
  // versa) both fire. Resolved inside the selector from live state so a
  // routing flip alone re-keys the pending subscription below.
  const drawnNextMonitorId = useAppStore((s) => {
    try {
      const list = Array.isArray(s.monitors) ? s.monitors : [];
      const carrier = list.find((x) => { try { return !!x && x.monitorId === s.selectedMonitorId; } catch { return false; } }) ?? list[0];
      let carrierId: string | undefined;
      try { carrierId = carrier?.monitorId; } catch { carrierId = undefined; }
      if (!carrierId) return null;
      return drawnRoutingSnapshotForMonitor(s, carrierId).drawnMonitorId ?? carrierId;
    } catch { return monitorId ?? null; }
  });
  // Reactive load gate for disabling Save/Delete (the live
  // playlistsLoadGateOk check): while the gate fails the buttons are
  // disabled instead of enabled-but-silent, and a refused activation
  // toasts the reason instead of returning silently.
  const playlistsReadyGate = useAppStore((s) => {
    // Guarded snapshot (round-51): each flag read ONCE inside the try — a
    // throwing getter on foreign seeded state fails CLOSED (not ready)
    // instead of throwing out of the selector and taking the panel down.
    try {
      const loaded: unknown = s.loaded;
      const playlistsLoaded: unknown = s.playlistsLoaded;
      const loadFailed: unknown = s.loadFailed;
      return !!loaded && !!playlistsLoaded && !loadFailed;
    } catch { return false; }
  });
  const playingHere = useAppStore((s) => {
    try {
      const list = Array.isArray(s.monitors) ? s.monitors : [];
      const m = list.find((x) => { try { return !!x && x.monitorId === s.selectedMonitorId; } catch { return false; } }) ?? list[0];
      let kind: unknown;
      let pid: unknown;
      try {
        const src = m?.activeSource;
        // Single-read kind (round-53): branch on the captured `kind`
        // instead of re-reading `src.kind` for the playlistId leg.
        kind = src?.kind;
        pid = src && kind === 'playlist' ? (src as { playlistId?: unknown }).playlistId : undefined;
      } catch { return false; }
      let wantId: unknown;
      try { wantId = playlistIdSnapshot; } catch { return false; }
      // Trim-match (Rust trim BOTH sides): a padded stored playlist id on
      // either side still counts as playing here.
      const trimmedPid = typeof pid === 'string' ? rustTrim(pid) : null;
      const trimmedWant = typeof wantId === 'string' ? rustTrim(wantId) : null;
      return kind === 'playlist' && trimmedPid !== null && trimmedWant !== null && trimmedPid !== '' && trimmedPid === trimmedWant;
    } catch { return false; }
  });
  // Parked-draft seed (see parkedPlaylistDrafts above), consumed ONCE at
  // mount: the park is deleted whatever the outcome, so a lingering park
  // can never reseed edits that were later discarded (Undo / save /
  // playlist switch) on a subsequent remount. A park reseeds when it is
  // genuinely dirty against its own edit base, EVEN IF the store copy
  // changed while away (stale base): the parked base is kept, so the
  // changed-elsewhere save guard still blocks overwriting the new copy.
  // Only a clean park (draft == baseJson AND stash == derived-from-base) is
  // just the old stored copy; either divergence reseeds draft+stash.
  const parkedAtMount = parkedDraftFor(playlistIdSnapshot);
  const parkSeed: { draft: Playlist; baseJson: string; stash: PlaylistModeStash | null; baseTick?: number; writeTick?: number; isSavePark?: boolean } | null = (() => {
    try {
    if (!parkedAtMount || !trimmedPlaylistIdsEqual(parkedAtMount.draft.playlistId, playlistIdSnapshot)) return null;
    // Incarnation continuity: a park from a deleted incarnation (the
    // playlist was deleted — e.g. from the Playlists tab — and recreated
    // under the same id while this panel was away) must not reseed its
    // edits onto the new incarnation, even if the away-purge watcher
    // missed the disappearance (park written after it was observed).
    if (parkIncarnationStale(parkedAtMount, playlistIdSnapshot)) return null;
    if (!parkIsDirty(parkedAtMount)) return null;
    return { draft: parkedAtMount.draft, baseJson: parkedAtMount.baseJson, stash: parkedAtMount.stash ?? null, baseTick: parkedAtMount.baseTick, writeTick: parkedAtMount.writeTick, isSavePark: parkedAtMount.isSavePark };
    } catch { return null; }
  })();
  // Consume the park once this mount commits (not during render, so a
  // discarded/StrictMode-doubled render can never eat a seed it did not
  // commit): whatever was seeded above, the park is gone afterwards.
  useEffect(() => {
    deleteParkedPlaylistDraftFor(playlistIdSnapshot);
  }, []);
  const [draft, setDraft] = useState<Playlist>(() => (parkSeed ? clonePlaylistDraft(parkSeed.draft, playlist) : sanitizePlaylistDraft(playlist)));
  // Editor mode stash (other-mode picks + explicit-zero flag), parked with
  // the draft above: the draft alone is only the current mode's view, so
  // without the stash a selection switch would lose the other mode's
  // picks (reseeded on remount from the park, keyed by playlistId).
  const [editorStash, setEditorStash] = useState<PlaylistModeStash | null>(() =>
    sanitizeStashForPlaylist(parkSeed?.stash ?? null, playlistIdSnapshot));
  const editorStashRef = useRef<PlaylistModeStash | null>(editorStash);
  const setEditorStashBoth = (next: PlaylistModeStash | null): void => {
    editorStashRef.current = next;
    setEditorStash(next);
  };
  const handleEditorStashChange = (next: PlaylistModeStash): void => setEditorStashBoth(next);
  const [saving, setSaving] = useState(false);
  const savingRef = useRef(false);
  const [deleting, setDeleting] = useState(false);
  const deletingRef = useRef(false);
  // Shared Next registry (module-level, above): pending state is derived
  // from the per-monitor claim, not instance-local state, so a Next fired
  // from the PlaybackBar (or another surface) disables this button too
  // and this surface cannot fire a second concurrent advance.
  const nextPending = usePlaybackNextPending(drawnNextMonitorId ?? monitorId ?? null);
  const nextPendingRef = useRef(nextPending);
  nextPendingRef.current = nextPending;
  // This surface's shared Next claims, HELD until each monitor's item
  // identity actually changes (like the PlaybackBar's snapshot): releasing
  // at invoke settle re-enabled Next on a fast ack before the next item
  // landed (double-advance), while a never-settling invoke would leak the
  // registry claim forever — hence the 8s failsafe release.
  //
  // Claims are keyed BY MONITOR, not held in a single ref: a monitor
  // switch mid-flight lets a second claim (for the new monitor) start
  // while the first is still held. With one ref, the second claim
  // overwrote the first, its failsafe timer then token-mismatched
  // against the current ref and no-opped, and the item-change
  // subscription only ever checked the current claim — the first
  // monitor's registry entry leaked forever (its Next disabled for the
  // session). Release always goes by the CAPTURED monitor + token.
  // monitorId is the CLICKED carrier (existence/refresh checks, PlaybackBar
  // snap parity); drawnMonitorId is the drawn span source the shared claim
  // is keyed by (map key + registry release) — see the claim site below.
  type NextClaim = { monitorId: string; token: number; itemId: string | null; timer: ReturnType<typeof setTimeout> | null; attempt: number; drawnMonitorId: string | null; drawsSpan: boolean; routingEpoch: string };
  const nextClaimsRef = useRef(new Map<string, NextClaim>());
  const nextClaimRef = useRef<NextClaim | null>(null);
  const nextAttemptRef = useRef(0);
  const releaseNextClaim = (expectedToken?: number, capturedMonitorId?: string): void => {
    const releaseClaim = (claim: NextClaim): void => {
      // The map/registry key is the DRAWN monitor the claim was taken
      // on (claim.monitorId is the clicked carrier — see NextClaim).
      const claimKey = claim.drawnMonitorId ?? claim.monitorId;
      // Delete only while this exact claim is still the held one for
      // its monitor (a newer claim for the same monitor owns it now).
      if (nextClaimsRef.current.get(claimKey)?.token !== claim.token) return;
      nextClaimsRef.current.delete(claimKey);
      // Invalidate any still-in-flight invoke's catch for THIS claim:
      // after a release (failsafe / item change / unmount) its
      // rejection is stale. Other monitors' claims keep their attempts.
      nextAttemptRef.current += 1;
      if (nextClaimRef.current === claim) {
        nextClaimRef.current = [...nextClaimsRef.current.values()].at(-1) ?? null;
      }
      if (claim.timer) clearTimeout(claim.timer);
      endPlaybackNext(claimKey, claim.token);
      if (!isPlaybackNextPending(claimKey)) nextPendingRef.current = false;
    };
    if (capturedMonitorId !== undefined) {
      const held = nextClaimsRef.current.get(capturedMonitorId);
      if (!held) return;
      if (expectedToken !== undefined && held.token !== expectedToken) return;
      releaseClaim(held);
      return;
    }
    if (expectedToken !== undefined) {
      const held = [...nextClaimsRef.current.values()].find((c) => c.token === expectedToken);
      if (held) releaseClaim(held);
      return;
    }
    // No selector: release every claim this surface holds (unmount).
    [...nextClaimsRef.current.values()].forEach(releaseClaim);
  };
  useEffect(() => useAppStore.subscribe((state) => {
    // Check EVERY held claim's monitor, not just the latest: a claim
    // for a monitor switched away from must still release when that
    // monitor's item changes (see the per-monitor map above).
    for (const claim of [...nextClaimsRef.current.values()]) {
      // Guarded lookup: a non-array/throwing monitors read (or a
      // throwing entry) cannot prove a disconnect — skip this claim
      // (held until a readable state or the failsafe) instead of
      // throwing out of the subscription and losing the release check.
      let m: ReturnType<typeof useAppStore.getState>['monitors'][number] | undefined;
      try {
        if (!Array.isArray(state.monitors)) continue;
        m = state.monitors.find((x) => { try { return !!x && x.monitorId === claim.monitorId; } catch { return false; } });
      } catch { continue; }
      // Missing monitor = disconnected (PlaybackBar parity): a conclusive
      // disconnect releases the claim immediately instead of skipping this
      // claim forever and leaking it until the failsafe.
      if (!m) { releaseNextClaim(claim.token, claim.drawnMonitorId ?? claim.monitorId); continue; }
      // Captured-routing identity only: recomputing drawn routing here
      // could switch entries mid-flight and falsely clear the claim.
      const itemId = capturedDrawnItemId(state, claim);
      if (itemId !== claim.itemId) releaseNextClaim(claim.token, claim.drawnMonitorId ?? claim.monitorId);
    }
  }), []);
  // Release this surface's Next claims on unmount: a selection switch unmounts
  // the panel AND this subscription, so without this the claims (and every
  // other surface's Next for those monitors) are held until the failsafe.
  useEffect(() => () => { releaseNextClaim(); }, []);
  // Shared busy registry (Playlists view save/import/delete): subscribing
  // disables this panel's editor/Save/Undo/Delete while any of them is in
  // flight.
  const playlistsBusy = usePlaylistsBusy();
  const sharedBusy = playlistsBusy.savingDraft || playlistsBusy.importingPlaylists || playlistsBusy.deletingPlaylist;
  // The playlists load gate also drives panelDisabled (not only the
  // Save/Delete disabled attributes): a gate flip disabling Save/Delete
  // drops their focus to <body>, and the focus-recovery effects below
  // key on panelDisabled transitions — without the gate in it, the
  // re-enable flip never fired and focus stayed stranded on <body>.
  // Blur handlers reading panelDisabledRef likewise keep the had-focus
  // records across a gate disable.
  const panelDisabled = saving || deleting || sharedBusy || !playlistsReadyGate;
  const panelDisabledRef = useRef(panelDisabled);
  panelDisabledRef.current = panelDisabled;
  // Focus recovery for controls that disabling drops to <body> (Save, Next,
  // Delete, and any editor field): on settle, return focus to the control
  // that had it (failure: still enabled) or to the editor's name field.
  // Specific-control effects are declared before the generic panel one so
  // they claim their focus first. panelHadFocus also covers WKWebView,
  // where a mouse click on Save does not focus it — focus sits inside the
  // panel (e.g. the name input the editor disables while saving).
  const rootRef = useRef<HTMLDivElement>(null);
  const saveBtnRef = useRef<HTMLButtonElement>(null);
  const saveHadFocusRef = useRef(false);
  const nextBtnRef = useRef<HTMLButtonElement>(null);
  const nextHadFocusRef = useRef(false);
  // The playlist the Next had-focus record belongs to: a selection switch
  // must not pair the previous playlist's record with an external
  // playingHere flip on the new one (wrong name input refocused).
  const nextFocusPlaylistIdRef = useRef<string | null>(null);
  const nextDisabledRenderRef = useRef(false);
  nextDisabledRenderRef.current = nextPending || panelDisabled;
  const deleteBtnRef = useRef<HTMLButtonElement>(null);
  const deleteHadFocusRef = useRef(false);
  const undoHadFocusRef = useRef(false);
  const panelHadFocusRef = useRef(false);
  const focusNameInput = () => {
    rootRef.current?.querySelector<HTMLElement>('input[aria-label="Playlist name"]:not(:disabled)')?.focus();
  };
  const prevNextDisabledRef = useRef(false);
  useEffect(() => {
    const disabledNow = nextPending || panelDisabled;
    const wasDisabled = prevNextDisabledRef.current;
    prevNextDisabledRef.current = disabledNow;
    if (!wasDisabled || disabledNow || !nextHadFocusRef.current) return;
    // Still focused on Next: preserve the record (round-55, DetailsDrawer
    // Apply/Favorite settle parity) — clearing it here ate the recovery a
    // later disable-drop/external flip needs, since no onFocus re-arms a
    // button that simply stayed focused.
    if (nextBtnRef.current && document.activeElement === nextBtnRef.current) return;
    nextHadFocusRef.current = false;
    if (document.activeElement !== document.body) return;
    const btn = nextBtnRef.current;
    if (btn && !btn.disabled) btn.focus();
    else focusNameInput();
  }, [nextPending, panelDisabled]);
  // Drawer closed (scrim/close): the panel stays mounted inert, and the
  // Next button's blur-to-<body> (relatedTarget null, kept for the flip
  // recovery) must not survive the close — a later external flip would
  // otherwise steal body-parked focus into the inert drawer / heading.
  useEffect(() => {
    if (!active) { nextHadFocusRef.current = false; nextFocusPlaylistIdRef.current = null; }
  }, [active]);
  // External playingHere flip: the Next button unmounts (another surface
  // rotated this playlist off the display) dropping its focus to <body> —
  // no disable/settle transition fires. Refocus the editor's name field /
  // view heading when the flip takes the button away from under focus.
  // Gated on drawer-active and playlist identity: an inert (closed)
  // drawer or a record from a previous playlist must never reclaim.
  const prevPlayingHereRef = useRef(playingHere);
  useEffect(() => {
    const wasPlaying = prevPlayingHereRef.current;
    prevPlayingHereRef.current = playingHere;
    if (!wasPlaying || playingHere || !nextHadFocusRef.current) return;
    const forId = nextFocusPlaylistIdRef.current;
    nextHadFocusRef.current = false;
    nextFocusPlaylistIdRef.current = null;
    if (!active || !forId || !trimmedPlaylistIdsEqual(forId, playlistIdSnapshot)) return;
    if (document.activeElement !== document.body) return;
    focusNameInput();
    if (document.activeElement === document.body) {
      document.querySelector<HTMLElement>('.view-content h2[tabindex="-1"]')?.focus();
    }
  }, [playingHere, active, playlistIdSnapshot]);
  const prevDeleteDisabledRef = useRef(false);
  useEffect(() => {
    const wasDisabled = prevDeleteDisabledRef.current;
    prevDeleteDisabledRef.current = panelDisabled;
    if (!wasDisabled || panelDisabled || !deleteHadFocusRef.current) return;
    // Still focused on Delete: preserve the record (round-55 parity
    // with the Next settle above).
    if (deleteBtnRef.current && document.activeElement === deleteBtnRef.current) return;
    deleteHadFocusRef.current = false;
    if (document.activeElement !== document.body) return;
    const btn = deleteBtnRef.current;
    if (btn && !btn.disabled) btn.focus();
    else focusNameInput();
  }, [panelDisabled]);
  const prevPanelDisabledRef = useRef(false);
  useEffect(() => {
    const wasDisabled = prevPanelDisabledRef.current;
    prevPanelDisabledRef.current = panelDisabled;
    if (!wasDisabled || panelDisabled) return;
    const hadSave = saveHadFocusRef.current;
    const hadPanel = panelHadFocusRef.current;
    // Still focused: preserve the records (round-55 parity with the
    // Next/Delete settles above) — Save still holding focus (or focus
    // still inside the panel) at settle must not consume the recovery
    // a later disable-drop needs.
    if (hadSave && saveBtnRef.current && document.activeElement === saveBtnRef.current) return;
    if (hadPanel && rootRef.current && document.activeElement instanceof Node && rootRef.current.contains(document.activeElement)) return;
    saveHadFocusRef.current = false;
    panelHadFocusRef.current = false;
    if ((!hadSave && !hadPanel) || document.activeElement !== document.body) return;
    if (hadSave) {
      const btn = saveBtnRef.current;
      if (btn && !btn.disabled) { btn.focus(); return; }
    }
    focusNameInput();
  }, [panelDisabled]);
  const playlistRef = useRef(playlist);
  playlistRef.current = playlist;
  // Latest RENDER snapshot of the playlist id (round-52): the unmount
  // park cleanup and the save/delete finally blocks read this plain
  // string instead of re-reading `playlistRef.current.playlistId` off
  // the (possibly throwing/per-read-varying) playlist object at
  // settle/park time — the string was captured at the last render.
  const playlistIdSnapshotRef = useRef(playlistIdSnapshot);
  playlistIdSnapshotRef.current = playlistIdSnapshot;
  // Mounted flag for the delete settle: a mid-delete switch UNMOUNTS this
  // panel (selection moves to a wallpaper/photo), freezing playlistRef at
  // the deleted id — the ref check alone would then call onClose over the
  // NEW selection's drawer and steal its focus.
  const mountedRef = useRef(true);
  useEffect(() => {
    mountedRef.current = true;
    return () => { mountedRef.current = false; };
  }, []);
  // Drawer-open tracking for the delete settle: if the user closes the
  // drawer while the delete is in flight, the success path must NOT
  // call onClose again (App's closeDetails would restore the opener
  // focus over wherever the user has moved since). activeRef reads the
  // CURRENT open state at settle time; the flag latches a close that
  // happened at any point during the flight (even if reopened after).
  const activeRef = useRef(active);
  activeRef.current = active;
  const deleteClosedWhileFlightRef = useRef(false);
  useEffect(() => {
    if (!active) deleteClosedWhileFlightRef.current = true;
  }, [active]);
  const draftRef = useRef(draft);
  draftRef.current = draft;
  // The playlist id the deferred reset belongs to: a bare boolean would pair
  // a reset captured for one playlist with settling for another.
  const pendingResetRef = useRef<string | null>(null);
  const lastPlaylistJsonRef = useRef(playlistJson(playlist));
  const lastPlaylistRef = useRef(playlist);
  // Edit-base token: the store JSON this draft was seeded/synced from.
  // save() rechecks it against the live store copy so a playlist changed
  // elsewhere since editing began is never silently overwritten.
  const baseJsonRef = useRef(parkSeed?.baseJson ?? playlistJson(playlist));
  // Base-advance tick for THIS instance's baseJsonRef, in the shared
  // module tick space. Seeded from the park seed's base tick (or the
  // latest tick recorded for this playlist at mount).
  const baseSeqRef = useRef<number>(parkSeed?.baseTick ?? latestPlaylistBaseTick(playlistIdSnapshot));
  // The ONLY way baseJsonRef advances: a changed value takes a fresh
  // shared tick (recorded as the playlist's latest base tick) so park
  // freshness can be ordered against it across instances; a same-value
  // assignment just adopts the latest known tick for that base.
  const advanceBaseJson = (nextJson: string, forPlaylistId: string = playlistIdSnapshot): void => {
    if (nextJson === baseJsonRef.current) {
      const latest = latestPlaylistBaseTickIfAny(forPlaylistId);
      if (latest !== undefined) baseSeqRef.current = latest;
      return;
    }
    baseJsonRef.current = nextJson;
    const tick = nextPlaylistParkTick();
    baseSeqRef.current = tick;
    playlistLatestBaseTickById.set(forPlaylistId, tick);
    // Trim-keyed mirror (round-48): a later instance looking this tick
    // up by the trimmed store id must find the same latest tick.
    try {
      const trimmedForTick = typeof forPlaylistId === 'string' ? rustTrim(forPlaylistId) : '';
      if (trimmedForTick !== '' && trimmedForTick !== forPlaylistId) playlistLatestBaseTickById.set(trimmedForTick, tick);
    } catch { /* raw key above already recorded */ }
  };
  // First-recognition expiry for a save-landing park: when an incoming /
  // store JSON EQUALS a save park's base, that park is spent as own-save
  // proof — delete it whether or not it still passes, so it can never be
  // replayed later (the store legitimately returning to that earlier
  // content must rebase through the normal changed-elsewhere guard).
  // Returns true only when the park is still current: its baseTick is
  // STILL the latest base tick for the playlist (no base advance since
  // the save that wrote it).
  const expireSaveParkOnRecognition = (forPlaylistId: string, json: string): boolean => {
    const park = parkedDraftFor(forPlaylistId);
    if (!park || !park.isSavePark || park.baseJson !== json) return false;
    deleteParkedPlaylistDraftFor(forPlaylistId);
    return park.baseTick !== undefined && park.baseTick === latestPlaylistBaseTick(forPlaylistId);
  };
  // Park the live draft on unmount (selection switch unmounts this panel):
  // switching back reseeds it instead of silently discarding the edits.
  // Keyed to the playlist the draft belongs to, so a switch that already
  // warned-and-discarded (the playlist-change effect below deletes that
  // park) is never resurrected.
  useEffect(() => () => {
    const current = draftRef.current;
    // Snapshot captured at park time (round-52): the last-render string
    // snapshot, never a `playlistRef.current.playlistId` re-read off the
    // playlist object here at unmount.
    const parkSnapshotId = playlistIdSnapshotRef.current;
    // Existence/tombstone check at park time: a playlist deleted while
    // this panel was mounted (or by this panel's own delete completing
    // into this unmount) must NOT park its draft — a later recreate
    // under the same id would reseed the deleted playlist's edits as a
    // resurrection. Fail-closed exists (unreadable list) still parks.
    if (current && trimmedPlaylistIdsEqual(current.playlistId, parkSnapshotId) && !playlistStillExistsInStore(current)) {
      deleteParkedPlaylistDraftFor(current.playlistId);
      return;
    }
    if (current && trimmedPlaylistIdsEqual(current.playlistId, parkSnapshotId)) {
      const stash = editorStashRef.current;
      // Never downgrade a repaired (save-landing) park written during this
      // instance's life (a mid-flight save landing from a replaced instance
      // writes the returned copy as the park base): parking this instance's
      // stale pre-save base over it would resurrect the false
      // changed-elsewhere verdict on the next remount. Keep this instance's
      // draft/stash, but on the repaired base — ONLY while that save park
      // is still the freshest base: if this instance ADVANCED its base
      // after the park was written (writeTick < this instance's last base
      // tick, e.g. a changed-elsewhere refresh landing after an earlier
      // save), the save park's base is stale and the CURRENT base wins,
      // or away/back would re-park the live draft on the stale save base
      // and the next save would falsely trip changed-elsewhere.
      const existingPark = parkedDraftFor(current.playlistId);
      const preferSaveParkBase = !!existingPark && existingPark.isSavePark === true
        && existingPark.baseJson !== baseJsonRef.current
        && (existingPark.writeTick ?? 0) >= baseSeqRef.current;
      const baseJson = preferSaveParkBase ? existingPark.baseJson : baseJsonRef.current;
      purgeTrimVariantParksExcept(current.playlistId);
      parkedPlaylistDrafts.set(current.playlistId, {
        draft: clonePlaylistDraft(current),
        baseJson,
        baseTick: preferSaveParkBase ? existingPark.baseTick : baseSeqRef.current,
        writeTick: nextPlaylistParkTick(),
        incarnationSeq: currentPlaylistIncarnation(current.playlistId),
        stash: stash && trimmedPlaylistIdsEqual(stash.playlistId, current.playlistId) ? clonePlaylistStash(stash) : null,
      });
    }
  }, []);
  // A different playlist, or a save from elsewhere, resets the form — but never while a
  // save is in flight: the store publishing the saved copy mid-flight would discard
  // edits made after the save started. Suppressing the reset outright would lose that
  // publish entirely, so it is deferred and applied once the save settles. The reset
  // is keyed on playlist CONTENT (JSON), not object identity: a recreated but equal
  // playlist object must not discard a dirty draft. A genuine same-playlist change
  // while dirty preserves the draft and warns instead of silently discarding it.
  useEffect(() => {
    const json = playlistJson(playlist);
    if (json === lastPlaylistJsonRef.current) return;
    const prevPlaylist = lastPlaylistRef.current;
    // Prev-playlist id snapshot (round-53): read ONCE, guarded — the
    // same-playlist checks below compare against this snapshot
    // instead of re-reading a possibly throwing/per-read-varying
    // `playlistId` getter on the previous object per check.
    const prevPlaylistId: unknown = ((): unknown => {
      try { return prevPlaylist?.playlistId; } catch { return undefined; }
    })();
    const prevJson = lastPlaylistJsonRef.current;
    lastPlaylistJsonRef.current = json;
    lastPlaylistRef.current = playlist;
    // Deferral also while DELETING: a publish landing mid-delete must not
    // reset the form (the delete's own completion owns what happens next).
    if (savingRef.current || deletingRef.current) { pendingResetRef.current = playlistIdSnapshot; return; }
    const currentDraft = draftRef.current;
    const draftJson = playlistJson(currentDraft);
    // Own normalized publish counts as a reset: the landing EQUALS the draft
    // (e.g. the backend-normalized copy of our own save arriving after the
    // save settled), so syncing to it loses nothing and must not warn.
    if (draftJson === json) {
      pendingResetRef.current = null;
      // Own-publish recognition spends any save park for this base: it is
      // consumed here so it can never replay as own-save proof later.
      expireSaveParkOnRecognition(playlistIdSnapshot, json);
      advanceBaseJson(json);
      setDraft(sanitizePlaylistDraft(playlist));
      return;
    }
    // Mid-save instance replacement (item 10): this instance reseeded from a
    // park consumed during the save, so its draft is the SUBMITTED copy while
    // the landing is the save's normalized return (name trimmed at save).
    // That landing is our own save, not a change elsewhere: the submitted
    // draft with its name trimmed EQUALS the incoming copy exactly, or a
    // repaired park written at save landing already carries the incoming
    // copy as its base. Adopt the incoming base (keeping any edits made
    // after the remount) instead of the false changed-elsewhere warning.
    if (trimmedPlaylistIdsEqual(prevPlaylistId, playlistIdSnapshot) && trimmedPlaylistIdsEqual(currentDraft.playlistId, playlistIdSnapshot)) {
      // Guarded trimmed-draft JSON: a non-string/throwing name (foreign
      // draft) reads as '' instead of throwing out of the effect.
      let trimmedDraftJson = '';
      try {
        trimmedDraftJson = playlistJson({ ...currentDraft, name: typeof currentDraft.name === 'string' ? rustTrim(currentDraft.name) : currentDraft.name });
      } catch { trimmedDraftJson = ''; }
      if (trimmedDraftJson === json) {
        pendingResetRef.current = null;
        // Own-save landing recognized by trimmed-draft equality: spend the
        // save park for this base on first recognition (never replayable).
        expireSaveParkOnRecognition(playlistIdSnapshot, json);
        advanceBaseJson(json);
        setDraft(sanitizePlaylistDraft(playlist));
        return;
      }
      // Repaired-park proof: only a save park whose baseTick is STILL the
      // latest base tick (no advance since the save that wrote it) counts,
      // and it is consumed on this first recognition either way — a
      // never-expiring park would let the store legitimately returning to
      // that earlier content rebase silently past the guard below.
      if (expireSaveParkOnRecognition(playlistIdSnapshot, json)) {
        pendingResetRef.current = null;
        advanceBaseJson(json);
        return;
      }
    }
    // Dirty is judged against BOTH bases: the draft must actually diverge
    // from what it was seeded from (prevJson — else it is just a stale copy
    // a reset harmlessly refreshes) AND from the INCOMING playlist (else
    // resetting would discard the user's edits). Dirtiness is draft OR
    // stash (parkIsDirty against each base): a stash-diverged clean draft
    // (other-mode picks with an untouched draft) saved elsewhere must
    // warn + keep its edits instead of silently resetting the stash away.
    const dirtyVsPrev = parkIsDirty({ draft: currentDraft, baseJson: prevJson, stash: editorStashRef.current });
    const dirtyVsIncoming = draftJson !== json
      || stashDiffersFromDerivedJson(editorStashRef.current, json);
    const samePlaylist = trimmedPlaylistIdsEqual(prevPlaylistId, playlistIdSnapshot) && trimmedPlaylistIdsEqual(currentDraft.playlistId, playlistIdSnapshot);
    // Different-playlist switch on a REUSED instance (no key/remount —
    // the drawer now keys by id, but a direct prop switch reuses):
    // reseed from the INCOMING playlist's parked dirty draft+stash
    // instead of resetting to its stored copy and ignoring the park
    // (which the old draft's unmount park would then overwrite).
    if (!samePlaylist && !trimmedPlaylistIdsEqual(prevPlaylistId, playlistIdSnapshot)) {
      const incomingParkRaw = parkedDraftFor(playlistIdSnapshot);
      // Stale-incarnation parks (deleted+recreated while away) are
      // discarded, never reseeded onto the new incarnation.
      if (incomingParkRaw && parkIncarnationStale(incomingParkRaw, playlistIdSnapshot)) {
        deleteParkedPlaylistDraftFor(playlistIdSnapshot);
      }
      const incomingPark = incomingParkRaw && !parkIncarnationStale(incomingParkRaw, playlistIdSnapshot) ? incomingParkRaw : null;
      if (incomingPark && trimmedPlaylistIdsEqual(incomingPark.draft.playlistId, playlistIdSnapshot)
        && parkIsDirty(incomingPark)) {
        if (dirtyVsPrev && dirtyVsIncoming) {
          toast.error(new Error(`Your unsaved edits to “${currentDraft.name}” were discarded because a different playlist is now shown.`), 'Playlist changed');
          deleteParkedPlaylistDraftFor(currentDraft.playlistId);
        }
        deleteParkedPlaylistDraftFor(playlistIdSnapshot);
        pendingResetRef.current = null;
        advanceBaseJson(incomingPark.baseJson);
        setEditorStashBoth(sanitizeStashForPlaylist(incomingPark.stash ?? null, playlistIdSnapshot));
        setDraft(clonePlaylistDraft(incomingPark.draft, playlist));
        return;
      }
    }
    if (samePlaylist && dirtyVsPrev && dirtyVsIncoming) {
      toast.error(new Error('This playlist was changed elsewhere. Your unsaved edits are kept — compare before saving, or use Undo changes to discard them.'), 'Playlist changed elsewhere');
      return;
    }
    if (dirtyVsPrev && dirtyVsIncoming) {
      toast.error(new Error(`Your unsaved edits to “${currentDraft.name}” were discarded because a different playlist is now shown.`), 'Playlist changed');
      // The discard was warned about: never resurrect these edits from a
      // park on a later remount.
      deleteParkedPlaylistDraftFor(currentDraft.playlistId);
    }
    pendingResetRef.current = null;
    advanceBaseJson(json);
    // The draft was reset to the incoming copy (different playlist, or a
    // clean draft refreshed from a changed-elsewhere copy): the editor
    // stash must reseed from THAT copy, not resurrect the old picks.
    setEditorStashBoth(null);
    setDraft(sanitizePlaylistDraft(playlist));
  }, [playlist]);
  // Edit-base resync when the draft REACHES the store copy: editing back to
  // exactly the store copy (after a changed-elsewhere publish left the base
  // stale) makes that copy the new base, so a FURTHER edit saves against it
  // instead of being falsely blocked as "changed elsewhere" — the save-time
  // resync in save() alone only fires when the draft still equals the store
  // copy at save time, not when it passed through it and edited on.
  useEffect(() => {
    const playlistJsonStr = playlistJson(playlist);
    if (trimmedPlaylistIdsEqual(draft.playlistId, playlistIdSnapshot) && playlistJson(draft) === playlistJsonStr) {
      // The draft reaching the store copy is also a recognition of that
      // base: spend any save park for it so it cannot replay later.
      expireSaveParkOnRecognition(playlistIdSnapshot, playlistJsonStr);
      advanceBaseJson(playlistJsonStr);
    }
  }, [draft, playlist]);
  // Dirty includes a diverged mode stash (other-mode picks not yet in the
  // draft), judged against the stash derived from this draft's edit base —
  // a stash-only divergence must enable Save/Undo exactly like a draft edit.
  const dirty = playlistJson(draft) !== playlistJson(playlist)
    || stashDiffersFromDerivedJson(editorStash, baseJsonRef.current);

  const save = async () => {
    // Shared registry, like remove(): a view save/import/delete in flight
    // blocks this save (and this save registers while it runs, so the view's
    // writes wait it out); never save while this panel is deleting.
    if (savingRef.current || deletingRef.current || isAnyPlaylistsBusy()) return;
    // Load gate, live at action time: the edit base is judged against the
    // store copy below, so an unloaded/stale/failed list must refuse
    // instead of overwriting from a snapshot that never landed.
    if (!playlistsLoadGateOk()) {
      toast.error(new Error('Your playlists have not loaded yet — try again in a moment.'), 'Playlists not loaded');
      return;
    }
    // Recheck the edit-base token against the live store copy: changed (or
    // deleted) elsewhere since this draft was seeded — warn and don't
    // overwrite (the Playlists view's save reconciliation, mirrored here).
    // Guarded find + stringify: this whole reconciliation runs BEFORE
    // the try below, so an unguarded `.find`/raw stringify threw a
    // silent unhandled rejection (no toast, no save) on a hostile list.
    // Snapshot id (round-53): ONE guarded read of the draft id at
    // save entry drives the store lookup, the base-advance/park-expiry
    // keys below and `savingFor` — no `storeCopy.playlistId` (or
    // second `draft.playlistId`) re-reads, which a throwing/
    // per-read-varying getter could turn into a mismatched identity.
    const savePlaylistIdSnapshot: string = ((): string => {
      try {
        const v: unknown = draft?.playlistId;
        return typeof v === 'string' ? v : playlistIdSnapshot;
      } catch { return playlistIdSnapshot; }
    })();
    const storeCopy = findStoredPlaylistById(savePlaylistIdSnapshot);
    const storeCopyJson = storeCopy ? safeJsonStringify(storeCopy) : undefined;
    const draftNowJson = safeJsonStringify(draftRef.current);
    // Edit-base resync (revert/exact-publish paths): if the draft has become
    // IDENTICAL to the current store copy (the user reverted every edit, or
    // an exact publish landed), the base is simply stale — resync it to the
    // current copy instead of warning "changed elsewhere" over a draft that
    // no longer diverges from anything.
    if (storeCopy && storeCopyJson !== undefined && draftNowJson !== undefined && draftNowJson === storeCopyJson) {
      advanceBaseJson(storeCopyJson, savePlaylistIdSnapshot);
    }
    // Repaired-park adoption (mid-save instance replacement): a save that
    // landed while this instance was reseeding from a consumed park wrote a
    // repaired park whose base IS the current store copy (our own save's
    // return). Adopt that base instead of refusing this save as changed
    // elsewhere over our own landing.
    if (storeCopy) {
      // Save-park proof, spent on first recognition and only while current
      // (park baseTick still the latest base tick): a stale/lingering save
      // park matching a store copy the store legitimately returned to must
      // NOT adopt its base past the changed-elsewhere guard below.
      if (storeCopyJson !== undefined && expireSaveParkOnRecognition(savePlaylistIdSnapshot, storeCopyJson)) {
        advanceBaseJson(storeCopyJson, savePlaylistIdSnapshot);
      }
    }
    if (!storeCopy || storeCopyJson === undefined || storeCopyJson !== baseJsonRef.current) {
      toast.error(new Error(storeCopy
        ? 'This playlist was changed elsewhere. Your unsaved edits are kept — compare before saving, or use Undo changes to discard them.'
        : 'This playlist was deleted elsewhere, so these edits were not saved.'), storeCopy ? 'Playlist changed elsewhere' : 'Playlist deleted elsewhere');
      return;
    }
    savingRef.current = true;
    setSaving(true);
    setPlaylistsBusy({ savingDraft: true });
    const savingFor = savePlaylistIdSnapshot;
    const submittedDraft = draft;
    // Name snapshot at save start (round-48): the finally block's
    // discarded-edits toast names THIS submitted draft — a live
    // draftRef.current.name read there could throw (malformed draft)
    // or name a different playlist the user switched to mid-flight.
    const submittedNameSnapshot: string = ((): string => {
      try {
        const n: unknown = submittedDraft?.name;
        return typeof n === 'string' && rustTrim(n) ? rustTrim(n) : 'this playlist';
      } catch { return 'this playlist'; }
    })();
    let succeeded = false;
    try {
      // Trimmed only at SAVE time (the draft keeps raw typed text while
      // editing); the returned playlist carries the trimmed name.
      const returned = await savePlaylist({ ...submittedDraft, name: rustTrim(submittedDraft.name) });
      succeeded = true;
      // Consume the normalized returned playlist: the edit-base token moves
      // to the RETURNED copy, so the post-settle exact-match (draft equals
      // the incoming publish) includes the backend-normalized form instead
      // of warning "changed elsewhere" over our own save; an untouched
      // draft adopts it outright (trimmed name, normalized items).
      // Guarded returned-id read: a malformed save result (null /
      // non-object, a throwing `playlistId` getter) must not throw
      // THIS success path into the catch as a failed save — fall
      // back to the saved playlist's own id for the base token.
      let returnedPlaylistId = savingFor;
      try {
        const returnedId: unknown = (returned as { playlistId?: unknown } | null)?.playlistId;
        if (typeof returnedId === 'string' && rustTrim(returnedId)) returnedPlaylistId = returnedId;
      } catch { returnedPlaylistId = savingFor; }
      // Malformed-result trust gate (round-47, strengthened round-48):
      // the returned copy is consumed below for the base token, the
      // save-park draft/base, and the untouched draft adoption — a
      // null/partial/wrong-id result (mock or foreign savePlaylist)
      // must not poison any of them. Trust requires the same (trimmed)
      // playlist id, a usable (capped) name, a mode-enum value, an
      // integer interval >= 0 in u64 range, and a non-empty items list
      // whose every entry is a valid pick (photo draw, or workshop
      // with a usable id) with at least one mode-allowed item —
      // anything else falls back to the SUBMITTED draft snapshot (the
      // exact payload sent, cloned by value) for base/park/draft.
      const submittedSnapshot: Playlist = (() => {
        try {
          return clonePlaylistDraft({ ...submittedDraft, name: rustTrim(submittedDraft.name) }, submittedDraft);
        } catch {
          try { return clonePlaylistDraft(submittedDraft); } catch { return submittedDraft; }
        }
      })();
      const trustedReturned: Playlist | null = ((): Playlist | null => {
        try {
          if (!returned || typeof returned !== 'object' || Array.isArray(returned)) return null;
          const rec = returned as unknown as Record<string, unknown>;
          const rid: unknown = rec.playlistId;
          const rname: unknown = rec.name;
          const rmode: unknown = rec.mode;
          const rinterval: unknown = rec.intervalSeconds;
          const ritems: unknown = rec.items;
          if (typeof rid !== 'string' || rustTrim(rid) === '' || rustTrim(rid) !== rustTrim(savingFor)) return null;
          if (typeof rname !== 'string' || rustTrim(rname) === '' || [...rustTrim(rname)].length > 128) return null;
          if (rmode !== 'photos_only' && rmode !== 'workshop_only' && rmode !== 'mixed') return null;
          // Integer >= 0 in backend u64 range (BigInt compare: the
          // nearest double below 2^64 rounds to 2^64 itself).
          if (typeof rinterval !== 'number' || !Number.isInteger(rinterval) || rinterval < 0 || BigInt(rinterval) >= (1n << 64n)) return null;
          if (!Array.isArray(ritems) || ritems.length === 0 || ritems.length > 1000) return null;
          let hasModeAllowedItem = false;
          for (const entry of ritems) {
            try {
              if (!entry || typeof entry !== 'object' || Array.isArray(entry)) return null;
              const item = entry as { kind?: unknown; wallpaperId?: unknown };
              if (item.kind === 'photo_api_draw') {
                if (rmode === 'photos_only' || rmode === 'mixed') hasModeAllowedItem = true;
              } else if (item.kind === 'workshop') {
                if (typeof item.wallpaperId !== 'string') return null;
                const wid = rustTrim(item.wallpaperId);
                if (wid === '' || [...wid].length > 512) return null;
                if (rmode === 'workshop_only' || rmode === 'mixed') hasModeAllowedItem = true;
              } else return null;
            } catch { return null; }
          }
          if (!hasModeAllowedItem) return null;
          // A present transition must be a well-formed object with a
          // known (legacy spellings included) type and finite duration.
          const rtransition: unknown = rec.transition;
          if (rtransition !== undefined && rtransition !== null) {
            if (!rtransition || typeof rtransition !== 'object' || Array.isArray(rtransition)) return null;
            const tr = rtransition as { type?: unknown; durationSeconds?: unknown };
            const typeOk = tr.type === 'crossfade' || tr.type === 'smooth_crossfade'
              || tr.type === 'blur_dissolve' || tr.type === 'liquid_glass' || tr.type === 'liquid_glass_morph';
            if (!typeOk || typeof tr.durationSeconds !== 'number' || !Number.isFinite(tr.durationSeconds)) return null;
          }
          return returned as Playlist;
        } catch { return null; }
      })();
      const effectiveReturned: Playlist = trustedReturned ?? submittedSnapshot;
      advanceBaseJson(playlistJson(effectiveReturned), trustedReturned ? returnedPlaylistId : savingFor);
      // Mid-save unmount park (see the unmount effect): it still holds the
      // PRE-save draft, and the setDraft below only reaches this (possibly
      // unmounted) instance's refs — a remount would reseed the submitted
      // draft over the returned copy. ALWAYS write the repaired park at
      // save landing, regardless of instance liveness: if the instance was
      // replaced mid-save, the remounted instance already CONSUMED the
      // pre-save park (so no park exists to repair), and only this
      // module-level write carries the returned copy/base to the next
      // remount. A live instance's later unmount park overwrites it with
      // its (repaired) live draft/base, and a still-mounted instance spends
      // it on first recognition (expireSaveParkOnRecognition), so a
      // lingering clean park can never replay as own-save proof.
      // Draft/stash are taken only when they still belong to the saved
      // playlist (a live instance may have switched playlists mid-flight).
      const existingPark = parkedDraftFor(savingFor);
      {
        const currentForSaving = draftRef.current && trimmedPlaylistIdsEqual(draftRef.current.playlistId, savingFor) ? draftRef.current : null;
        const untouched = !currentForSaving || playlistJson(currentForSaving) === playlistJson(submittedDraft);
        const stashForSaving = editorStashRef.current && trimmedPlaylistIdsEqual(editorStashRef.current.playlistId, savingFor)
          ? clonePlaylistStash(editorStashRef.current)
          : (existingPark?.stash ? clonePlaylistStash(existingPark.stash) : null);
        purgeTrimVariantParksExcept(savingFor);
        parkedPlaylistDrafts.set(savingFor, {
          draft: untouched || !currentForSaving ? clonePlaylistDraft(effectiveReturned) : clonePlaylistDraft(currentForSaving),
          baseJson: playlistJson(effectiveReturned),
          // Save-landing park: stamped with the tick of the base advance
          // to `returned` just above (baseTick) and its own write tick, so
          // freshness (own-save proof / unmount preference) is decidable
          // against later base advances.
          isSavePark: true,
          baseTick: baseSeqRef.current,
          writeTick: nextPlaylistParkTick(),
          incarnationSeq: currentPlaylistIncarnation(savingFor),
          stash: stashForSaving,
        });
      }
      if (playlistJson(draftRef.current) === playlistJson(submittedDraft)) setDraft(sanitizePlaylistDraft(effectiveReturned));
      // Guarded toast name (PlaylistsView save parity): a malformed
      // save result (non-string/blank/throwing `name`) must not throw
      // here and turn a landed save into an error — fall back to the
      // submitted draft's trimmed name, then a nameless success.
      let savedPlaylistName: string | null = null;
      try {
        const returnedName: unknown = (returned as { name?: unknown } | null)?.name;
        if (typeof returnedName === 'string' && rustTrim(returnedName)) savedPlaylistName = rustTrim(returnedName);
      } catch { savedPlaylistName = null; }
      if (!savedPlaylistName) {
        try {
          const submittedName: unknown = (submittedDraft as { name?: unknown } | null)?.name;
          if (typeof submittedName === 'string' && rustTrim(submittedName)) savedPlaylistName = rustTrim(submittedName);
        } catch { savedPlaylistName = null; }
      }
      toast.success(savedPlaylistName ? `Saved “${savedPlaylistName}”` : 'Saved playlist');
    }
    catch (err) { toast.error(err, 'Could not save the playlist'); }
    finally {
      savingRef.current = false;
      setSaving(false);
      setPlaylistsBusy({ savingDraft: false });
      // Apply the deferred reset on success, and on failure too when the
      // pending reset belongs to a DIFFERENT playlist than the one this save
      // was for (the user switched playlists mid-save: the form must show
      // that playlist, not the failed save's stale draft — clearing its
      // reset without applying it would strand the wrong draft under it).
      // Only a same-playlist failure keeps both the draft and the pending
      // reset: recreated playlist objects from a mid-flight publish must not
      // silently discard the edits they were trying (and failing) to save.
      // The pending reset is cleared only together with applying it.
      const pendingFor = pendingResetRef.current;
      // Snapshot captured at settle time (round-52): the last-render
      // string snapshot + ONE playlistRef object read for the JSON/
      // sanitize below — never repeated `playlistRef.current.playlistId`
      // re-reads off the playlist object in this finally.
      const settleSnapshotId = playlistIdSnapshotRef.current;
      const settlePlaylist = playlistRef.current;
      if (pendingFor !== null && trimmedPlaylistIdsEqual(pendingFor, settleSnapshotId)
        && (succeeded || !trimmedPlaylistIdsEqual(pendingFor, savingFor))) {
        // Failed save after a mid-flight switch: applying the reset throws
        // the failed save's edits away, so warn instead of discarding silently.
        if (!succeeded && playlistJson(draftRef.current) !== playlistJson(settlePlaylist)) {
          toast.error(new Error(`Your unsaved edits to “${submittedNameSnapshot}” were discarded because a different playlist is now shown.`), 'Playlist changed');
        }
        pendingResetRef.current = null;
        advanceBaseJson(playlistJson(settlePlaylist), settleSnapshotId);
        if (!trimmedPlaylistIdsEqual(pendingFor, savingFor)) setEditorStashBoth(null);
        setDraft(sanitizePlaylistDraft(settlePlaylist));
      }
    }
  };
  const remove = async () => {
    // Shared with the Playlists view's module busy registry: a save/import/
    // delete in flight there blocks this delete (and this delete registers in
    // the same registry while it runs, so the view's writes wait it out).
    if (savingRef.current || deletingRef.current || isAnyPlaylistsBusy()) return;
    // Load gate at action time (rechecked post-confirm below): deleting
    // from a stale/unloaded list could remove a playlist the backend
    // has already changed/replaced.
    if (!playlistsLoadGateOk()) {
      toast.error(new Error('Your playlists have not loaded yet — try again in a moment.'), 'Playlists not loaded');
      return;
    }
    // Capture identity + selection at remove() ENTRY, before the confirm
    // await: capturing after the await read whatever selection the user
    // had switched to (and back) while the confirm was up, and the
    // own-scrub clause below could then fire for a selection this delete
    // never owned.
    const deletingFor = playlistIdSnapshot;
    // Snapshot of the DELETED playlist as shown at delete time: the
    // failed-delete-after-switch warning below compares the draft against
    // THIS (what would actually be discarded), not against the playlist the
    // user switched TO.
    const deletingSnapshot = playlist;
    // Selection at delete start + close decision captured by identity:
    // the delete scrub clears selectedPlaylistId and UNMOUNTS this panel
    // (mountedRef goes false) before the success path below — gating
    // onClose on mountedRef skipped it and left App's detailsOpen latch
    // set. The parent owns the latch, so close is decided from the
    // captured identity against the LIVE selection regardless of mount:
    // still showing the deleted playlist, or selection cleared by our
    // own scrub with no different selection in its place. The own-scrub
    // clause REQUIRES the start selection to have been this playlist
    // (selectionAtStart.playlistId === deletingFor, cf. DetailsDrawer's
    // captured-wallpaper check): a null selection after a switch AWAY
    // during the flight is not our scrub.
    const selectionAtStart = ((): { playlistId: string | null; wallpaperId: string | null; photo: boolean } => {
      // Guarded capture (round-48, per-field round-49): a throwing
      // getState/selection read must not escape remove() before its
      // try/finally registry arms — an unreadable field reads as null
      // (no own-scrub for that field) instead of voiding the capture.
      let s: ReturnType<typeof useAppStore.getState> | null = null;
      try { s = useAppStore.getState(); } catch { s = null; }
      const field = <T,>(read: () => T, fallback: T): T => { try { return read(); } catch { return fallback; } };
      return {
        playlistId: s ? field(() => s.selectedPlaylistId, null) : null,
        wallpaperId: s ? field(() => s.selectedWallpaperId, null) : null,
        photo: s ? field(() => s.selectedPhotoSource, false) : false,
      };
    })();
    // Open state at delete start, latched against a close during the
    // flight: the success onClose is gated on the drawer STILL being
    // open (selection identity alone would re-close an already-closed
    // drawer and steal focus back to App's opener).
    const drawerOpenAtDeleteStart = active;
    deleteClosedWhileFlightRef.current = !active;
    // Trim-key comparisons (round-47): the captured deleting id and
    // the live/start selections may carry different padding for the
    // same playlist (store rows vs selection ids), so identity here
    // is trimmed-equality — a strict === missed the still-showing /
    // own-scrub cases and stranded App's detailsOpen latch.
    const trimmedIdsEqual = trimmedPlaylistIdsEqual;
    const shouldCloseAfterDelete = (): boolean => {
      if (!drawerOpenAtDeleteStart || !activeRef.current || deleteClosedWhileFlightRef.current) return false;
      // Guarded settle read (round-49, per-field partial snapshot
      // round-50): a throwing getState yields no live snapshot and
      // falls back to the START-captured selection below (the delete
      // started showing this playlist with no other selection in
      // place, so the close is our own scrub's) — never escaping the
      // success path as a FAILED delete. When the state is readable,
      // each field is read in its own guarded leg: one throwing
      // getter yields `undefined` for THAT field only, preserving the
      // readable fields so a mid-flight switch (readable
      // wallpaper/photo) still vetoes the close.
      let live: { playlistId: unknown; wallpaperId: unknown; photo: unknown } | null = null;
      let nowState: ReturnType<typeof useAppStore.getState> | null = null;
      try { nowState = useAppStore.getState(); } catch { nowState = null; }
      if (nowState) {
        const field = (read: () => unknown): unknown => { try { return read(); } catch { return undefined; } };
        live = {
          playlistId: field(() => nowState.selectedPlaylistId),
          wallpaperId: field(() => nowState.selectedWallpaperId),
          photo: field(() => nowState.selectedPhotoSource),
        };
        // Per-field fallback merge (round-50): an unreadable live field
        // falls back to that field's START-captured value, while every
        // readable live field judges live — the per-field form of the
        // whole-snapshot fallback in the `!live` branch below.
        live = {
          playlistId: live.playlistId !== undefined ? live.playlistId : selectionAtStart.playlistId,
          wallpaperId: live.wallpaperId !== undefined ? live.wallpaperId : selectionAtStart.wallpaperId,
          photo: live.photo !== undefined ? live.photo : selectionAtStart.photo,
        };
      }
      if (!live) {
        return trimmedIdsEqual(selectionAtStart.playlistId, deletingFor)
          && !selectionAtStart.wallpaperId && !selectionAtStart.photo;
      }
      const stillShowing = trimmedIdsEqual(live.playlistId, deletingFor)
        && !live.wallpaperId && !live.photo;
      const ownScrub = trimmedIdsEqual(selectionAtStart.playlistId, deletingFor)
        && !live.playlistId && !live.wallpaperId && !live.photo
        && trimmedIdsEqual(live.wallpaperId, selectionAtStart.wallpaperId)
        && live.photo === selectionAtStart.photo;
      return stillShowing || ownScrub;
    };
    // Guarded name snapshot for every delete/undo toast below: a
    // throwing/non-string `name` must not escape the confirm, the
    // success toast (inside the delete try — a throw there read as a
    // failed delete), or the undo refusal. Captured ONCE here.
    const deletingName: string = (() => {
      try {
        const n: unknown = playlist.name;
        return typeof n === 'string' && n !== '' ? n : 'Playlist';
      } catch { return 'Playlist'; }
    })();
    // Dirty-draft detail in the confirmation itself (PlaylistsView
    // parity): a dirty draft open for this playlist is discarded by
    // the delete and is NOT what Undo restores (Undo re-saves the
    // stored copy) — say so before the user confirms.
    const dirtyDraftDetail = dirty
      ? 'You have unsaved edits to this playlist open — deleting it will discard them, and Undo restores the saved version, not your edits.'
      : undefined;
    // Content fingerprint + undo copy captured AT CONFIRM time
    // (round-54, PlaylistsView parity): the sanitized fingerprint of
    // the LIVE store copy (falling back to the render snapshot) lets
    // the post-confirm recheck below abort when the live copy changed
    // while the confirm was up (edited elsewhere, or deleted +
    // recreated under the same id) instead of deleting the wrong
    // incarnation by id alone. The undo copy is a plain snapshot of
    // that same current store copy when present (else the captured
    // render playlist), so Undo never re-saves a stale/per-read-
    // varying render object.
    const fingerprintOfPlaylist = (entry: unknown): string | undefined => {
      try { return safeJsonStringify(sanitizePlaylistDraft(entry)); } catch { return undefined; }
    };
    const liveCopyAtConfirm = findStoredPlaylistById(deletingFor);
    const capturedDeleteFingerprint = fingerprintOfPlaylist(liveCopyAtConfirm ?? deletingSnapshot);
    const undoCopyCaptured: Playlist = clonePlaylistDraft(liveCopyAtConfirm ?? deletingSnapshot, deletingSnapshot);
    if (!(await confirmAction(`Delete the playlist “${deletingName}”?`, 'Delete playlist', dirtyDraftDetail))) return;
    if (savingRef.current || deletingRef.current || isAnyPlaylistsBusy()) return;
    // Post-confirm load-gate recheck: a refresh failing while the confirm
    // was up must stop the stale delete from proceeding.
    if (!playlistsLoadGateOk()) {
      toast.error(new Error('Your playlists have not loaded yet — try again in a moment.'), 'Playlists not loaded');
      return;
    }
    // Post-confirm existence recheck (PlaylistsView parity): the
    // playlist may have been deleted elsewhere while the confirm was
    // up — abort with a toast BEFORE the backend delete instead of
    // erroring on a missing id. playlistStillExistsInStore fails
    // closed (an unreadable list reads as exists), so this only
    // aborts on a provable absence.
    if (!playlistStillExistsInStore(deletingFor)) {
      toast.error(new Error('This playlist was already deleted elsewhere, so it was not deleted again.'), 'Playlist deleted elsewhere');
      return;
    }
    // Content-fingerprint recheck (round-54): the live copy changed
    // under the same id while the confirm was up — abort instead of
    // deleting an incarnation the user never confirmed against. An
    // unprovable fingerprint (undefined capture) keeps the plain
    // existence semantics above.
    if (capturedDeleteFingerprint !== undefined) {
      let liveFingerprint: string | undefined;
      try { liveFingerprint = fingerprintOfPlaylist(findStoredPlaylistById(deletingFor)); } catch { liveFingerprint = undefined; }
      if (liveFingerprint !== capturedDeleteFingerprint) {
        toast.error(new Error('This playlist was changed elsewhere, so it was not deleted.'), 'Playlist changed elsewhere');
        return;
      }
    }
    let deletedOk = false;
    deletingRef.current = true;
    setDeleting(true);
    setPlaylistsBusy({ deletingPlaylist: true });
    // Undo holds the busy registry for the whole save and refuses to
    // overwrite a playlist recreated under the same id since the delete
    // (mirrors the Playlists view).
    const undoDelete = async () => {
      if (isAnyPlaylistsBusy()) throw new Error('Saving, importing or deleting is in progress — undo is not available yet. Try again in a moment.');
      setPlaylistsBusy({ deletingPlaylist: true });
      try {
        // Re-save the CURRENT store copy when present (round-54): a
        // live copy with the SAME content fingerprint as captured at
        // confirm is the very incarnation that was deleted (e.g. the
        // local scrub never landed), so undo re-saves that current
        // copy; a DIFFERENT fingerprint is a recreated playlist undo
        // must not overwrite. Absent a readable copy, fail-closed
        // existence (unreadable list reads as EXISTS) still refuses,
        // and otherwise the plain snapshot captured at confirm is
        // re-saved — never the possibly-stale render object.
        const currentCopy = findStoredPlaylistById(deletingFor);
        if (currentCopy) {
          // Current-or-captured (round-55): the current copy is only
          // re-saved when its fingerprint PROVES it is the deleted
          // incarnation — an unprovable capture (undefined) must not
          // blind-save a possibly-recreated playlist over itself, so
          // it refuses like the fail-closed existence leg below.
          if (capturedDeleteFingerprint === undefined) {
            throw new Error(`“${deletingName}” already exists again, so undo did not overwrite it.`);
          }
          {
            let currentFingerprint: string | undefined;
            try { currentFingerprint = fingerprintOfPlaylist(currentCopy); } catch { currentFingerprint = undefined; }
            if (currentFingerprint !== capturedDeleteFingerprint) {
              throw new Error(`“${deletingName}” already exists again, so undo did not overwrite it.`);
            }
          }
          // Live load gate before the write (PlaylistsView parity): a
          // refresh failing while the Undo toast sat up must stop the
          // stale resurrect from overwriting backend changes (throwing
          // keeps the toast for a retry once the list loads again).
          if (!playlistsLoadGateOk()) {
            throw new Error('Your playlists have not loaded yet — undo is not available yet. Try again in a moment.');
          }
          await savePlaylist(currentCopy);
          return;
        }
        // Fail-closed existence (safeTrimmedPlaylistId): a null/partial/
        // throwing entry or an unreadable list reads as EXISTS, so undo
        // refuses to overwrite a possibly-recreated playlist instead of
        // throwing a TypeError out of rustTrim and losing the Undo.
        if (playlistStillExistsInStore(deletingFor)) {
          throw new Error(`“${deletingName}” already exists again, so undo did not overwrite it.`);
        }
        if (!playlistsLoadGateOk()) {
          throw new Error('Your playlists have not loaded yet — undo is not available yet. Try again in a moment.');
        }
        await savePlaylist(undoCopyCaptured);
      } finally { setPlaylistsBusy({ deletingPlaylist: false }); }
    };
    try {
      await deletePlaylist(playlistIdSnapshot);
      deletedOk = true;
      deleteParkedPlaylistDraftFor(deletingFor);
      onPlaylistDeleted?.(playlistIdSnapshot);
      // Close only if the panel still shows the deleted playlist: switching
      // selection mid-delete must not close the drawer on the new playlist.
      // The mounted check matters when the switch unmounted this panel
      // (playlistRef is then frozen at the deleted id and would pass alone).
      if (shouldCloseAfterDelete()) onClose();
      toast.info(`Deleted “${deletingName}”`, undoDelete);
    } catch (err) {
      // Post-row backend failure ("Playlist deleted, but …" — the row is
      // gone and the store already repaired local state before rethrowing):
      // the playlist WAS deleted, so close and offer Undo like the success
      // path instead of a plain "Could not delete" error.
      // Guarded extraction + fail-closed existence: a throwing message
      // getter / toString, or an unreadable list, must not escape this
      // catch (losing the Undo offer) — unreadable reads as still-exists,
      // so rowGone stays false and the plain error path runs instead.
      let message = '';
      try {
        const rawMessage: unknown = err instanceof Error ? err.message : String(err);
        message = typeof rawMessage === 'string' ? rawMessage : '';
      } catch { message = ''; }
      const rowGone = !playlistStillExistsInStore(deletingFor);
      if (message.startsWith('Playlist deleted, but') && rowGone) {
        deletedOk = true;
        deleteParkedPlaylistDraftFor(deletingFor);
        onPlaylistDeleted?.(playlistIdSnapshot);
        if (shouldCloseAfterDelete()) onClose();
        toast.info(message, undoDelete);
      } else {
        toast.error(err, 'Could not delete');
      }
    }
    finally {
      deletingRef.current = false;
      setDeleting(false);
      setPlaylistsBusy({ deletingPlaylist: false });
      // Apply the deferred reset like save()'s finally: a publish/selection
      // change deferred while deleting must land now (success, or failure
      // after a switch), with the same discarded-edits warning on failure.
      const pendingFor = pendingResetRef.current;
      // A CLEAN draft (identical to the edit base, stash included) on a
      // same-playlist failure also resyncs: apply the deferred reset and
      // move the base to the current playlist instead of stranding a stale
      // draft/base pair that every later save would recheck and reject.
      // A diverged stash is DIRTY even when the draft matches the base:
      // the reset below clears the stash, so a failed same-playlist delete
      // with a deferred publish must not resync over stash-only edits.
      const draftClean = playlistJson(draftRef.current) === baseJsonRef.current
        && !stashDiffersFromDerivedJson(editorStashRef.current, baseJsonRef.current);
      // Snapshot captured at settle time (round-52): the last-render
      // string snapshot + ONE playlistRef object read — never repeated
      // `playlistRef.current.playlistId` re-reads in this finally.
      const settleSnapshotId = playlistIdSnapshotRef.current;
      const settlePlaylist = playlistRef.current;
      if (pendingFor !== null && trimmedPlaylistIdsEqual(pendingFor, settleSnapshotId)
        && (deletedOk || !trimmedPlaylistIdsEqual(pendingFor, deletingFor) || draftClean)) {
        if (!deletedOk && !trimmedPlaylistIdsEqual(pendingFor, deletingFor) && playlistJson(draftRef.current) !== playlistJson(deletingSnapshot)) {
          toast.error(new Error(`Your unsaved edits to “${deletingName}” were discarded because a different playlist is now shown.`), 'Playlist changed');
        }
        pendingResetRef.current = null;
        advanceBaseJson(playlistJson(settlePlaylist), settleSnapshotId);
        if (!trimmedPlaylistIdsEqual(pendingFor, deletingFor) || draftClean) setEditorStashBoth(null);
        setDraft(sanitizePlaylistDraft(settlePlaylist));
      }
    }
  };

  return (
    <div className="source-settings" ref={rootRef}
      onFocusCapture={() => { panelHadFocusRef.current = true; }}
      onBlurCapture={(event) => {
        if (panelDisabledRef.current) return;
        const next = event.relatedTarget as Node | null;
        if (!(next instanceof Node && rootRef.current?.contains(next))) panelHadFocusRef.current = false;
      }}>
      {playingHere && monitorId && (
        <button type="button" ref={nextBtnRef} className="button" disabled={nextPending || saving || deleting || sharedBusy} aria-busy={nextPending}
          onFocus={() => {
            nextHadFocusRef.current = true;
            nextFocusPlaylistIdRef.current = playlistIdSnapshot;
            // Cross-clear sibling had-focus records (round-54, drawer
            // parity): focus landing here supersedes any stale record
            // a sibling control kept from an earlier focus (mouse
            // focus without a blur in WKWebView), so a later settle
            // refocuses THIS control, not a predecessor.
            saveHadFocusRef.current = false;
            undoHadFocusRef.current = false;
            deleteHadFocusRef.current = false;
          }}
          onBlur={(event) => {
            if (nextDisabledRenderRef.current) return;
            // Blur to <body> (relatedTarget null) is focus LOST to the
            // playingHere-flip unmount — keep the record so the flip
            // effect above can refocus; a blur INTO another element is a
            // deliberate move away and clears it. (A scrim close's
            // blur-to-body is cleared by the active gate above instead.)
            if (event.relatedTarget === null) return;
            if (!(event.relatedTarget instanceof Node && event.currentTarget.contains(event.relatedTarget))) {
              nextHadFocusRef.current = false;
              nextFocusPlaylistIdRef.current = null;
              // Transfer the record to the sibling control focus moved
              // to (round-54): a blur into a sibling inside this panel
              // records THAT sibling's had-focus here, so a later
              // disable/flip settle refocuses the control the user
              // actually moved to even when its own onFocus never
              // fired (blur-before-focus ordering / WKWebView mouse
              // focus), instead of the cleared Next record stranding
              // the settle on <body>.
              try {
                const rt = event.relatedTarget;
                if (rt instanceof Node && rootRef.current?.contains(rt)) {
                  if (saveBtnRef.current && (rt === saveBtnRef.current || saveBtnRef.current.contains(rt))) saveHadFocusRef.current = true;
                  else if (deleteBtnRef.current && (rt === deleteBtnRef.current || deleteBtnRef.current.contains(rt))) deleteHadFocusRef.current = true;
                  else if (rootRef.current.querySelector('[data-action="undo"]')?.contains(rt)) undoHadFocusRef.current = true;
                }
              } catch { /* transfer is best-effort: records cleared above stand */ }
            }
          }}
          onClick={() => {
            if (nextPendingRef.current || savingRef.current || deletingRef.current || isAnyPlaylistsBusy()) return;
            // Shared per-monitor claim (see tryBeginPlaybackNext): a Next
            // already in flight from another surface (PlaybackBar, context
            // menu) refuses this click instead of double-advancing.
            // Routing snapshot BEFORE the claim (PlaybackBar parity): the
            // claim is keyed by the DRAWN span-source monitor at claim
            // time, not the clicked carrier — keying the carrier let a
            // Next for the drawn source from another surface (and vice
            // versa) both fire. Clearance below compares only against
            // this captured drawn entry, never recomputes routing
            // mid-flight; the advance itself still targets the carrier.
            const clickedMonitorId = monitorId;
            const stateAtClaim = useAppStore.getState();
            const routingSnap: DrawnRoutingSnapshot = drawnRoutingSnapshotForMonitor(stateAtClaim, clickedMonitorId);
            const claimMonitorId = routingSnap.drawnMonitorId ?? clickedMonitorId;
            const claim = tryBeginPlaybackNext(claimMonitorId);
            if (claim === null) return;
            nextPendingRef.current = true;
            const attempt = ++nextAttemptRef.current;
            const claimInfo: NextClaim = {
              monitorId: clickedMonitorId,
              token: claim,
              itemId: routingSnap.itemId,
              timer: null,
              attempt,
              drawnMonitorId: routingSnap.drawnMonitorId,
              drawsSpan: routingSnap.drawsSpan,
              routingEpoch: routingSnap.routingEpoch,
            };
            // Keyed by monitor: a claim for another monitor started
            // after a switch must not overwrite/orphan this one.
            nextClaimsRef.current.set(claimMonitorId, claimInfo);
            nextClaimRef.current = claimInfo;
            // Failsafe release by CAPTURED monitor + token, whatever
            // claim is current when it fires (a same-monitor newer claim
            // — impossible while held — would token-mismatch safely).
            const capturedMonitorId = claimMonitorId;
            const capturedCarrierId = clickedMonitorId;
            claimInfo.timer = setTimeout(() => releaseNextClaim(claim, capturedMonitorId), 8000);
            // Deferred invocation: a synchronous throw from playbackNext
            // must route into the catch below (toast + refresh loop +
            // release) instead of escaping the click with the claim held.
            void Promise.resolve().then(() => playbackNext(clickedMonitorId))
              .catch(async (e) => {
                // Stale-reject guard (PlaybackBar parity): this claim was
                // released/superseded (failsafe, item change, unmount) —
                // never toast over it. Checked against THIS monitor's
                // held claim, not whichever claim is latest.
                const heldAtStart = nextClaimsRef.current.get(capturedMonitorId);
                if (!heldAtStart || heldAtStart.token !== claim || heldAtStart.attempt !== attempt) return;
                // Conclusive-refresh loop before any error/release
                // decision (PlaybackBar `runNext` mirror): a rejected
                // advance may have LANDED with only its follow-up report
                // failing — toasting + releasing immediately would both
                // false-error and re-enable Next for a second advance
                // (double-advance). Re-read live state until a snapshot
                // lands: landed+missing monitor = disconnect (suppress,
                // release); landed with a moved item identity = the
                // advance worked (warn only, release — the item-change
                // subscription may already have released it); landed
                // with the same identity = a real failure (fall through
                // to the toast + release). Attempts exhausted without
                // landing also fall through to the error.
                for (let refreshAttempt = 0; refreshAttempt < 3; refreshAttempt += 1) {
                  const landed = await refreshLiveLandedForNext(capturedCarrierId);
                  const held = nextClaimsRef.current.get(capturedMonitorId);
                  if (!held || held.token !== claim || held.attempt !== attempt) return;
                  let freshItem: string | null = claimInfo.itemId;
                  let freshMonitorMissing = false;
                  try {
                    const fresh = useAppStore.getState();
                    const freshMonitor = Array.isArray(fresh.monitors)
                      ? fresh.monitors.find((x) => { try { return !!x && x.monitorId === capturedCarrierId; } catch { return false; } })
                      : undefined;
                    if (!freshMonitor) {
                      freshMonitorMissing = true;
                    } else {
                      // Captured-routing identity only (see the
                      // subscription clearance): recomputing drawn
                      // routing here could switch entries mid-flight.
                      freshItem = capturedDrawnItemId(fresh, claimInfo);
                    }
                  } catch { freshMonitorMissing = false; }
                  if (freshMonitorMissing) {
                    if (landed) { releaseNextClaim(claim, capturedMonitorId); return; }
                    continue;
                  }
                  if (freshItem !== claimInfo.itemId) {
                    console.warn('Advanced but the next-item report failed', e);
                    releaseNextClaim(claim, capturedMonitorId);
                    return;
                  }
                  if (landed) break;
                }
                const heldNow = nextClaimsRef.current.get(capturedMonitorId);
                if (!heldNow || heldNow.token !== claim || heldNow.attempt !== attempt) return;
                toast.error(e, 'Could not go to the next one');
                // A conclusively-failed advance will not change the item:
                // release now instead of holding the claim until the
                // failsafe.
                releaseNextClaim(claim, capturedMonitorId);
              });
          }}>
          Next in playlist<SkipForward size={14} />
        </button>
      )}
      <PlaylistEditor value={draft} onChange={setDraft} compact disabled={saving || deleting || sharedBusy}
        stash={editorStash && trimmedPlaylistIdsEqual(editorStash.playlistId, draft.playlistId) ? editorStash : null}
        onStashChange={handleEditorStashChange} />
      <div className="inspector-buttons">
        <button type="button" data-action="save" ref={saveBtnRef} className="button button-primary" disabled={!dirty || saving || deleting || sharedBusy || !playlistIsValid(draft) || !playlistsReadyGate}
          onFocus={() => {
            saveHadFocusRef.current = true;
            // Cross-clear sibling had-focus records (round-54): focus
            // landing here supersedes Next/Undo/Delete records.
            nextHadFocusRef.current = false;
            nextFocusPlaylistIdRef.current = null;
            undoHadFocusRef.current = false;
            deleteHadFocusRef.current = false;
          }}
          onBlur={(event) => {
            if (panelDisabledRef.current) return;
            if (!(event.relatedTarget instanceof Node && event.currentTarget.contains(event.relatedTarget))) saveHadFocusRef.current = false;
          }}
          onClick={() => void save()}>
          {saving ? 'Saving…' : 'Save changes'}
        </button>
        {dirty && <button type="button" data-action="undo" className="button" disabled={saving || deleting || sharedBusy}
          onFocus={() => {
            undoHadFocusRef.current = true;
            // Cross-clear sibling had-focus records (round-54).
            nextHadFocusRef.current = false;
            nextFocusPlaylistIdRef.current = null;
            saveHadFocusRef.current = false;
            deleteHadFocusRef.current = false;
          }}
          onBlur={(event) => {
            if (panelDisabledRef.current) return;
            if (!(event.relatedTarget instanceof Node && event.currentTarget.contains(event.relatedTarget))) undoHadFocusRef.current = false;
          }}
          onClick={(event) => {
            const hadUndoFocus = undoHadFocusRef.current || document.activeElement === event.currentTarget;
            undoHadFocusRef.current = false;
            advanceBaseJson(playlistJson(playlist));
            setEditorStashBoth(null);
            setDraft(sanitizePlaylistDraft(playlist));
            // Undo unmounts itself (no longer dirty): land focus on the
            // editor's name field instead of <body>.
            if (hadUndoFocus) requestAnimationFrame(() => {
              if (document.activeElement === document.body) focusNameInput();
            });
          }}>Undo changes</button>}
      </div>
      <button type="button" className="button" onClick={onMore}>All playlists…</button>
      <div className="inspector-danger">
        <button type="button" className="button button-danger-quiet" ref={deleteBtnRef} disabled={saving || deleting || sharedBusy || !playlistsReadyGate}
          onFocus={() => {
            deleteHadFocusRef.current = true;
            // Cross-clear sibling had-focus records (round-54).
            nextHadFocusRef.current = false;
            nextFocusPlaylistIdRef.current = null;
            saveHadFocusRef.current = false;
            undoHadFocusRef.current = false;
          }}
          onBlur={(event) => {
            if (panelDisabledRef.current) return;
            if (!(event.relatedTarget instanceof Node && event.currentTarget.contains(event.relatedTarget))) deleteHadFocusRef.current = false;
          }}
          onClick={() => void remove()}>
          <Trash2 size={14} /> Delete playlist…
        </button>
      </div>
    </div>
  );
};
