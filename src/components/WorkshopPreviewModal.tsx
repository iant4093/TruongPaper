// src/components/WorkshopPreviewModal.tsx
// Floating Liquid Glass "Workshop Preview & Download" modal driven by
// `steam_inspect_url` + `steam-download://progress` events.
import React, { useEffect, useMemo, useRef, useState, useSyncExternalStore } from 'react';
import { AnimatePresence, motion } from 'framer-motion';
import { MonitorSmartphone, X } from 'lucide-react';
import { isApplicationWallpaperType, isCancelMessage, useAppStore } from '../store/useAppStore';
import { formatBytes, workshopTypeFromTags } from '../lib/format';
import { Badge, Thumb } from './ui';
import { useModalFocus } from '../lib/useModalFocus';
import { toast } from '../store/feedback';
import { ensureApplicationTrusted } from './applicationTrust';
import { clearDownloadCancelling, clearDownloadRetrying, getRetryingDownloadsSnapshot, isDownloadCancelling, isDownloadRetrying, markDownloadCancelling, markDownloadRetrying, subscribeRetryingDownloads, useCancellingDownloads, useRetryingDownloads } from './WallpaperCard';
import { invoke } from '@tauri-apps/api/core';
import type { GuestAvailability, WorkshopDownloadSource } from '../types/ipc';

/** Hosts the backend accepts preview images from (`trusted_image_url` in truongpaper-steam). */
const TRUSTED_PREVIEW_HOSTS = ['steamusercontent.com', 'steamstatic.com', 'akamaihd.net'];

/** Download percent clamped to finite 0..100 (mirrors the SteamWorkshopView
 *  sibling clamp, plus non-finite/garbage -> 0): text, aria-valuenow and
 *  bar width all read through this so a NaN/Infinity/>100 progress event
 *  can never render "NaN%", an out-of-range aria value, or an over-wide bar. */
const clampDownloadPercent = (value: unknown): number => {
  // Guarded Number(): a hostile value (throwing valueOf/toString, a
  // Symbol) must read as 0, never throw through the render.
  try {
    const n = Number(value);
    return Number.isFinite(n) ? Math.max(0, Math.min(100, n)) : 0;
  } catch { return 0; }
};

/** Guarded field read: a throwing getter yields the fallback. */
const safeReadField = <T,>(read: () => T, fallback: T): T => {
  try { return read(); } catch { return fallback; }
};

/** Plain-record SNAPSHOT copy for store collections read during render: a
 *  null / non-object / array shape reads as an empty record, and a live
 *  map is copied key-by-key (each value read once, guarded) into a plain
 *  object — spreads/destructures of the result can never invoke live
 *  getters (a throwing enumerable entry drops only itself) or throw
 *  through an index read. */
const safeRecordOf = (value: unknown): Record<string, unknown> => {
  try {
    if (!value || typeof value !== 'object' || Array.isArray(value)) return {};
    let keys: string[];
    try { keys = Object.keys(value as Record<string, unknown>); } catch { return {}; }
    const out: Record<string, unknown> = {};
    for (const key of keys) {
      try { out[key] = (value as Record<string, unknown>)[key]; } catch { /* drop this entry */ }
    }
    return out;
  } catch { return {}; }
};

/** Selector-safe guest-availability snapshot (mirrors the guestStatus
 *  selector guard): a throwing getState, a null/non-object map, or a
 *  throwing entry read reads as no status / empty record — never a throw
 *  through an effect, cleanup, or setState updater (including the `in`
 *  operator, which throws on a primitive map). */
const guestAvailabilityOf = (state: unknown): Record<string, GuestAvailability> =>
  safeRecordOf(safeReadField(() => (state as { guestAvailability?: unknown } | null | undefined)?.guestAvailability, undefined)) as Record<string, GuestAvailability>;
const guestStatusFromState = (state: unknown, workshopId: string): GuestAvailability | undefined =>
  safeReadField(() => guestAvailabilityOf(state)[workshopId] as GuestAvailability | undefined, undefined);
const currentGuestStatus = (workshopId: string): GuestAvailability | undefined =>
  safeReadField(() => guestStatusFromState(useAppStore.getState(), workshopId), undefined);
/** Guarded live download-state read: a throwing getState, a null/non-object
 *  downloadsById map, a non-object entry, or a throwing state getter reads
 *  as undefined (not downloading) instead of throwing an effect/cleanup. */
const currentDownloadState = (workshopId: string): string | undefined => {
  try {
    const map = safeRecordOf(safeReadField(() => useAppStore.getState().downloadsById, undefined));
    const entry: unknown = safeReadField(() => map[workshopId], undefined);
    if (!entry || typeof entry !== 'object') return undefined;
    const stateRaw: unknown = safeReadField(() => (entry as { state?: unknown }).state, undefined);
    return typeof stateRaw === 'string' ? stateRaw : undefined;
  } catch { return undefined; }
};

/** Guarded inspected-workshop id snapshot for settle-time reads: a throwing
 *  getState, a null/non-object inspected entry, or a throwing/non-string
 *  workshopId getter reads as null (no preview) instead of throwing through
 *  a probe/cancel/start/apply settle. Each settle consults this ONE guarded
 *  snapshot helper rather than re-reading the raw store slot field. */
const inspectedWorkshopIdOf = (state: unknown): string | null => {
  try {
    const inspected: unknown = (state as { inspectedWorkshop?: unknown } | null | undefined)?.inspectedWorkshop;
    if (!inspected || typeof inspected !== 'object') return null;
    const id: unknown = (inspected as { workshopId?: unknown }).workshopId;
    return typeof id === 'string' && id ? id : null;
  } catch { return null; }
};
const currentInspectedWorkshopId = (): string | null =>
  safeReadField(() => inspectedWorkshopIdOf(useAppStore.getState()), null);
const isCurrentInspectedWorkshop = (workshopId: string): boolean =>
  currentInspectedWorkshopId() === workshopId;

/** Guarded error text: the store's errorMessage reads `.message` /
 *  String(err) unguarded, so a hostile error value (throwing getter or
 *  toString) must be contained here before it can escape a catch. */
const safeErrorMessage = (err: unknown): string => {
  try {
    if (err instanceof Error) {
      try {
        const message: unknown = err.message;
        if (typeof message === 'string' && message) return message;
      } catch { /* fall through to String(err) */ }
    }
  } catch { return 'Unknown error'; }
  try {
    const text = String(err);
    return text || 'Unknown error';
  } catch { return 'Unknown error'; }
};
const safeIsCancelMessage = (err: unknown): boolean => {
  try { return isCancelMessage(err); } catch { return false; }
};

/** Guarded activeElement/body reads + focus for the modal's settle
 *  paths: a throwing document read reads as no active element / not
 *  stranded, and a throwing focus() reads as not landed — instead of
 *  escaping requestCancel/startDownload/Apply (before their marks
 *  are set) or a settle effect/rAF frame. */
const safeActiveElement = (): unknown => {
  try { return document.activeElement; } catch { return null; }
};
const safeDocumentBody = (): unknown => {
  try { return document.body; } catch { return null; }
};
const safeFocusIsBody = (): boolean => {
  try {
    const body: unknown = safeDocumentBody();
    return body !== null && body !== undefined && safeActiveElement() === body;
  } catch { return false; }
};
const safeHadFocusOn = (el: unknown): boolean => {
  try { return !!el && safeActiveElement() === el; } catch { return false; }
};
const safeFocusElement = (el: unknown): boolean => {
  try {
    if (!el || typeof (el as { focus?: unknown }).focus !== 'function') return false;
    (el as HTMLElement).focus();
    return true;
  } catch { return false; }
};

/**
 * Linear single-pass BBCode tag strip: removes `[tag]...[/tag]`-style
 * bracket tokens (`[x]` where x is non-empty and contains no `]`), exactly
 * the brackets the old `/\[[^\]]+\]/g` removed. The regex is quadratic on
 * unclosed `[` runs (each `[` rescans to end-of-string looking for `]`);
 * here each `indexOf(']')` scan either consumes through its close (the
 * cursor jumps past it), is empty `[]` (O(1)), or finds no close at all
 * (append the rest and stop) — total work is linear.
 */
const stripBBCodeTags = (text: string): string => {
  if (!text.includes('[')) return text;
  let out = '';
  let i = 0;
  while (i < text.length) {
    if (text[i] !== '[') { out += text[i]; i += 1; continue; }
    const close = text.indexOf(']', i + 1);
    if (close === -1) { out += text.slice(i); break; }
    if (close === i + 1) { out += '['; i += 1; continue; }
    i = close + 1;
  }
  return out;
};

/**
 * A Workshop preview is a remote image. Mirror the backend rule exactly: https only, no
 * credentials, and a trusted Steam CDN host (or a subdomain of one). Anything else —
 * http, blob:, data: (including SVG), local paths, look-alike hosts — becomes the
 * neutral placeholder instead.
 */
export function safeWorkshopPreviewUrl(url: string | null | undefined): string | undefined {
  // Typeof-guarded before trim: a non-string runtime value (number/object
  // from a foreign payload) has no `.trim` and must read as no preview.
  if (typeof url !== 'string' || !url) return undefined;
  const trimmed = url.trim();
  try {
    const parsed = new URL(trimmed);
    const host = parsed.hostname.toLowerCase();
    const trusted = TRUSTED_PREVIEW_HOSTS.some((domain) => host === domain || host.endsWith(`.${domain}`));
    return parsed.protocol === 'https:' && trusted && parsed.username === '' && parsed.password === '' ? trimmed : undefined;
  } catch {
    return undefined;
  }
}

/**
 * Downloads started from this modal, keyed by workshop id. Module-level
 * (not a per-instance ref): the modal is remounted by its boundary key when
 * the preview changes, and a per-instance map would forget a still-starting
 * download across that remount — re-enabling the buttons and allowing a
 * duplicate download of the same item. Held as an external store (immutable
 * snapshots swapped on every write, subscribers notified) so a deletion by
 * a since-unmounted instance rerenders the live one: a plain module Map
 * mutated in place never re-renders, and a remounted local `starting` seed
 * would then stick at "Starting download…" forever.
 */
let startingSnapshot: ReadonlyMap<string, WorkshopDownloadSource> = new Map();
const startingListeners = new Set<() => void>();
const notifyStarting = () => { startingListeners.forEach((listener) => listener()); };
const subscribeStarting = (listener: () => void): (() => void) => {
  startingListeners.add(listener);
  return () => { startingListeners.delete(listener); };
};
const getStartingSnapshot = (): ReadonlyMap<string, WorkshopDownloadSource> => startingSnapshot;
const setStartingEntry = (workshopId: string, source: WorkshopDownloadSource | null): void => {
  if (source === null) {
    if (!startingSnapshot.has(workshopId)) return;
    const next = new Map(startingSnapshot);
    next.delete(workshopId);
    startingSnapshot = next;
  } else {
    if (startingSnapshot.get(workshopId) === source) return;
    const next = new Map(startingSnapshot);
    next.set(workshopId, source);
    startingSnapshot = next;
  }
  notifyStarting();
};
const useStartingById = (): ReadonlyMap<string, WorkshopDownloadSource> =>
  useSyncExternalStore(subscribeStarting, getStartingSnapshot, getStartingSnapshot);

/**
 * Download errors and Cancelling marks, keyed by workshop id in module
 * external stores for the same remount reason as `startingById` above: a
 * download starter captured from a since-unmounted instance must write its
 * error (and its Cancelling… clear) where the remounted instance can see
 * it, instead of through that dead instance's useState setters. Writes are
 * keyed, so a settle for one workshop can never clear or overwrite another
 * preview's state.
 */
let downloadErrorSnapshot: ReadonlyMap<string, string> = new Map();
const downloadErrorListeners = new Set<() => void>();
const notifyDownloadErrors = () => { downloadErrorListeners.forEach((l) => l()); };
const subscribeDownloadErrors = (listener: () => void): (() => void) => {
  downloadErrorListeners.add(listener);
  return () => { downloadErrorListeners.delete(listener); };
};
const getDownloadErrorSnapshot = (): ReadonlyMap<string, string> => downloadErrorSnapshot;
const setDownloadErrorEntry = (workshopId: string, message: string | null): void => {
  if (message === null) {
    if (!downloadErrorSnapshot.has(workshopId)) return;
    const next = new Map(downloadErrorSnapshot);
    next.delete(workshopId);
    downloadErrorSnapshot = next;
  } else {
    if (downloadErrorSnapshot.get(workshopId) === message) return;
    const next = new Map(downloadErrorSnapshot);
    next.set(workshopId, message);
    downloadErrorSnapshot = next;
  }
  notifyDownloadErrors();
};
const useDownloadErrorsById = (): ReadonlyMap<string, string> =>
  useSyncExternalStore(subscribeDownloadErrors, getDownloadErrorSnapshot, getDownloadErrorSnapshot);

let cancellingSnapshot: ReadonlySet<string> = new Set();
const cancellingListeners = new Set<() => void>();
const notifyCancelling = () => { cancellingListeners.forEach((l) => l()); };
const subscribeCancelling = (listener: () => void): (() => void) => {
  cancellingListeners.add(listener);
  return () => { cancellingListeners.delete(listener); };
};
const getCancellingSnapshot = (): ReadonlySet<string> => cancellingSnapshot;
const setCancellingEntry = (workshopId: string, cancelling: boolean): void => {
  if (cancelling === cancellingSnapshot.has(workshopId)) return;
  const next = new Set(cancellingSnapshot);
  if (cancelling) next.add(workshopId); else next.delete(workshopId);
  cancellingSnapshot = next;
  notifyCancelling();
};
const useCancellingById = (): ReadonlySet<string> =>
  useSyncExternalStore(subscribeCancelling, getCancellingSnapshot, getCancellingSnapshot);

/** Workshop ids whose cancel RPC acked FOUND while that id's download was
 *  still in its STARTING flight (recorded in `requestCancel`'s found
 *  settle). The downloading→finished transition subscriber below cannot
 *  clear such a mark when the download never entered `downloading` (the
 *  cancel landed during start, so there is no prev-map transition to
 *  derive) — both that subscriber and `startDownload`'s finally consult
 *  this set to clear the mark anyway. Entries are dropped whenever the
 *  mark itself is cleared by a not-found/rejection settle or a new start,
 *  so a stale ack can never clear a newer cancel's mark. */
const cancelAckedFoundDuringStarting = new Set<string>();

/** Applying marks, keyed by workshop id in a module store (same remount
 *  reason as cancelling): a remounted modal must keep showing Applying…
 *  for a still-running apply instead of resetting to an enabled button. */
let applyingSnapshot: ReadonlySet<string> = new Set();
const applyingListeners = new Set<() => void>();
const notifyApplying = () => { applyingListeners.forEach((l) => l()); };
const subscribeApplying = (listener: () => void): (() => void) => {
  applyingListeners.add(listener);
  return () => { applyingListeners.delete(listener); };
};
const getApplyingSnapshot = (): ReadonlySet<string> => applyingSnapshot;
const setApplyingEntry = (workshopId: string, applying: boolean): void => {
  if (applying === applyingSnapshot.has(workshopId)) return;
  const next = new Set(applyingSnapshot);
  if (applying) next.add(workshopId); else next.delete(workshopId);
  applyingSnapshot = next;
  notifyApplying();
};
const useApplyingById = (): ReadonlySet<string> =>
  useSyncExternalStore(subscribeApplying, getApplyingSnapshot, getApplyingSnapshot);
/** Whether a preview Apply flight for this workshop id is currently in
 *  flight (shared check for other surfaces, e.g. the details drawer's
 *  Remove race guard): guarded read of the module applying set. */
export const isWorkshopPreviewApplyInFlight = (workshopId: string): boolean => {
  try { return !!workshopId && applyingSnapshot.has(workshopId); } catch { return false; }
};

/** Stale guest-availability statuses retained while a recheck runs, keyed by
 *  workshop id in a module store so they survive the boundary remount on
 *  close/reopen (a per-instance useState reset would lose the retained
 *  status and the superseded probe's displayed update). */
let staleGuestSnapshot: ReadonlyMap<string, GuestAvailability> = new Map();
const staleGuestListeners = new Set<() => void>();
const notifyStaleGuest = () => { staleGuestListeners.forEach((l) => l()); };
const subscribeStaleGuest = (listener: () => void): (() => void) => {
  staleGuestListeners.add(listener);
  return () => { staleGuestListeners.delete(listener); };
};
const getStaleGuestSnapshot = (): ReadonlyMap<string, GuestAvailability> => staleGuestSnapshot;
const setStaleGuestEntry = (workshopId: string, status: GuestAvailability | null): void => {
  if (status === null) {
    if (!staleGuestSnapshot.has(workshopId)) return;
    const next = new Map(staleGuestSnapshot);
    next.delete(workshopId);
    staleGuestSnapshot = next;
  } else {
    if (staleGuestSnapshot.get(workshopId) === status) return;
    const next = new Map(staleGuestSnapshot);
    next.set(workshopId, status);
    staleGuestSnapshot = next;
  }
  notifyStaleGuest();
};
const useStaleGuestById = (): ReadonlyMap<string, GuestAvailability> =>
  useSyncExternalStore(subscribeStaleGuest, getStaleGuestSnapshot, getStaleGuestSnapshot);
/** Guest probes currently in flight per workshop id: a retained stale entry
 *  survives a remount only while its probe is still running; once every
 *  probe settled, unmount/episode-end clears it (the store entry, published
 *  by a settled current probe, recaptures it on a genuine reopen). */
const probeInFlightCounts = new Map<string, number>();
/** Latest probe per workshop id + whether it has settled. The settled flag
 *  (not the in-flight count) gates superseded probes' stale-display writes:
 *  a superseded answer may update the displayed stale only while the
 *  LATEST probe is still unsettled — once the latest settled (published,
 *  or failure-restored its retained stale), a late superseded answer must
 *  never overwrite that verdict, even in the window before the latest
 *  probe's finally decrements the in-flight count. */
const latestProbeByWorkshop = new Map<string, { token: number; settled: boolean }>();
/** Last download source this modal started per workshop id (module-level):
 *  a pre-progress external retry (e.g. from the Library card) carries no
 *  source in the retrying registry or the progress entry, so label it by
 *  the source its previous attempt actually used instead of assuming Steam. */
const lastStartSourceByWorkshop = new Map<string, WorkshopDownloadSource>();
/** Sources recorded from EXTERNAL download calls (through the tracking
 *  wrapper, not this modal's own starts), keyed by workshop id. Kept
 *  separate from `lastStartSourceByWorkshop`: a FAILED modal start also
 *  lands there, and consulting it for an external attempt's settle
 *  refocus locked that refocus to the dead attempt's button. The wrapper
 *  records here only when the call is not this modal's own in-flight
 *  start (see `modalOwnedStartId`, set by startDownload around its
 *  download call) — an external source-less retry still resolves its
 *  replayed source through `lastStartSourceByWorkshop` first, so it is
 *  recorded here with the source it actually replays. */
const externalStartSourceByWorkshop = new Map<string, WorkshopDownloadSource>();
let modalOwnedStartId: string | null = null;

/**
 * The actual last-source record for a workshop id. The store's own
 * `downloadSources` map is module-private to useAppStore (not in state,
 * no exported getter), so a state read of it is always empty and every
 * external attempt fell through to the hardcoded Steam refocus. The
 * record that IS reachable: this module's `externalStartSourceByWorkshop`,
 * fed by the tracking wrapper below for external store download calls
 * (which resolves explicit sources and source-less retries from the
 * previous recorded source — exactly the store's own chosen-source
 * semantics for its private map; this modal's own starts are excluded
 * so a failed modal start cannot pose as an external attempt). A store
 * state record, if the store ever exposes one, still wins when present.
 */
const storeDownloadSourceFor = (workshopId: string, rawSources?: unknown): WorkshopDownloadSource | null => {
  let sources = rawSources;
  if (sources === undefined) {
    try { sources = (useAppStore.getState() as unknown as { downloadSources?: unknown }).downloadSources; } catch { sources = undefined; }
  }
  try {
    let value: unknown;
    if (sources instanceof Map) value = sources.get(workshopId);
    else if (sources && typeof sources === 'object') value = (sources as Record<string, unknown>)[workshopId];
    if (value === 'ggnetwork' || value === 'steam') return value;
  } catch { /* fall through to the local record */ }
  try {
    const local = externalStartSourceByWorkshop.get(workshopId);
    return local === 'ggnetwork' || local === 'steam' ? local : null;
  } catch { return null; }
};
const recordDownloadActionSource = (urlOrId: string, source: WorkshopDownloadSource | null): void => {
  if (!source || typeof urlOrId !== 'string' || !urlOrId) return;
  const idParam = urlOrId.match(/[?&#]id=([^&#]*)/)?.[1];
  lastStartSourceByWorkshop.set(urlOrId, source);
  if (idParam) lastStartSourceByWorkshop.set(idParam, source);
  try {
    const inspected = useAppStore.getState().inspectedWorkshop;
    if (inspected && (urlOrId === inspected.workshopId || idParam === inspected.workshopId)) {
      lastStartSourceByWorkshop.set(inspected.workshopId, source);
    }
  } catch { /* inspected mirror is best-effort */ }
};
const downloadWorkshopTrackingMark = Symbol('workshop-download-source-tracked');
const ensureDownloadSourceTracking = (): void => {
  try {
    const current = useAppStore.getState().downloadWorkshopItem;
    if (!current || (current as unknown as Record<symbol, unknown>)[downloadWorkshopTrackingMark]) return;
    const wrapped = async (urlOrId: string, source?: WorkshopDownloadSource): Promise<void> => {
      // typeof guard: a non-string urlOrId has no `.match` — skip all
      // tracking/lookup (which keys by string id) and delegate verbatim,
      // preserving the caller's arity.
      if (typeof urlOrId !== 'string') {
        if (source === undefined) await current(urlOrId);
        else await current(urlOrId, source);
        return;
      }
      const idParam = urlOrId.match(/[?&#]id=([^&#]*)/)?.[1];
      const lookupId = idParam ?? urlOrId;
      const resolved = source
        ?? storeDownloadSourceFor(lookupId)
        ?? storeDownloadSourceFor(urlOrId)
        ?? lastStartSourceByWorkshop.get(lookupId)
        ?? lastStartSourceByWorkshop.get(urlOrId)
        ?? null;
      recordDownloadActionSource(urlOrId, resolved);
      // External-call record for the settle refocus chain: skip this
      // modal's own in-flight start (its source is already in
      // lastStartSourceByWorkshop / the focus origin).
      if (resolved && modalOwnedStartId !== lookupId && modalOwnedStartId !== urlOrId) {
        externalStartSourceByWorkshop.set(lookupId, resolved);
        externalStartSourceByWorkshop.set(urlOrId, resolved);
      }
      // Preserve the caller's arity (a source-less retry must stay a
      // one-argument call, exactly as the store action was invoked).
      if (source === undefined) await current(urlOrId);
      else await current(urlOrId, source);
    };
    (wrapped as unknown as Record<symbol, unknown>)[downloadWorkshopTrackingMark] = true;
    useAppStore.setState({ downloadWorkshopItem: wrapped });
  } catch { /* tracking is best-effort: downloads still delegate unwrapped */ }
};
try { ensureDownloadSourceTracking(); } catch { /* store unavailable at import: mount re-checks */ }
// Re-wrap IMMEDIATELY whenever the store's download action is replaced
// (a mock/test double, a recreated store action): the import-time wrap
// above only covers the function current at import, and the modal-mount
// re-check is too late — a Library-card start through the replacement
// happens BEFORE any preview mounts, so without this it was never
// recorded and the modal mislabelled the external GG attempt as Steam.
// Unconditional at module import time, and kept wrapped thereafter.
try {
  useAppStore.subscribe((state, prevState) => {
    if (state.downloadWorkshopItem !== prevState.downloadWorkshopItem) ensureDownloadSourceTracking();
  });
} catch { /* store subscribe unavailable: import-time wrap + mount re-check stand */ }

/** Cancelling marks clear on a downloading→finished transition derived from
 *  the app store itself (module subscriber), not from a per-instance
 *  prev-progress ref seeded at mount: a remount that seeds "finished"
 *  would never observe the transition and would strand the mark. */
try {
  useAppStore.subscribe((state, prevState) => {
    // Inner guard + null-map/entry guards (mirrors WallpaperCard's module
    // subscriber twin): a null downloadsById map (current or previous) or
    // a throwing foreign shape must never throw out of the subscription
    // into the store's setState — `Object.keys(null)` / `cur[id]` on a
    // null map read as "no entries" / "not downloading" instead.
    try {
      const prev = prevState?.downloadsById as Record<string, { state?: unknown } | undefined> | null | undefined;
      const cur = state?.downloadsById as Record<string, { state?: unknown } | undefined> | null | undefined;
      if (prev === cur) return;
      for (const id of Object.keys(prev ?? {})) {
        if (prev?.[id]?.state === 'downloading' && cur?.[id]?.state !== 'downloading') setCancellingEntry(id, false);
      }
      // Acked-found-during-starting marks clear even WITHOUT a
      // downloading→finished prev-map transition: once the current state
      // is no longer 'downloading' (finished, gone, or never entered it),
      // the acked cancel has nothing left to wait for. The acked record
      // itself is KEPT here — `startDownload`'s finally consults it to
      // clear the SHARED mark too — and only clears eagerly when this
      // start is no longer in flight or the entry landed finished.
      for (const id of [...cancelAckedFoundDuringStarting]) {
        let curState: unknown;
        let hasEntry = false;
        try {
          hasEntry = !!cur && typeof cur === 'object' && Object.hasOwn(cur, id);
          curState = cur?.[id]?.state;
        } catch { hasEntry = false; curState = undefined; }
        if (curState === 'downloading') continue;
        let stillStarting = false;
        try { stillStarting = startingSnapshot.has(id); } catch { stillStarting = false; }
        if (stillStarting && !hasEntry) continue;
        setCancellingEntry(id, false);
      }
      // A stale download error is invalidated once that workshop is
      // downloading again (or completed): clear it where the remounted
      // modal derives it, instead of letting it outrank fresher progress.
      for (const id of Object.keys(cur ?? {})) {
        if (cur?.[id]?.state === 'downloading' || cur?.[id]?.state === 'completed') setDownloadErrorEntry(id, null);
      }
    } catch { /* foreign store shape: per-instance clearing still applies below */ }
  });
} catch { /* store subscribe unavailable: per-instance clearing still applies below */ }

/**
 * Zombie clearing for EXTERNAL retries (a Library-card retry whose progress
 * has not landed yet): the retrying-registry subscription is the only signal
 * a pre-progress Library attempt emits. On a new attempt start the stale
 * MODULE download error is dropped here, so the modal cannot resurrect the
 * previous attempt's zombie error after a pre-progress external retry
 * failure. The STORE progress entry is deliberately NOT cleared on start or
 * settle: the retry invoke settles immediately while progress streams in
 * afterwards, and the failed card must survive until new progress reports
 * (see SteamWorkshopView's retry) — deleting its error+state here would
 * drop the card mid-retry. Modal starts additionally clear their own store
 * progress error in startDownload.
 */
try {
  let prevRetryingIds: ReadonlySet<string> = new Set();
  subscribeRetryingDownloads(() => {
    const current = getRetryingDownloadsSnapshot();
    for (const id of current) {
      if (prevRetryingIds.has(id)) continue;
      setDownloadErrorEntry(id, null);
    }
    prevRetryingIds = current;
  });
} catch { /* retrying registry unavailable: per-instance clearing applies */ }

/**
 * Per-attempt tokens (apply / cancel / guest probe) in a module-level
 * registry keyed by workshopId + episode, so they survive this component
 * remounting (boundary key) mid-attempt: per-instance refs restart at 0 on
 * remount, letting a superseded attempt from the dead instance collide
 * with — and toast/close over — the live instance's attempt. An episode
 * bump (preview change or unmount) invalidates every token minted under
 * the previous episode.
 */
type AttemptKind = 'apply' | 'cancel' | 'probe' | 'start';
let previewEpisode = 0;
const attemptRegistry = new Map<string, Record<AttemptKind, number>>();
const attemptsFor = (workshopId: string): Record<AttemptKind, number> => {
  const key = `${workshopId}#${previewEpisode}`;
  let entry = attemptRegistry.get(key);
  if (!entry) { entry = { apply: 0, cancel: 0, probe: 0, start: 0 }; attemptRegistry.set(key, entry); }
  return entry;
};
// Tokens are globally monotonic per kind (never reset with the episode):
// a token minted in a previous episode must never equal the first token
// minted in the next, or a late settle from the old episode would pass
// the new episode's currency check.
const globalAttemptCounters: Record<AttemptKind, number> = { apply: 0, cancel: 0, probe: 0, start: 0 };
const nextAttemptToken = (workshopId: string, kind: AttemptKind): number => {
  const entry = attemptsFor(workshopId);
  globalAttemptCounters[kind] += 1;
  entry[kind] = globalAttemptCounters[kind];
  return entry[kind];
};
const isCurrentAttempt = (workshopId: string, kind: AttemptKind, token: number): boolean =>
  attemptsFor(workshopId)[kind] === token;
const invalidateAttempts = (): void => {
  previewEpisode += 1;
  attemptRegistry.clear();
};

export const WorkshopPreviewModal: React.FC<{ onExitComplete?: () => void }> = ({ onExitComplete }) => {
  const preview = useAppStore((s) => s.inspectedWorkshop);
  // Single guarded workshopId snapshot at the TOP: preview.workshopId is
  // read exactly once here into a plain string|null, and EVERY derivation,
  // effect, handler and render below keys off this snapshot — never a raw
  // re-read of preview.workshopId (a throwing/changing getter can neither
  // throw render nor pair one line's id with another's).
  const guardedPreviewId: string | null = (() => {
    try {
      const raw: unknown = preview?.workshopId;
      return typeof raw === 'string' && raw ? raw : null;
    } catch { return null; }
  })();
  const authModalOpen = useAppStore((s) => s.authModalOpen);
  const downloadsById = useAppStore((s) => s.downloadsById);
  const wallpapers = useAppStore((s) => s.wallpapers);
  const monitors = useAppStore((s) => s.monitors);
  const selectedMonitorId = useAppStore((s) => s.selectedMonitorId);
  const closeWorkshopPreview = useAppStore((s) => s.closeWorkshopPreview);
  const applyMonitorSource = useAppStore((s) => s.applyMonitorSource);
  const selectWallpaper = useAppStore((s) => s.selectWallpaper);
  // Collection-guarded selector: a null/non-object guestAvailability map
  // (or a throwing entry read) reads as no status, never a selector throw.
  const guestStatus = useAppStore((s) => {
    try {
      // The top snapshot id (never a raw preview.workshopId re-read).
      const workshopId = guardedPreviewId;
      if (!workshopId) return undefined;
      const availability: unknown = s.guestAvailability;
      if (!availability || typeof availability !== 'object') return undefined;
      return (availability as Record<string, unknown>)[workshopId] as GuestAvailability | undefined;
    } catch { return undefined; }
  });

  const download = useAppStore((s) => s.downloadWorkshopItem);
  // Re-wrap a replaced download action so external starts stay tracked
  // (see ensureDownloadSourceTracking above); a no-op once wrapped.
  useEffect(() => { ensureDownloadSourceTracking(); }, [download]);
  // The store's last-source record, when exposed in state (see
  // storeDownloadSourceFor): consulted for external attempts below.
  const storeDownloadSources = useAppStore((s) => (s as unknown as { downloadSources?: unknown }).downloadSources);
  const cancelDownload = useAppStore((s) => s.cancelWorkshopDownload);
  const openAuth = useAppStore((s) => s.openSteamAuthModal);
  // Starting state is fully derived from the module external store above
  // (no local seed): a deletion by a dead instance rerenders this one, and
  // an absent map entry can never leave a stale local "starting" behind.
  const startingById = useStartingById();
  // Download error / Cancelling live in the module stores above for the
  // same reason: a starter from a dead instance writes there, and this
  // (possibly remounted) instance derives what it shows from them.
  const cancellingById = useCancellingById();
  const downloadErrorsById = useDownloadErrorsById();
  // Shared WallpaperCard cancelling registry: a cancel begun from the
  // Library/Workshop cards (this modal's local registry never saw it)
  // must also show here, and vice versa (requestCancel marks both).
  const sharedCancelling = useCancellingDownloads();
  const cancelling = guardedPreviewId ? cancellingById.has(guardedPreviewId) || sharedCancelling.has(guardedPreviewId) : false;
  const downloadError = (() => {
    try {
      const raw: unknown = guardedPreviewId ? downloadErrorsById.get(guardedPreviewId) : undefined;
      return typeof raw === 'string' && raw ? raw : null;
    } catch { return null; }
  })();
  const applyingById = useApplyingById();
  const applying = guardedPreviewId ? applyingById.has(guardedPreviewId) : false;
  const cancelHadFocusRef = useRef(false);
  // Focus records for the starting→downloading transition: the Download
  // button that started the flight, and the downloading-state Cancel button.
  const downloadHadFocusRef = useRef(false);
  const downloadCancelBtnRef = useRef<HTMLButtonElement>(null);
  // The button (and attempt token) that started the current download, for
  // sequencing settle refocuses: the progress-transition refocus and
  // startDownload's origin-preference refocus race (whichever rAF lands
  // last wins), and the generic progress fallback used to land on the
  // GGNetwork primary after a Steam-started download failed post-progress.
  // The progress transitions now reuse this origin + token guard, and a
  // shared sequence number makes the latest scheduled settle win.
  const downloadFocusOriginRef = useRef<{ workshopId: string; token: number; el: HTMLElement | null; source: WorkshopDownloadSource } | null>(null);
  // Workshop whose downloading→finished handoff landed on the Download
  // buttons before the library landing (installed) swaps them for Apply
  // Now: the landing effect below consumes this and moves focus there.
  const downloadFinishedAwaitingInstallRef = useRef<string | null>(null);
  const settleRefocusSeqRef = useRef(0);
  const prevEpisodeIdRef = useRef<string | undefined>(guardedPreviewId ?? undefined);
  const previewIdRef = useRef<string | undefined>(guardedPreviewId ?? undefined);
  // Keep the LAST OPEN id until exit-complete unmount: assigning the
  // closed preview's undefined here made the unmount cleanup below skip
  // its stale-status publish (keyed by this ref), losing the guest badge
  // until the next probe.
  if (guardedPreviewId) previewIdRef.current = guardedPreviewId;
  // Episode change (preview opened/switched/closed) invalidates every
  // in-flight attempt token from the previous episode; unmount does too.
  // Close/reopen must not reset the starting download (still pre-progress,
  // no store entry yet) — that state lives in the module store above, not
  // in this reset. Settled error/Cancelling entries are cleared for the
  // PREVIOUS episode id (a fresh mount preserves entries whose download is
  // still in flight, so a remounted instance sees its Cancelling mark and
  // any error its starter writes after the remount).
  React.useEffect(() => {
    invalidateAttempts();
    // A stale focus origin from the previous episode must not veto (or
    // supply) later external download handoffs in this one.
    downloadFocusOriginRef.current = null;
    downloadFinishedAwaitingInstallRef.current = null;
    // ALL remaining focus/progress records from the previous episode
    // reset too: had-focus booleans, the captured Cancel button, the
    // backdrop-press origin, any scheduled settle refocus (sequence
    // bump), and the progress-transition baseline — a record minted
    // under the old preview must never supply/veto a handoff (or
    // steal focus) in the new one.
    cancelHadFocusRef.current = false;
    downloadHadFocusRef.current = false;
    downloadCancelBtnRef.current = null;
    settleRefocusSeqRef.current += 1;
    backdropPressRef.current = null;
    prevProgressStateRef.current = undefined;
    const pid = guardedPreviewId ?? undefined;
    const prevPid = prevEpisodeIdRef.current;
    prevEpisodeIdRef.current = pid;
    if (prevPid && prevPid !== pid) {
      const prevInFlight = startingSnapshot.has(prevPid)
        || isDownloadRetrying(prevPid)
        || currentDownloadState(prevPid) === 'downloading';
      if (!prevInFlight) {
        setDownloadErrorEntry(prevPid, null);
        setCancellingEntry(prevPid, false);
      }
    }
  }, [guardedPreviewId]);
  useEffect(() => () => {
    invalidateAttempts();
    downloadFocusOriginRef.current = null;
    downloadFinishedAwaitingInstallRef.current = null;
    const pid = previewIdRef.current;
    if (pid && !startingSnapshot.has(pid) && !isDownloadRetrying(pid) && currentDownloadState(pid) !== 'downloading') {
      setDownloadErrorEntry(pid, null);
      setCancellingEntry(pid, false);
    }
    // Preserve a settled probe result across unmount: a failed probe drops
    // the cached store entry at probe start and restores only the retained
    // stale status here, so clearing that stale on unmount would forget a
    // known "unavailable" — on reopen the GGNetwork button would re-enable
    // once the recheck fails again. Publish the stale result into the store
    // (and clear the stale copy) when the store has no entry, so a remount
    // recaptures it there; a store entry already holding the result wins.
    if (pid && !probeInFlightCounts.has(pid)) {
      const stale = staleGuestSnapshot.get(pid);
      if (stale !== undefined && currentGuestStatus(pid) === undefined) {
        useAppStore.setState((state) => ({ guestAvailability: { ...guestAvailabilityOf(state), [pid]: stale } }));
      }
      setStaleGuestEntry(pid, null);
    }
  }, []);
  // Keep the stale guest status on screen (and the GG download disabled) while a
  // recheck is in flight: deleting the cached entry alone re-enabled the button
  // before the probe answered. The entry is still dropped in the store so the loader
  // actually re-probes; locally we keep showing the stale value until it resolves.
  // Keyed by workshop id: a stale status retained for one preview must never
  // show on a different preview, and is reset when the id changes.
  const staleGuestById = useStaleGuestById();
  const [guestRefreshing, setGuestRefreshing] = useState(false);
  // Per-probe token (module registry, workshopId+episode): a workshop-id
  // guard alone cannot tell two probes of the SAME item (close/reopen)
  // apart — the first probe settling must not clear the second probe's
  // refreshing state. Only the current token may apply.
  React.useEffect(() => {
    if (!preview || !guardedPreviewId) return;
    const workshopId = guardedPreviewId;
    const probeToken = nextAttemptToken(workshopId, 'probe');
    latestProbeByWorkshop.set(workshopId, { token: probeToken, settled: false });
    const captured = currentGuestStatus(workshopId);
    // The stale status this probe retains on screen while it runs (also the
    // restore point if this probe fails after a superseded probe updated
    // the displayed stale in the meantime).
    const retainedStatus = captured ?? staleGuestSnapshot.get(workshopId);
    const retainedStale = retainedStatus !== undefined ? { workshopId, status: retainedStatus } : null;
    // Don't overwrite a retained stale status with undefined (close/reopen
    // recapture after the store entry was dropped for reprobing).
    if (captured !== undefined) setStaleGuestEntry(workshopId, captured);
    probeInFlightCounts.set(workshopId, (probeInFlightCounts.get(workshopId) ?? 0) + 1);
    setGuestRefreshing(true);
    // A cached "unavailable" is never rechecked by the store loader, so drop the cached
    // entry first: reopening this preview rechecks GGNetwork availability fresh.
    useAppStore.setState((state) => {
      // Selector-safe snapshot + hasOwn (never `in` on a possibly
      // null/primitive map, which throws): only an OWN cached entry is
      // dropped for the re-probe.
      const availability = guestAvailabilityOf(state);
      let hasCached = false;
      try { hasCached = Object.hasOwn(availability, workshopId); } catch { hasCached = false; }
      if (!hasCached) return state;
      const { [workshopId]: _cached, ...rest } = availability;
      return { guestAvailability: rest as Record<string, GuestAvailability> };
    });
    // Probe through a token-guarded write instead of the store loader: the
    // store merges whatever its invoke resolves, whenever it resolves, so
    // two overlapping probes of the same item (close/reopen) could land out
    // of order and the older answer would win. Here only the latest probe
    // (token still current, same preview still open) may publish its result
    // into the store; a superseded probe's answer is dropped before it can
    // overwrite the newer probe's.
    void (async () => {
      try {
        const result = await invoke<Record<string, GuestAvailability>>('steam_guest_availability', { workshopIds: [workshopId] });
        if (isCurrentAttempt(workshopId, 'probe', probeToken)
          && isCurrentInspectedWorkshop(workshopId)) {
          useAppStore.setState((state) => { const status = result[workshopId]; return { guestAvailability: { ...guestAvailabilityOf(state), ...(status ? { [workshopId]: status } : {}) } }; });
          const latest = latestProbeByWorkshop.get(workshopId);
          if (latest?.token === probeToken) latest.settled = true;
        } else if (latestProbeByWorkshop.get(workshopId)?.token === probeToken) {
          // Settled after close/unmount (or an episode change): this probe is
          // still the LATEST for the item (no newer probe superseded it), so
          // publish its result into the store even though nothing is mounted
          // to show it — otherwise the badge disappears on reopen. The
          // latest-token check is the guard against overwriting a newer
          // probe's answer.
          useAppStore.setState((state) => { const status = result[workshopId]; return { guestAvailability: { ...guestAvailabilityOf(state), ...(status ? { [workshopId]: status } : {}) } }; });
          const latest = latestProbeByWorkshop.get(workshopId);
          if (latest?.token === probeToken) latest.settled = true;
        } else if (isCurrentInspectedWorkshop(workshopId)) {
          // Superseded by a recheck of the SAME item (close/reopen): its
          // answer may update the displayed stale status ONLY while the
          // latest probe is still unsettled (so the button reads
          // Checking…, not the seed label), but it must never publish into
          // the store over the current probe's answer — and once the
          // latest probe has settled (success or failure-restored stale),
          // a late superseded answer must not overwrite the displayed
          // stale at all. Gated on the latest probe's settled flag, not
          // the in-flight count (which lags the settle by a finally).
          const latest = latestProbeByWorkshop.get(workshopId);
          if (latest && latest.token !== probeToken && !latest.settled) {
            const status = result[workshopId];
            if (status) setStaleGuestEntry(workshopId, status);
          }
        }
      } catch {
        // The badge is a hint only; a failed check leaves the item unmarked.
        // A current probe's failure also restores the stale it retained at
        // probe start, discarding any superseded probe's displayed update.
        if (isCurrentAttempt(workshopId, 'probe', probeToken)
          && isCurrentInspectedWorkshop(workshopId)) {
          setStaleGuestEntry(workshopId, retainedStale?.status ?? null);
          // Publish the retained status to the store NOW, on settle-fail,
          // keyed by the workshop id captured at probe start — not only as
          // a module-snapshot restore: closing right after this failure
          // clears the preview ref before the exit-complete unmount, and
          // the store-backed surfaces (Browser tiles) never saw the badge.
          if (retainedStale && currentGuestStatus(workshopId) === undefined) {
            useAppStore.setState((state) => ({ guestAvailability: { ...guestAvailabilityOf(state), [workshopId]: retainedStale.status } }));
          }
          const latest = latestProbeByWorkshop.get(workshopId);
          if (latest?.token === probeToken) latest.settled = true;
        } else if (latestProbeByWorkshop.get(workshopId)?.token === probeToken) {
          // Failed after close/unmount, still the latest probe: restore the
          // retained stale status (and publish it where the store has no
          // entry) instead of dropping the badge until the next probe.
          setStaleGuestEntry(workshopId, retainedStale?.status ?? null);
          if (retainedStale && currentGuestStatus(workshopId) === undefined) {
            useAppStore.setState((state) => ({ guestAvailability: { ...guestAvailabilityOf(state), [workshopId]: retainedStale.status } }));
          }
          const latest = latestProbeByWorkshop.get(workshopId);
          if (latest?.token === probeToken) latest.settled = true;
        }
      }
    })()
      // Settling is the probe's end signal either way (failures included).
      .finally(() => {
        const latest = latestProbeByWorkshop.get(workshopId);
        if (latest?.token === probeToken) latest.settled = true;
        const remaining = (probeInFlightCounts.get(workshopId) ?? 1) - 1;
        if (remaining > 0) probeInFlightCounts.set(workshopId, remaining); else probeInFlightCounts.delete(workshopId);
        if (isCurrentAttempt(workshopId, 'probe', probeToken)
          && isCurrentInspectedWorkshop(workshopId)) setGuestRefreshing(false);
      });
    return () => {
      const entry = attemptsFor(workshopId);
      if (entry.probe === probeToken) entry.probe += 1;
    };
  }, [guardedPreviewId]);
  const displayedGuestStatus = guestStatus
    ?? (guardedPreviewId ? staleGuestById.get(guardedPreviewId) : undefined);
  // Disabled while probing in all cases: with no cached status the answer is
  // unknown until the first probe settles, so GG must not be offered yet.
  const guestUnavailable = displayedGuestStatus === 'unavailable' || guestRefreshing;
  // Collection-guarded progress snapshots: downloadsById reads through a
  // plain-record guard, the entry/state/error are each snapshotted ONCE
  // safely — a null/non-object map, a non-object entry, or a throwing
  // getter reads as no progress instead of throwing the render. Every
  // later reader (effects, error derivation, JSX) uses these snapshots.
  const safeDownloadsById = safeRecordOf(downloadsById);
  // (guardedPreviewId is the single top snapshot above — defined once.)
  const progress = (() => {
    if (!guardedPreviewId) return undefined;
    const entry: unknown = safeReadField(() => safeDownloadsById[guardedPreviewId], undefined);
    return entry && typeof entry === 'object' ? entry as { state?: unknown; error?: unknown; progressPercent?: unknown; source?: unknown } : undefined;
  })();
  const progressState = (() => {
    const raw: unknown = safeReadField(() => progress?.state, undefined);
    return typeof raw === 'string' ? raw : undefined;
  })();
  const progressError = (() => {
    const raw: unknown = safeReadField(() => progress?.error, undefined);
    return typeof raw === 'string' && raw ? raw : null;
  })();
  // Effective starting state: this modal's in-flight start for the previewed id
  // (survives close/reopen), or any active store download for it. Rendering
  // derives it fresh on every downloadsById change instead of trusting the
  // local reset on preview (re)open.
  // A retry started from the Library card (shared retrying registry) whose
  // progress has not landed yet also counts as starting here: without it
  // the buttons re-enable mid-retry and a duplicate start can fire.
  const retryingDownloads = useRetryingDownloads();
  // Actual source of an external/pre-progress attempt. The backend progress
  // payload (`SteamDownloadProgress`: workshopId/title/progressPercent/state/
  // error, plus the store-added previewUrl) carries NO source field, so a
  // payload `source` read is always null in production and must not be the
  // primary signal (a stale entry carrying one would also mislabel the
  // current attempt). Derive the source from the LOCAL start records for
  // this workshop instead: the in-flight starting record, else the
  // store's own `downloadSources` record for it (written by EVERY store
  // download call, including external Library starts this modal never
  // recorded), else the last source this modal started for it
  // (`lastStartSourceByWorkshop` — the store's external retry replays
  // exactly that source, since its record was written by the same
  // start; the tracking wrapper above keeps it fed by external calls
  // too). A payload `source`, when a payload ever carries one, is only
  // a fallback after those records; Steam (the store's retry default)
  // is last.
  const entrySource: WorkshopDownloadSource | null = (() => {
    const raw: unknown = safeReadField(() => progress?.source, undefined);
    return raw === 'ggnetwork' || raw === 'steam' ? raw : null;
  })();
  const externalAttemptSource: WorkshopDownloadSource =
    (guardedPreviewId ? startingById.get(guardedPreviewId) : undefined)
    // Store record BEFORE this modal's last-start record: the store's
    // per-id source is rewritten by EVERY download call (including a
    // later external start with a different source), so it outranks the
    // modal's remembered last start, which an external attempt may have
    // superseded.
    ?? (guardedPreviewId ? storeDownloadSourceFor(guardedPreviewId, storeDownloadSources) : null)
    ?? (guardedPreviewId ? lastStartSourceByWorkshop.get(guardedPreviewId) : undefined)
    ?? entrySource
    ?? 'steam';
  const startingForPreview: WorkshopDownloadSource | null = guardedPreviewId
    ? startingById.get(guardedPreviewId)
      ?? (retryingDownloads.has(guardedPreviewId) ? externalAttemptSource : null)
      ?? (progressState === 'downloading' ? externalAttemptSource : null)
    : null;
  // A finished, failed or cancelled download ends the "Cancelling…" state:
  // the module store subscriber above derives that from downloadsById
  // transitions globally, so a remount seeding a finished state still
  // clears a preserved mark when the transition already happened.
  const requestCancel = (sourceEl?: HTMLElement) => {
    if (!guardedPreviewId || cancelling || isDownloadCancelling(guardedPreviewId)) return;
    // Guarded had-focus read BEFORE the marks below: a throwing
    // activeElement read degrades to no-focus-proof, marks still set.
    const hadFocus = safeHadFocusOn(sourceEl);
    const cancellingFor = guardedPreviewId;
    const attempt = nextAttemptToken(cancellingFor, 'cancel');
    // A settle from a superseded preview/attempt must not clear the current
    // preview's Cancelling state or toast over it.
    const stillCurrent = () => isCurrentAttempt(cancellingFor, 'cancel', attempt)
      && isCurrentInspectedWorkshop(cancellingFor);
    setCancellingEntry(cancellingFor, true);
    // Mark the shared registry too: the Library/Workshop download cards
    // must show Cancelling… (and disable their duplicate cancel) for a
    // cancel begun here, just as this modal now honors theirs.
    markDownloadCancelling(cancellingFor);
    // The Cancelling mark clears ONLY on the downloading→finished
    // transition (module subscriber above) — not on this RPC acking
    // `found`: the download is still running until that transition lands,
    // and clearing on ack would re-enable Cancel mid-cancel. The ack path
    // clears only when nothing was found to cancel; a rejection clears
    // because no cancel is in flight any more.
    // Guarded invocation: a synchronous throw (or a non-promise return)
    // from cancelDownload must clear the Cancelling marks and toast via
    // the rejection path below instead of escaping the click with the
    // marks (local + shared) stranded on "Cancelling…" forever.
    let cancelPromise: Promise<boolean>;
    try {
      cancelPromise = Promise.resolve(cancelDownload(cancellingFor));
    } catch (err) {
      cancelPromise = Promise.reject(err);
    }
    cancelPromise
      // The keyed Cancelling mark clears by workshop id on a not-found /
      // rejection settle even when this episode is no longer current
      // (close + reopen of the same item must not strand it); only the
      // toast/refocus stay episode-guarded.
      .then((found) => {
        // Acked-found DURING starting: track the id so the module
        // subscriber / start finally can clear the mark even when no
        // downloading→finished transition ever lands (see the acked set).
        if (found) {
          try {
            if (startingSnapshot.has(cancellingFor)) cancelAckedFoundDuringStarting.add(cancellingFor);
          } catch { /* guarded */ }
        }
        // Attempt-token guarded: a superseded cancel settling late must not
        // clear a newer attempt's Cancelling mark (<= like start/apply).
        if (!found && attemptsFor(cancellingFor).cancel <= attempt) {
          cancelAckedFoundDuringStarting.delete(cancellingFor);
          setCancellingEntry(cancellingFor, false);
          clearDownloadCancelling(cancellingFor);
        }
        if (!stillCurrent()) return;
        // Successor handoff consumes the cancel had-focus record: leaving
        // it set would let the downloading→finished effect steal focus
        // again long after the user (or this handoff) moved on.
        cancelHadFocusRef.current = false;
        if (!found) { toast.info('That download is not running yet. Try again in a moment.'); refocusAfterModalSettle(hadFocus, stillCurrent, sourceEl); }
        // Found: Cancelling… keeps the button disabled (dropping its focus
        // to <body>) until the download finishes — hand focus to the
        // successor control (primary/Close) now instead of stranding it.
        else refocusAfterModalSettle(hadFocus, stillCurrent, sourceEl);
      })
      .catch((e) => {
        if (attemptsFor(cancellingFor).cancel <= attempt) {
          cancelAckedFoundDuringStarting.delete(cancellingFor);
          setCancellingEntry(cancellingFor, false);
          clearDownloadCancelling(cancellingFor);
        }
        if (!stillCurrent()) return;
        cancelHadFocusRef.current = false;
        toast.error(e, 'Could not cancel the download'); refocusAfterModalSettle(hadFocus, stillCurrent, sourceEl);
      });
  };
  const startDownload = async (source: WorkshopDownloadSource, sourceEl?: HTMLElement) => {
    if (!guardedPreviewId || startingSnapshot.has(guardedPreviewId) || isDownloadRetrying(guardedPreviewId)) return;
    const hadFocus = safeHadFocusOn(sourceEl);
    downloadHadFocusRef.current = hadFocus;
    const startedFor = guardedPreviewId;
    const startToken = nextAttemptToken(startedFor, 'start');
    // Cancel token as of THIS start: a cancel minted during the start
    // flight owns the Cancelling mark — the finally below must not clear
    // a mark whose flight began after this start did.
    const cancelTokenAtStart = attemptsFor(startedFor).cancel;
    downloadFocusOriginRef.current = { workshopId: startedFor, token: startToken, el: sourceEl ?? null, source };
    // Token-checked like apply/cancel: a superseded start must not open the
    // auth modal (or speak) for a newer attempt/preview.
    const stillCurrent = () => isCurrentAttempt(startedFor, 'start', startToken)
      && isCurrentInspectedWorkshop(startedFor);
    setStartingEntry(startedFor, source);
    lastStartSourceByWorkshop.set(startedFor, source);
    // Also mark the shared retrying registry, so the Library/Workshop
    // download cards show this start in flight and cannot fire a duplicate.
    markDownloadRetrying(startedFor);
    let succeeded = false;
    try {
      setDownloadErrorEntry(startedFor, null);
      // Clear the stale store progress error too: a previous attempt's
      // progress.error would otherwise outrank this attempt's fresh
      // downloadError when the new attempt fails before any progress event.
      // INSIDE the try (with a guarded updater): a throwing clear (null/
      // hostile downloadsById map) must land in catch/finally so the
      // starting marks set above are ALWAYS cleared in finally instead
      // of stranding "Starting download…" forever.
      useAppStore.setState((state) => {
        const map = safeRecordOf(safeReadField(() => state.downloadsById, undefined));
        const cur: unknown = safeReadField(() => map[startedFor], undefined);
        if (!cur || typeof cur !== 'object') return state;
        const curError: unknown = safeReadField(() => (cur as { error?: unknown }).error, undefined);
        if (curError === undefined) return state;
        return { downloadsById: { ...map, [startedFor]: { ...cur, error: undefined } } as typeof state.downloadsById };
      });
      cancelAckedFoundDuringStarting.delete(startedFor);
      setCancellingEntry(startedFor, false);
      // Mark this call as modal-owned so the tracking wrapper does not
      // record it as an EXTERNAL attempt source (see
      // externalStartSourceByWorkshop above).
      modalOwnedStartId = startedFor;
      await download(startedFor, source); succeeded = true;
    }
    catch (err) {
      if (safeIsCancelMessage(err)) return; // the user stopped it
      const message = safeErrorMessage(err);
      // Write the module error BEFORE the preview-id check: a starter
      // settling while its preview is closed (or this instance is gone)
      // still records the error where a reopened preview derives it.
      setDownloadErrorEntry(startedFor, message);
      if (!stillCurrent()) return;
      if (source === 'steam' && /^(sign in to steam|steam login required)/i.test(message)) openAuth();
    } finally {
      if (modalOwnedStartId === startedFor) modalOwnedStartId = null;
      // Deleting/clearing through the external stores rerenders whichever
      // instance is live now, even if this starter instance has since
      // unmounted. The Cancelling clear is keyed to this starter's id, so
      // it cannot clear another preview's mark — and attempt-token guarded
      // (like Apply): a superseded starter settling late must not clear a
      // newer attempt's Starting/Cancelling marks.
      if (attemptsFor(startedFor).start <= startToken) {
        setStartingEntry(startedFor, null);
        clearDownloadRetrying(startedFor);
        // Cancelling clears only when no cancel was minted during this
        // start: a cancel begun mid-start owns its mark (its own
        // not-found/rejection/transition settle clears it), and clearing
        // it here would re-enable Cancel under a live cancel flight.
        // EXCEPT an acked-found-during-starting cancel (tracked set): its
        // ack already landed while this start was in flight, and with no
        // downloading→finished transition forthcoming the mark would
        // strand forever — the start finally consults the acked set and
        // clears the mark (local + shared) itself.
        let ackedFoundDuringStart = false;
        try { ackedFoundDuringStart = cancelAckedFoundDuringStarting.has(startedFor); } catch { ackedFoundDuringStart = false; }
        if (attemptsFor(startedFor).cancel <= cancelTokenAtStart || ackedFoundDuringStart) {
          if (ackedFoundDuringStart) cancelAckedFoundDuringStarting.delete(startedFor);
          setCancellingEntry(startedFor, false);
          clearDownloadCancelling(startedFor);
        }
      }
      if (stillCurrent()) {
        refocusAfterModalSettle(hadFocus, () => isCurrentAttempt(startedFor, 'start', startToken) && stillCurrent(), sourceEl, source);
      }
      // A start that never enqueued has no progress transition to consume
      // the origin: clear it so a later EXTERNAL attempt for the same item
      // never inherits this attempt's button/token.
      if (!succeeded && downloadFocusOriginRef.current?.token === startToken
        && downloadFocusOriginRef.current?.workshopId === startedFor) {
        downloadFocusOriginRef.current = null;
      }
    }
  };

  // Open gated on a USABLE guarded preview id (non-empty string snapshot):
  // a preview row whose workshopId is missing/non-string/throwing must not
  // open a dialog keyed to no item.
  const open = !!preview && !!guardedPreviewId && !authModalOpen;
  const dialogRef = useRef<HTMLDivElement | null>(null);
  // Backdrop press origin (Feedback parity): a press that started IN the
  // panel and straddles onto the backdrop must not close — only a press
  // that started on the backdrop itself closes (no recorded press = a
  // bare/synthetic mousedown, which keeps closing as before).
  const backdropPressRef = useRef<boolean | null>(null);
  useModalFocus(open, dialogRef, closeWorkshopPreview);
  // Settle refocus for Apply/Download/Cancel: disabling the clicked button
  // drops its focus to <body>. When the action settles without closing the
  // modal (decline/failure/not-found), hand focus to the modal's primary
  // control (or the preview close button) if it was actually lost.
  function refocusAfterModalSettle(hadFocus: boolean, stillCurrent?: () => boolean, preferred?: HTMLElement | null, originSource?: WorkshopDownloadSource): void {
    if (!hadFocus) return;
    // Sequence claim: a settle refocus scheduled AFTER this one (e.g. the
    // startDownload origin refocus landing after a progress-transition
    // fallback was scheduled) supersedes it — only the latest claim may
    // actually move focus, so scheduling order can never strand focus on
    // an earlier fallback's target (the GGNetwork primary).
    const refocusSeq = ++settleRefocusSeqRef.current;
    const schedule = typeof requestAnimationFrame === 'function'
      ? (cb: () => void) => requestAnimationFrame(cb)
      : (cb: () => void) => window.setTimeout(cb, 0);
    const runSettleRefocus = () => {
      // Whole-frame guarded: a throwing read (isConnected/contains/
      // disabled/querySelector/textContent/activeElement) or focus()
      // in the frame degrades that step instead of escaping the rAF.
      try {
      if (refocusSeq !== settleRefocusSeqRef.current) return;
      // Attempt-token recheck at fire time: a superseded attempt's delayed
      // refocus must not steal focus for the newer attempt/preview.
      let stillOk = true;
      try { stillOk = !stillCurrent || stillCurrent(); } catch { stillOk = false; }
      if (!stillOk) return;
      const dialog = dialogRef.current;
      let dialogConnected = false;
      try { dialogConnected = !!dialog?.isConnected; } catch { dialogConnected = false; }
      if (!dialog || !dialogConnected || currentInspectedWorkshopId() === null) return;
      if (!safeFocusIsBody()) return;
      // Prefer the ORIGINATING button that failed (the Steam button when the
      // Steam start failed, GG only when GG was the one pressed): the old
      // primary-first chain always landed on the GGNetwork button, so a
      // following Enter started the MIRROR download instead of retrying
      // Steam. Fall back to the re-enabled primary, then Close.
      // The originating node may have unmounted while downloading (the
      // download buttons swap out entirely), leaving `preferred` detached:
      // re-resolve the CURRENT button for the originating source then, so
      // a Steam-started failure lands on Retry with Steam, not the
      // re-mounted GGNetwork primary.
      const downloadButtons: HTMLButtonElement[] = ((): HTMLButtonElement[] => {
        try { return [...dialog.querySelectorAll<HTMLButtonElement>('.workshop-download-actions button:not(:disabled)')]; }
        catch { return []; }
      })();
      const originBySource = originSource
        ? downloadButtons.find((b) => {
          let label = '';
          try { label = typeof b.textContent === 'string' ? b.textContent : ''; } catch { label = ''; }
          return originSource === 'steam'
            ? /Steam/.test(label) && !/GGNetwork/.test(label)
            : /GGNetwork/.test(label);
        }) ?? null
        : null;
      let preferredUsable: HTMLElement | null = null;
      try {
        preferredUsable = preferred?.isConnected && dialog.contains(preferred)
          && !(preferred as HTMLButtonElement).disabled ? preferred : null;
      } catch { preferredUsable = null; }
      const origin = preferredUsable ?? originBySource;
      const queryDialog = (selector: string): HTMLElement | null => {
        try { return dialog.querySelector<HTMLElement>(selector); } catch { return null; }
      };
      const successor = origin
        ?? queryDialog('.button-primary:not(:disabled)')
        ?? queryDialog('[aria-label="Close preview"]')
        ?? queryDialog('.workshop-download-actions button:not(:disabled)');
      safeFocusElement(successor);
      } catch { /* guarded rAF frame */ }
    };
    try { schedule(runSettleRefocus); } catch {
      try { window.setTimeout(runSettleRefocus, 0); } catch { /* guarded schedule */ }
    }
  }
  // Downloading→finished: the focused Cancel button unmounts (or its
  // Cancelling… disable already dropped focus), stranding focus on <body>.
  // Hand it to the modal successor when the transition lands.
  const prevProgressStateRef = useRef(progressState);
  useEffect(() => {
    const prev = prevProgressStateRef.current;
    prevProgressStateRef.current = progressState;
    // Starting→downloading: the starting-state buttons (incl. its Cancel)
    // unmount as the downloading Cancel swaps in, dropping focus to <body>
    // when focus was on the starting Cancel or the Download button that
    // started the flight. Hand it to the downloading Cancel instead.
    // Origin/token sequencing for both transitions: reuse the button +
    // start token recorded by startDownload, so a Steam-started download
    // refocuses its Steam button (not the GGNetwork primary) whichever of
    // the start-settle / progress-transition refocuses lands last, and a
    // superseded attempt's handoff never fires at all.
    const previewWorkshopId = guardedPreviewId ?? undefined;
    const origin = downloadFocusOriginRef.current;
    const originForPreview = origin && previewWorkshopId && origin.workshopId === previewWorkshopId ? origin : null;
    const originStillCurrent = (): boolean => !!originForPreview
      && isCurrentAttempt(originForPreview.workshopId, 'start', originForPreview.token)
      && isCurrentInspectedWorkshop(originForPreview.workshopId);
    if (prev !== 'downloading' && progressState === 'downloading') {
      const hadStartingFocus = cancelHadFocusRef.current || downloadHadFocusRef.current;
      downloadHadFocusRef.current = false;
      if (hadStartingFocus && safeFocusIsBody()) {
        const handoffSeq = ++settleRefocusSeqRef.current;
        const runHandoff = () => {
          // Whole-frame guarded: throwing token/activeElement/disabled/
          // querySelector/focus reads degrade instead of escaping rAF.
          try {
            if (handoffSeq !== settleRefocusSeqRef.current) return;
            let originOk = true;
            try { originOk = !originForPreview || originStillCurrent(); } catch { originOk = false; }
            if (!originOk) return;
            if (previewWorkshopId && !isCurrentInspectedWorkshop(previewWorkshopId)) return;
            if (safeFocusIsBody()) {
              // A disabled (cancel-in-flight) Cancel button's focus() is a
              // no-op that would strand focus on <body> and supersede the
              // cancel-ack refocus: only focus it when enabled, otherwise
              // fall back to Close (then any enabled button).
              const cancelBtn = downloadCancelBtnRef.current;
              let cancelTarget: HTMLButtonElement | null = null;
              try { cancelTarget = cancelBtn && !cancelBtn.disabled ? cancelBtn : null; } catch { cancelTarget = null; }
              const queryDialog = (selector: string): HTMLElement | null => {
                try { return dialogRef.current?.querySelector<HTMLElement>(selector) ?? null; } catch { return null; }
              };
              const target = cancelTarget
                ?? queryDialog('[aria-label="Close preview"]')
                ?? queryDialog('.button:not(:disabled)');
              safeFocusElement(target);
            }
          } catch { /* guarded rAF frame */ }
        };
        try { requestAnimationFrame(runHandoff); } catch {
          try { window.setTimeout(runHandoff, 0); } catch { /* guarded schedule */ }
        }
      }
    }
    if (prev === 'downloading' && progressState !== 'downloading') {
      const hadCancelFocus = cancelHadFocusRef.current && safeFocusIsBody();
      cancelHadFocusRef.current = false;
      if (hadCancelFocus) {
        // Success can settle BEFORE the library landing makes this item
        // `installed`: the handoff below then lands on the originating
        // Download button, which the landing unmounts (focus → <body>).
        // Record that so the installed-landing effect can move focus on
        // to Apply Now when the actions swap.
        // Guarded some: a non-array fresh list or null/throwing entries
        // (throwing workshopId getters) read as not-installed per entry
        // instead of throwing the transition effect.
        const installedNow = previewWorkshopId
          ? ((): boolean => {
              try {
                const freshList: unknown = safeReadField(() => useAppStore.getState().wallpapers, undefined);
                if (!Array.isArray(freshList)) return false;
                return freshList.some((w) => safeReadField(() => (w as { workshopId?: unknown } | null)?.workshopId, undefined) === previewWorkshopId);
              } catch { return false; }
            })()
          : false;
        if (!installedNow && previewWorkshopId) downloadFinishedAwaitingInstallRef.current = previewWorkshopId;
        // Origin fallback chain: the recorded modal origin, then the
        // LIVE external attempt source (a GG-started external attempt
        // that reached this settle without a recorded origin button:
        // its starting record, the store's per-id source record, or the
        // progress payload's own source), then Steam — never a bare
        // hardcoded 'steam' that refocused the wrong download button.
        // (storeDownloadSourceFor consults the wrapper-fed
        // `externalStartSourceByWorkshop` when no store record exists —
        // it mirrors the store's own chosen-source-for-retry record for
        // external calls, so a source-less external retry labels by the
        // source it actually replays instead of defaulting to Steam
        // here, while a failed MODAL start never poses as external.)
        const externalLiveSource = (previewWorkshopId ? startingById.get(previewWorkshopId) : undefined)
          ?? (previewWorkshopId ? storeDownloadSourceFor(previewWorkshopId, storeDownloadSources) : null)
          ?? entrySource
          ?? undefined;
        refocusAfterModalSettle(true, originForPreview ? originStillCurrent : undefined, originForPreview?.el ?? undefined, originForPreview?.source ?? externalLiveSource ?? 'steam');
      }
      // The downloading→finished settle consumes the focus origin.
      if (originForPreview && downloadFocusOriginRef.current === originForPreview) downloadFocusOriginRef.current = null;
    }
  }, [progressState]);
  // A downloading/completed progress invalidates any stale download error;
  // a fresh progress error outranks the module downloadError.
  // While a start/retry is in flight the error slot is IDLE: neither the
  // previous attempt's progress error nor a zombie module downloadError
  // entry may outrank the fresh attempt (startDownload clears its own
  // entries at start; a Library-started retry's zombie is suppressed here
  // until its own settle writes a fresh error).
  const error = startingForPreview ? null
    : progressState === 'downloading' || progressState === 'completed' ? null
      : (progressState === 'error' && progressError ? progressError : downloadError);
  // Collection-guarded installs/monitors: a non-array wallpapers list or
  // null/foreign entries (throwing workshopId getters) read as "not
  // installed" per entry; a non-array monitors list reads as no display
  // instead of throwing the render. Ids are string-checked snapshots.
  const installed = (() => {
    try {
      if (!guardedPreviewId || !Array.isArray(wallpapers)) return undefined;
      return wallpapers.find((w) => safeReadField(() => (w as { workshopId?: unknown } | null)?.workshopId, undefined) === guardedPreviewId);
    } catch { return undefined; }
  })();
  const monitorId = (() => {
    const selectedRaw: unknown = selectedMonitorId;
    if (typeof selectedRaw === 'string' && selectedRaw) return selectedRaw;
    // First-LIVE-monitor walk: monitors[0] alone sinks the fallback when
    // the first entry is null/foreign or its monitorId read throws/empties
    // while a later display is live — walk per-entry guarded and take the
    // first usable string id instead.
    try {
      if (!Array.isArray(monitors)) return undefined;
      for (const m of monitors) {
        const mid: unknown = safeReadField(() => (m as { monitorId?: unknown } | null)?.monitorId, undefined);
        if (typeof mid === 'string' && mid) return mid;
      }
      return undefined;
    } catch { return undefined; }
  })();
  // Installed landing after a downloading→finished handoff: the Download
  // actions the handoff focused unmount as Apply Now swaps in, dropping
  // focus to <body> — and progressState does not change again for the
  // effect above to rerun. Land on Apply Now instead.
  useEffect(() => {
    if (!installed || !preview) return;
    if (downloadFinishedAwaitingInstallRef.current !== guardedPreviewId) return;
    downloadFinishedAwaitingInstallRef.current = null;
    // Guarded settle effect: a throwing activeElement/querySelector/
    // textContent/focus read degrades instead of escaping the effect.
    try {
      if (!safeFocusIsBody()) return;
      const dialog = dialogRef.current;
      if (!dialog) return;
      const buttons: HTMLButtonElement[] = ((): HTMLButtonElement[] => {
        try { return [...dialog.querySelectorAll<HTMLButtonElement>('button:not(:disabled)')]; }
        catch { return []; }
      })();
      const applyBtn = buttons.find((b) => {
        try { return typeof b.textContent === 'string' && b.textContent.includes('Apply Now'); }
        catch { return false; }
      }) ?? ((): HTMLElement | null => {
        try { return dialog.querySelector<HTMLElement>('.button-primary:not(:disabled)'); }
        catch { return null; }
      })();
      safeFocusElement(applyBtn);
    } catch { /* guarded settle effect */ }
  }, [installed, guardedPreviewId]);

  const previewPercent = progress ? clampDownloadPercent(safeReadField(() => progress.progressPercent, undefined)) : 0;
  // Preview field snapshots (each read ONCE, safely): a non-string
  // workshopId/title reads as '' (never a throwing/non-string React
  // child), a non-finite file size as 0, and timeUpdated must be a finite
  // in-range number whose Date is valid — anything else (NaN, Infinity,
  // a string/object, out-of-Date-range) renders no "Updated" label
  // instead of "Invalid Date".
  const previewWorkshopId = guardedPreviewId ?? '';
  const previewTitle = (() => {
    const raw: unknown = safeReadField(() => preview?.title, undefined);
    return typeof raw === 'string' ? raw : '';
  })();
  const previewFileSizeBytes = (() => {
    const raw: unknown = safeReadField(() => preview?.fileSizeBytes, undefined);
    return typeof raw === 'number' && Number.isFinite(raw) && raw > 0 ? raw : 0;
  })();
  const updatedLabel = (() => {
    try {
      const raw: unknown = safeReadField(() => preview?.timeUpdated, undefined);
      if (typeof raw !== 'number' || !Number.isFinite(raw) || raw <= 0) return '';
      const ms = raw * 1000;
      if (!Number.isFinite(ms)) return '';
      const date = new Date(ms);
      if (!Number.isFinite(date.getTime())) return '';
      return ` • Updated ${date.toLocaleDateString()}`;
    } catch { return ''; }
  })();
  const previewTotalBytes = previewFileSizeBytes;
  const downloadedBytes = preview && progress
    ? Math.min(previewTotalBytes, Math.max(0, (previewTotalBytes * previewPercent) / 100))
    : 0;
  // BBCode-stripped description: a BBCode-only description strips to
  // empty — rendered focusable with an empty title it was a meaningless
  // tab stop, so the empty case renders neither tabIndex nor title.
  // Shape-guarded preview fields: a non-string description reads as empty
  // (never into the BBCode stripper) and non-array/non-string tags read as
  // [] (never into the type lookup) — each read once, safely.
  const previewDescriptionValue: unknown = (() => { try { return preview?.description; } catch { return undefined; } })();
  const previewDescription = typeof previewDescriptionValue === 'string' ? previewDescriptionValue : '';
  const strippedDescription = useMemo(() => stripBBCodeTags(previewDescription), [previewDescription]);
  const descriptionEmpty = strippedDescription.trim() === '';
  const previewTags: string[] = (() => {
    try {
      const raw: unknown = preview?.tags;
      return Array.isArray(raw) ? raw.filter((t): t is string => typeof t === 'string') : [];
    } catch { return []; }
  })();
  const previewType = workshopTypeFromTags(previewTags);

  return (
    <AnimatePresence onExitComplete={onExitComplete}>
      {open && preview && (
        <motion.div
          key="workshop-preview"
          role="dialog"
          aria-modal="true"
          aria-label="Workshop Preview"
          onPointerDown={(event) => { backdropPressRef.current = event.target === event.currentTarget; }}
          onPointerCancel={() => { backdropPressRef.current = null; }}
          onMouseDown={(event) => {
            // Left button only: a middle/right mousedown on the backdrop
            // must not close the preview — and must CLEAR any stale press
            // record (a right-press pointerdown left it set, poisoning
            // the next synthetic/left click's backdrop verdict).
            if (event.button !== 0) { backdropPressRef.current = null; return; }
            const onBackdropPress = backdropPressRef.current;
            backdropPressRef.current = null;
            if (event.target === event.currentTarget && onBackdropPress !== false) closeWorkshopPreview();
          }}
          initial={{ opacity: 0 }}
          animate={{ opacity: 1 }}
          exit={{ opacity: 0 }}
          style={{
            position: 'fixed',
            inset: 0,
            zIndex: 90,
            display: 'flex',
            alignItems: 'center',
            justifyContent: 'center',
            background: 'rgba(0, 0, 0, 0.65)',
          }}
        >
          <motion.div
            className="panel"
            ref={dialogRef}
            initial={{ scale: 0.96, y: 12 }}
            animate={{ scale: 1, y: 0 }}
            exit={{ scale: 0.96, y: 12 }}
            style={{ width: 460, maxWidth: 'calc(100vw - 32px)', maxHeight: 'calc(100vh - 32px)', overflowY: 'auto', padding: 22 }}
          >
            <div style={{ display: 'flex', justifyContent: 'space-between', alignItems: 'center', marginBottom: 12 }}>
              <div style={{ display: 'flex', gap: 6 }}>
                <Badge>{previewType}</Badge>
                <Badge tone="muted">#{previewWorkshopId}</Badge>
              </div>
              <button type="button" className="button" aria-label="Close preview" style={{ padding: '6px 10px' }} onClick={closeWorkshopPreview}>
                <X size={14} />
              </button>
            </div>
            <Thumb src={safeWorkshopPreviewUrl(safeReadField(() => preview.previewUrl, undefined))} alt={previewTitle} height={200} />
            <h3 style={{ margin: '14px 0 4px', fontSize: 17 }}>{previewTitle}</h3>
            <div style={{ fontSize: 12, color: 'var(--text-secondary)' }}>
              {formatBytes(previewFileSizeBytes)}
              {updatedLabel}
            </div>
            {previewDescription && (
              <p tabIndex={descriptionEmpty ? undefined : 0} title={descriptionEmpty ? undefined : strippedDescription}
                style={{ fontSize: 12, color: 'var(--text-muted)', maxHeight: 64, overflowY: 'auto', overflowX: 'hidden', margin: '8px 0 0' }}>
                {strippedDescription}
              </p>
            )}

            <div style={{ marginTop: 16 }}>
              {!installed && progressState !== 'downloading' && (
                <div className="workshop-download-actions">
                  {previewType !== 'Application' && (
                    <button className="button button-primary" disabled={!!startingForPreview || guestUnavailable} onClick={(event) => void startDownload('ggnetwork', event.currentTarget)}>
                      {displayedGuestStatus === 'unavailable' ? 'Not on GGNetwork' : startingForPreview === 'ggnetwork' || guestRefreshing ? 'Checking GGNetwork…' : 'Download via GGNetwork'}
                    </button>
                  )}
                  <button className="button" disabled={!!startingForPreview} onClick={(event) => void startDownload('steam', event.currentTarget)}>
                    {startingForPreview === 'steam' ? 'Starting download…' : progressState === 'error' && startingForPreview !== 'ggnetwork' ? 'Retry with Steam' : 'Download with Steam'}
                  </button>
                  {startingForPreview && (
                    <button type="button" className="button" disabled={cancelling}
                      onFocus={() => { cancelHadFocusRef.current = true; }}
                      onBlur={(event) => { if (event.relatedTarget instanceof Node) cancelHadFocusRef.current = false; }}
                      onClick={(event) => requestCancel(event.currentTarget)}>
                      {cancelling ? 'Cancelling…' : 'Cancel'}
                    </button>
                  )}
                </div>
              )}
              {!installed && progressState !== 'downloading' && previewType !== 'Application' && (
                <p style={{ fontSize: 11, color: 'var(--text-muted)', margin: '10px 0 0' }}>
                  GGNetwork is a third-party mirror, not run by Steam or TruongPaper. Downloading with Steam needs your own Steam account.
                </p>
              )}
              {!installed && error && <p role="alert" className="workshop-error">{error}</p>}
              {!installed && progressState === 'downloading' && (
                <>
                  <div style={{ fontSize: 12, color: 'var(--text-secondary)', marginBottom: 6 }}>
                    Downloading chunks... {Math.round(previewPercent)}% ({formatBytes(downloadedBytes)} /{' '}
                    {formatBytes(previewFileSizeBytes)})
                  </div>
                  <div style={{ display: 'flex', justifyContent: 'flex-end', marginBottom: 6 }}>
                    <button type="button" ref={downloadCancelBtnRef} className="button" disabled={cancelling}
                      onFocus={() => { cancelHadFocusRef.current = true; }}
                      onBlur={(event) => { if (event.relatedTarget instanceof Node) cancelHadFocusRef.current = false; }}
                      onClick={(event) => requestCancel(event.currentTarget)}>{cancelling ? 'Cancelling…' : 'Cancel download'}</button>
                  </div>
                  <div role="progressbar" aria-label={`Downloading ${previewTitle}`} aria-valuemin={0} aria-valuemax={100}
                    aria-valuenow={Math.round(previewPercent)}
                    style={{ height: 6, borderRadius: 999, background: 'rgba(255,255,255,0.12)' }}>
                    <div
                      style={{
                        width: `${previewPercent}%`,
                        height: '100%',
                        borderRadius: 999,
                        background: 'linear-gradient(90deg, var(--accent-blue), var(--accent-cyan))',
                        transition: 'width 0.3s ease',
                      }}
                    />
                  </div>
                </>
              )}
              {installed && (
                <div style={{ display: 'flex', alignItems: 'center', gap: 10 }}>
                  <span style={{ fontSize: 12, color: 'var(--accent-cyan)', flex: 1 }}>Added to your library</span>
                  {monitorId && (
                    <button
                      type="button"
                      className="button button-primary"
                      disabled={applying}
                      aria-busy={applying}
                      onClick={(event) => {
                        if (applying) return;
                        const hadFocus = safeHadFocusOn(event.currentTarget);
                        const applyBtnEl = event.currentTarget;
                        // Install-field snapshots (each read ONCE, safely): a
                        // sparse/foreign installed entry (throwing getter,
                        // non-string wallpaperId/title) must not throw the
                        // apply or feed a bogus id into select/apply below.
                        const applyingForRaw: unknown = safeReadField(() => installed.workshopId, undefined);
                        const applyingFor = typeof applyingForRaw === 'string' && applyingForRaw ? applyingForRaw : (guardedPreviewId ?? '');
                        const installedWallpaperId: unknown = safeReadField(() => installed.wallpaperId, undefined);
                        const installedType: unknown = safeReadField(() => installed.type, undefined);
                        const installedTitleRaw: unknown = safeReadField(() => installed.title, undefined);
                        const installedTitle = typeof installedTitleRaw === 'string' && installedTitleRaw ? installedTitleRaw : 'Wallpaper';
                        const attempt = nextAttemptToken(applyingFor, 'apply');
                        setApplyingEntry(applyingFor, true);
                        void (async () => {
                          if (isApplicationWallpaperType(installedType) && !await ensureApplicationTrusted(installed)) {
                            if (isCurrentAttempt(applyingFor, 'apply', attempt)
                              && isCurrentInspectedWorkshop(applyingFor)) {
                              toast.info(`“${installedTitle}” was not run — it needs your trust first.`);
                            }
                            return;
                          }
                          // Per-attempt recheck after the trust await: a newer
                          // attempt (or a different preview now open) owns the
                          // screen, and this stale attempt must not select/apply.
                          if (!isCurrentAttempt(applyingFor, 'apply', attempt)
                            || !isCurrentInspectedWorkshop(applyingFor)) return;
                          // Revalidate the target after the trust await: the monitor list
                          // or selection may have changed while the prompt was up. Fall
                          // back to the current selection, then the first display.
                          const fresh = useAppStore.getState();
                          // Monitors revalidation guarded: a non-array fresh
                          // list, null/foreign entries, throwing monitorId
                          // getters, or a non-string selection read as "no
                          // such display" per entry instead of throwing the
                          // apply into its catch with the wrong toast.
                          const freshMonitors: unknown = safeReadField(() => fresh.monitors, undefined);
                          // Live-id snapshot walk (prefix kept on a throwing
                          // iterator): the fallback is the first LIVE monitor
                          // (first entry with a usable string id), not raw
                          // monitors[0] — a null/throwing first entry must not
                          // sink the apply when a later display is live.
                          const liveMonitorIds: string[] = [];
                          try {
                            if (Array.isArray(freshMonitors)) {
                              for (const m of freshMonitors) {
                                const mid: unknown = safeReadField(() => (m as { monitorId?: unknown } | null)?.monitorId, undefined);
                                if (typeof mid === 'string' && mid && !liveMonitorIds.includes(mid)) liveMonitorIds.push(mid);
                              }
                            }
                          } catch { /* keep the collected live prefix */ }
                          const liveSet = new Set(liveMonitorIds);
                          // Guarded selectedMonitorId read (its getter may
                          // throw on a foreign state): snapshot once.
                          const freshSelected: unknown = safeReadField(() => fresh.selectedMonitorId, undefined);
                          // Fresh selection FIRST: the render-captured
                          // `monitorId` predates the trust await, during
                          // which the selected display may have changed —
                          // applying to the stale capture would land on a
                          // display the user no longer has selected. The
                          // capture remains only as the next fallback.
                          const validMonitorId = typeof freshSelected === 'string' && freshSelected && liveSet.has(freshSelected) ? freshSelected
                            : typeof monitorId === 'string' && monitorId && liveSet.has(monitorId) ? monitorId
                              : liveMonitorIds[0];
                          if (!validMonitorId) { toast.error(new Error('No display is available.'), 'Could not set the wallpaper'); return; }
                          // Install guard: a sparse installed entry with no
                          // usable wallpaper id must not select/apply a
                          // bogus (undefined/non-string) id.
                          if (typeof installedWallpaperId !== 'string' || !installedWallpaperId) {
                            if (isCurrentAttempt(applyingFor, 'apply', attempt)
                              && isCurrentInspectedWorkshop(applyingFor)) {
                              toast.error(new Error('That wallpaper is no longer available.'), 'Could not set the wallpaper');
                            }
                            return;
                          }
                          // Select only once trust passes, so declining leaves selection untouched.
                          selectWallpaper(installedWallpaperId);
                          await applyMonitorSource(validMonitorId, { kind: 'workshop', wallpaperId: installedWallpaperId });
                          // Close only if this attempt still owns the open preview:
                          // the same workshop reopened under a new episode must
                          // not be closed by this attempt's late settle.
                          if (isCurrentAttempt(applyingFor, 'apply', attempt)
                            && isCurrentInspectedWorkshop(applyingFor)) closeWorkshopPreview();
                        })()
                          // Guarded by attempt token like cancel/download: a
                          // superseded attempt settling late (remount, newer
                          // preview) must not toast over the current one.
                          .catch((err) => { if (isCurrentAttempt(applyingFor, 'apply', attempt) && isCurrentInspectedWorkshop(applyingFor)) toast.error(err, 'Could not set the wallpaper'); })
                          // Only the attempt that owns the busy state clears it:
                          // a superseded attempt settling late must not unbusy
                          // a newer attempt still in flight.
                          .finally(() => {
                            if (attemptsFor(applyingFor).apply <= attempt) setApplyingEntry(applyingFor, false);
                            // Decline/failure/not-found settle: focus back to
                            // the modal primary (this Apply button) when the
                            // disable dropped it to <body>. A successful apply
                            // closed the preview, so this is a no-op then.
                            if (isCurrentAttempt(applyingFor, 'apply', attempt)
                              && isCurrentInspectedWorkshop(applyingFor)) refocusAfterModalSettle(hadFocus, () => isCurrentAttempt(applyingFor, 'apply', attempt)
                              && isCurrentInspectedWorkshop(applyingFor), applyBtnEl);
                          });
                      }}
                    >
                      <MonitorSmartphone size={14} /> {applying ? 'Applying…' : 'Apply Now'}
                    </button>
                  )}
                </div>
              )}
            </div>
          </motion.div>
        </motion.div>
      )}
    </AnimatePresence>
  );
};
