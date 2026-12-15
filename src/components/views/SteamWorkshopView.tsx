// src/components/views/SteamWorkshopView.tsx
// View 2: "Steam Workshop" Library View
import React, { useCallback, useEffect, useMemo, useRef, useState, useSyncExternalStore } from 'react';
import { RefreshCw, Search } from 'lucide-react';
import { WorkshopBrowser } from '../WorkshopBrowser';
import { WorkshopImport } from '../WorkshopImport';
import { WallpaperCard, clearDownloadCancelling, clearDownloadRetrying, getCancellingDownloadsSnapshot, isDownloadCancelling, isDownloadRetrying, markDownloadCancelling, markDownloadRetrying, useCancellingDownloads, useRetryingDownloads } from '../WallpaperCard';
import { sharedDownloadDismissHandledGen, sharedDownloadFlightGen, sharedDownloadInFlight, sharedDownloadRetryOwnerGen } from '../downloadFlightRegistry';
import { VirtualGrid } from '../VirtualGrid';
import { isApplicationWallpaperType, isCancelMessage, useAppStore } from '../../store/useAppStore';
import { toast } from '../../store/feedback';
import { WALLPAPER_TYPE_LABEL, rustTrim, wallpaperPreviewSrc } from '../../lib/format';
import { useSlashToFocus } from '../../lib/hooks';
import type { WallpaperItem } from '../../types/ipc';
import { SectionTitle, SegmentedControl, ViewHeader } from '../ui';
import { ensureApplicationTrusted } from '../applicationTrust';

/** Escape a value for a double-quoted CSS attribute selector (ported from
 *  AllWallpapersView): workshop ids can carry quote/backslash/control
 *  characters that the old quote/backslash-only escape left to terminate
 *  the string or throw in `querySelector`. */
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

/** `document.querySelector` that never throws: an invalid selector reads
 *  as "no match" instead of breaking flight/focus tracking. */
export const safeQuerySelector = <T extends Element = Element>(selector: string): T | null => {
  try { return document.querySelector<T>(selector); } catch { return null; }
};

/** Guarded focus helpers (AllWallpapersView parity): a throwing
 *  `document.activeElement`/`body` read or a throwing `focus()` reads as
 *  "not provably stranded on <body>" / a failed focus instead of escaping
 *  the settle/reclaim effects and rAF frames that consult them. Recovery
 *  only fires on a POSITIVE body verdict. */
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
/** Guarded `document.activeElement` read: a throwing getter reads as null
 *  (no active element) instead of escaping the away/reveal trackers. */
const safeActiveElement = (): unknown => {
  try { return document.activeElement; } catch { return null; }
};
/** Guarded `document.body` read: a throwing getter reads as null. */
const safeDocumentBody = (): unknown => {
  try { return document.body; } catch { return null; }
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
 *  card) instead of escaping the tracker that consulted it. */
const safeIsConnected = (el: unknown): boolean => {
  try { return !!(el as { isConnected?: unknown } | null | undefined)?.isConnected; } catch { return false; }
};
/** Guarded `contains`: a non-Node container/child or a throwing read reads
 *  as not contained instead of escaping the tracker. */
const safeContains = (container: unknown, node: unknown): boolean => {
  try { return container instanceof Node && node instanceof Node && container.contains(node); } catch { return false; }
};

export type WorkshopFilter =
  | 'all'
  | 'scene'
  | 'video'
  | 'web'
  | 'application'
  | 'audio'
  | 'local_steam'
  | 'downloaded';

const FILTERS = [
  ['all', 'All'],
  ['scene', 'Scene'],
  ['video', 'Video'],
  ['web', 'Web'],
  ['application', 'Application'],
  ['audio', 'Reacts to sound'],
  ['local_steam', 'From Steam app'],
  ['downloaded', 'Downloaded'],
] as const satisfies ReadonlyArray<readonly [WorkshopFilter, string]>;

/** Backend project metadata is untrusted-shaped at runtime: a non-array
 *  `tags` (a number/object throws on spread; a string would spread into
 *  per-character haystack entries) and non-string entries must never reach
 *  the search haystack. Shared by the filter below as one sanitizer. */
export const sanitizedProjectTags = (tags: unknown): string[] => {
  try { return Array.isArray(tags) ? tags.filter((tag): tag is string => typeof tag === 'string') : []; }
  catch { return []; }
};

/** Canonical wallpaper-type key mirroring AllWallpapersView's
 *  `canonicalWallpaperType`: Rust-trimmed and case-folded. Stored types
 *  can arrive padded/cased (' Photo ', 'VIDEO'), so exact comparisons
 *  against segments / the photo exclusion must go through this key. */
export const canonicalWorkshopWallpaperType = (type: unknown): string =>
  typeof type === 'string' ? rustTrim(type).toLowerCase() : '';
/** Alias mirroring the AllWallpapersView helper name. */
export const canonicalWallpaperType = canonicalWorkshopWallpaperType;

/** Display label for a (possibly padded/cased/unknown) stored type: the
 *  known label for its canonical key, else the raw type string itself. */
const workshopWallpaperTypeLabel = (type: unknown): string => {
  const key = canonicalWorkshopWallpaperType(type);
  if (key && Object.hasOwn(WALLPAPER_TYPE_LABEL, key)) return WALLPAPER_TYPE_LABEL[key as keyof typeof WALLPAPER_TYPE_LABEL];
  return typeof type === 'string' && type ? type : key;
};

/** Items synced from the local Steam client live under `steamapps/workshop/content/431960`.
 *  Exact path segments on both ends: `steamapps` must start a path segment (so
 *  `notsteamapps/…` does not count) and `431960` must be a whole segment (so
 *  `…/4319600/…` and `…/431960abc/…` do not count). */
export const isLocalSteamItem = (w: WallpaperItem) =>
  /(?:^|[\\/])steamapps[\\/]workshop[\\/]content[\\/]431960(?=$|[\\/])/i.test(w.installDir);

export function filterWorkshopItems(
  items: WallpaperItem[],
  filter: WorkshopFilter,
  query: string
): WallpaperItem[] {
  // Guarded inputs: a non-string query (no `.trim`), a non-array items
  // list, and null/foreign entries (throwing field getters) degrade per
  // entry instead of throwing the Installed render.
  const q = (() => {
    try { return typeof query === 'string' ? query.trim().toLowerCase() : ''; } catch { return ''; }
  })();
  const list: unknown[] = (() => {
    try { return Array.isArray(items) ? items : []; } catch { return []; }
  })();
  // Whole-iteration guard: a hostile array (throwing filter/iterator)
  // reads as no matches instead of throwing the Installed render.
  try {
  return list.filter((raw) => {
    try {
      if (!raw || typeof raw !== 'object') return false;
      const w = raw as Record<string, unknown>;
      // Per-entry field SNAPSHOT: each field is read ONCE here, so a
      // changing/throwing getter can neither throw a later read nor pair
      // one read's type with another's (the photo exclusion, the segment
      // test and the haystack all judge this one snapshot). `type` in
      // particular is read exactly once per entry.
      const readField = (field: string): unknown => {
        try { return w[field]; } catch { return undefined; }
      };
      const type = readField('type');
      const canonicalType = canonicalWorkshopWallpaperType(type);
      if (canonicalType === 'photo') return false;
      // Local imports (wallpaperId `local:<hash>`, no workshopId) are not
      // Workshop installations: they must not enter the Installed set at
      // all, or they inflate its count/filter and strand the empty state.
      const workshopId = readField('workshopId');
      if (typeof workshopId !== 'string' || !workshopId) return false;
      switch (filter) {
        case 'scene':
        case 'video':
        case 'web':
        case 'application':
          if (canonicalType !== filter) return false;
          break;
        case 'audio':
          // Boolean-exact: a truthy non-boolean audioReactive ('yes', 1,
          // an object) is NOT audio-reactive — only literal true counts.
          if (readField('audioReactive') !== true) return false;
          break;
        case 'local_steam':
        case 'downloaded': {
          const installDir: unknown = readField('installDir');
          const localSteam = typeof installDir === 'string'
            ? /(?:^|[\\/])steamapps[\\/]workshop[\\/]content[\\/]431960(?=$|[\\/])/i.test(installDir)
            : false;
          if (filter === 'local_steam' && !localSteam) return false;
          if (filter === 'downloaded' && localSteam) return false;
          break;
        }
        default:
          break;
      }
      if (!q) return true;
      const projectJson: unknown = readField('projectJson');
      const project = projectJson && typeof projectJson === 'object' && !Array.isArray(projectJson)
        ? projectJson as Record<string, unknown>
        : null;
      let tags: unknown;
      let description: unknown;
      try { tags = project?.tags; } catch { tags = undefined; }
      try { description = project?.description; } catch { description = undefined; }
      const title: unknown = readField('title');
      const wallpaperId: unknown = readField('wallpaperId');
      const haystack = [
        typeof title === 'string' ? title : '',
        typeof workshopId === 'string' ? workshopId : '',
        typeof wallpaperId === 'string' ? wallpaperId : '',
        ...sanitizedProjectTags(tags),
        typeof description === 'string' ? description : '',
      ]
        .join(' ')
        .toLowerCase();
      return haystack.includes(q);
    } catch { return false; }
  }) as WallpaperItem[];
  } catch { return []; }
}

/** The only Steam account hint on this page; the full controls live in Settings. */
export const SteamStatusLine: React.FC = () => {
  // String guard: a non-string account (object/number from a foreign
  // store shape) must never render as a React child — it reads as signed
  // out. The selector itself is guarded so a throwing getter degrades too.
  const steamAccount = useAppStore((s) => {
    try {
      const value: unknown = s.steamAccount;
      return typeof value === 'string' && value ? value : null;
    } catch { return null; }
  });
  // Guarded select + invoke: a throwing `openSteamAuthModal` getter (or a
  // non-function foreign value) reads as no opener instead of throwing
  // the selector/render or the Sign-in click; a throwing opener itself is
  // swallowed at invoke so the click never escapes.
  const openSteamAuthModal = useAppStore((s) => {
    try {
      const opener: unknown = s.openSteamAuthModal;
      return typeof opener === 'function' ? opener as () => void : null;
    } catch { return null; }
  });
  return (
    <div className="steam-status" role="status">
      {steamAccount ? <>Steam: signed in as {steamAccount}</> : <>Not signed in to Steam.</>}
      {!steamAccount && <button type="button" className="button button-quiet" onClick={() => { try { openSteamAuthModal?.(); } catch { /* guarded invoke */ } }}>Sign in</button>}
    </div>
  );
};

/** Download flight generations / retry-owner generations / the in-flight
 *  set live in the shared module registry (downloadFlightRegistry, also
 *  used by AllWallpapersView): this list unmounts when the user leaves
 *  the Workshop tab, so a cancel/retry begun before leaving must still
 *  recognize a dismiss (or a newer flight) begun after remounting — or
 *  on the Library surface — per-instance refs would let its late settle
 *  toast, clear the shared marks a newer flight owns, or strand its id
 *  in a dead instance's in-flight set forever. The retry-owner record
 *  lets a retry settling after a cancel began in a fresh instance still
 *  clear the shared "Retrying…" mark when no NEWER retry owns it. */

/** Retries in flight live in the shared registry from WallpaperCard
 *  (subscribed via useSyncExternalStore, like Settings' busy registry):
 *  this list unmounts when the user leaves the Workshop tab, and a
 *  mount-snapshotted local set would strand its "Retrying…" mark after the
 *  still-running retry settles while the view is gone. */

const DownloadsList: React.FC<{ onRecoverFocus?: () => void }> = ({ onRecoverFocus }) => {
  const downloadsById = useAppStore((s) => s.downloadsById);
  const downloadWorkshopItem = useAppStore((s) => s.downloadWorkshopItem);
  const dismissDownload = useAppStore((s) => s.dismissDownload);
  const cancelWorkshopDownload = useAppStore((s) => s.cancelWorkshopDownload);
  // Cancelling marks live in the shared registry (WallpaperCard, shared with
  // the Library download cards): a remount mid-cancel keeps the mark and a
  // duplicate cancel from either surface is disabled.
  const cancelling = useCancellingDownloads();
  const retrying = useRetryingDownloads();
  // Recovery callback via ref so download-state effects don't churn on identity.
  const recoverRef = useRef(onRecoverFocus);
  recoverRef.current = onRecoverFocus;
  // Guarded recovery-callback invoke: a throwing/non-function recover
  // callback reads as "no recovery landed" (false) instead of escaping the
  // settle effect / deferred frame — the call sites then fall back to
  // focusing the search box directly.
  const safeRecoverFocus = (): boolean => {
    try {
      const cb: unknown = recoverRef.current;
      if (typeof cb !== 'function') return false;
      cb();
      // Verify focus ACTUALLY landed before reporting success: the
      // callback can no-op (inactive tab) or fail to focus its target
      // (detached/disabled/throwing focus) while returning normally —
      // reporting true then would skip the callers' search-box
      // fallback and strand focus on <body>. Success = a guarded
      // activeElement read landing on a real non-body element.
      const after: unknown = safeActiveElement();
      if (after === null || after === undefined) return false;
      const body: unknown = safeDocumentBody();
      // An unreadable/absent body is not a positive landed verdict.
      return body !== null && body !== undefined && after !== body;
    } catch { return false; }
  };
  // Dismiss/Cancel/Retry unmount or disable their focused button: when focus is
  // lost to <body> on settle, mirror the Library and land on the search box —
  // but only when focus was actually inside a download card at initiation
  // (captured by the caller) and the user did not move away during the flight
  // (away tracker below, mirroring AllWallpapersView's download recovery).
  // A background settle after the user scrolled away (focus on <body>) must
  // never yank focus to search.
  const downloadHadFocusRef = useRef(false);
  // The download card that last held focus (by workshop id): the
  // prev-downloads settle recovery below must consult the SETTLING
  // download's own away/focus records, not this global had-focus alone —
  // a settle for card A while the user is mid-flight on card B (whose
  // Cancel click set B's away tracking going) must not yank focus to
  // search out from under B's flight.
  const focusedDownloadIdRef = useRef<string | null>(null);
  // Per-flight away records keyed by workshop id: a single shared flag
  // reset by every initiation erased another flight's recorded away.
  const downloadAwayByIdRef = useRef(new Map<string, boolean>());
  // Alias of the module-level shared in-flight set (mirror of
  // AllWallpapersView): a retry begun in mount 1 is still in flight in
  // mount 2 / on the Library surface, and its settle (on the old
  // instance's closure) must remove the record the new instance
  // consults — a per-instance set stranded the id in mount 2 forever.
  const downloadInFlightRef = useRef(sharedDownloadInFlight);
  // Per-download flight generation: a dismiss that handles a settle bumps
  // it, so a late settle of an earlier flight (e.g. a cancel still pending
  // when the failed card is dismissed) can tell its flight was already
  // handled and suppress its duplicate toast/recovery.
  const downloadFlightGenRef = useRef(sharedDownloadFlightGen);
  // The generation value a dismiss bumped to when it handled a shared
  // flight: that flight's late settle may still END the flight (no newer
  // flight has begun), but a begin after the dismiss supersedes it.
  const downloadDismissHandledGenRef = useRef(sharedDownloadDismissHandledGen);
  // Settle-time snapshot for recoverFocus's deferred frame, keyed by
  // workshop id (mirroring AllWallpapersView): minted when a settle
  // schedules its recovery and cleared by any away move after that
  // scheduling. Call sites end the flight right after scheduling, so a
  // move between scheduling and the frame no longer reaches the per-id
  // away map (the tracker iterates in-flight flights only) — the frame
  // rechecks this snapshot instead. Focusin is exempt (a focusin+blur is
  // how a disable-drop is experienced/simulated); pointer/wheel/touch/
  // scroll/keyboard moves clear it via clearIfOutside below.
  const downloadSettleHadFocusByIdRef = useRef(new Map<string, boolean>());
  const downloadCardElRef = useRef(new Map<string, Element | null>());
  // Focus-caused reveal-scroll tracking (porting AllWallpapersView): a
  // scroll is a reveal (exempt) only when it immediately follows focus
  // landing in that flight's card with no intervening user scroll input
  // (wheel / touchmove / outside press / scroll key) FOR THAT CARD.
  // Without the landing recency + user-scroll sequence, a deliberate
  // wheel/keyboard away followed by its own scroll event (target =
  // scroller containing the card) deleted the away record and the
  // settle stole focus back to search.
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
    const insideCard = (target: EventTarget | null) =>
      !!safeClosestElement(target, '.download-card');
    // Live card for an id (a captured element goes stale on remount):
    // resolve it from the DOM before trusting the captured reference.
    const liveCardForId = (id: string): Element | null => {
      const escaped = escapeCssAttributeValue(id);
      return safeQuerySelector(`.download-card[data-workshop-id="${escaped}"], .download-card[data-download-id="${escaped}"]`);
    };
    // Remount seeding for shared in-flight ids: a flight begun on a
    // previous mount lives in the shared in-flight set, but this instance's
    // card map starts empty — seed each one's captured card from the live
    // DOM so away tracking keys on its real card instead of ever falling
    // back to "any card is inside".
    for (const id of downloadInFlightRef.current) {
      if (downloadCardElRef.current.get(id) != null) continue;
      const live = liveCardForId(id);
      if (live) downloadCardElRef.current.set(id, live);
    }
    // Reveal-scroll exemption (mirroring AllWallpapersView): tabbing to a
    // below-fold Cancel makes the browser scroll its scroller (the event
    // target, never inside the card) to reveal the button while focus
    // sits in the card. Such a scroll is not an away move: exempt it when
    // focus is inside a download card, or when the scroll target is the
    // scroller ancestor of the last-focused card.
    const isRevealScroll = (target: EventTarget | null): boolean => {
      // Guarded activeElement/closest reads: a throwing document getter
      // or closest reads as "no card focus proof" instead of escaping
      // the scroll tracker.
      if (safeClosestElement(safeActiveElement(), '.download-card')) return true;
      const focusedId = focusedDownloadIdRef.current;
      if (!focusedId || !(target instanceof Node)) return false;
      let card: Element | null = downloadCardElRef.current.get(focusedId) ?? null;
      if (!card || !safeIsConnected(card)) {
        card = liveCardForId(focusedId);
        if (card) downloadCardElRef.current.set(focusedId, card);
      }
      return safeContains(target, card);
    };
    const isRevealScrollFor = (id: string, target: EventTarget | null): boolean => {
      // Focus-caused only (AllWallpapersView parity): a recent focus
      // landing in THIS card, with no user scroll input for this card
      // since that landing (per-id user-scroll seq incl. keyboard, bumped
      // in awayIfOutside/onScrollKey below). A wheel/keyboard away
      // followed by its scroll event must keep its away record.
      const landingAt = downloadCardFocusLandingAtRef.current.get(id);
      const landingSeq = downloadCardFocusLandingSeqRef.current.get(id);
      if (landingAt === undefined || landingSeq === undefined) return false;
      if (Date.now() - landingAt > 1000) return false;
      if ((downloadUserScrollSeqByIdRef.current.get(id) ?? 0) > landingSeq) return false;
      const activeCard = safeClosestElement(safeActiveElement(), '.download-card');
      const activeCardId = safeGetAttribute(activeCard, 'data-workshop-id');
      if (activeCard && (activeCardId === id || activeCardId === null)) return true;
      if (!(target instanceof Node)) return false;
      let card: Element | null = downloadCardElRef.current.get(id) ?? null;
      if (!card || !safeIsConnected(card)) {
        card = liveCardForId(id);
        if (card) downloadCardElRef.current.set(id, card);
      }
      return safeContains(target, card);
    };
    const clearIfOutside = (event: Event) => {
      if (event.type === 'scroll' && isRevealScroll(event.target)) return;
      if (!insideCard(event.target)) {
        downloadHadFocusRef.current = false;
        focusedDownloadIdRef.current = null;
        downloadSettleHadFocusByIdRef.current.clear();
        return;
      }
      // A pointer PRESS inside a card (no focusin may follow for a press on
      // a non-focusable part, or in WKWebView) re-establishes the
      // had-focus/focused-id records and clears that card's stale away
      // entry (the Library twin's pointerdown-inside return). Wheel/touch
      // must NOT mint these records: merely scrolling with the cursor over
      // a card while focus sits on <body> would let a later completion
      // steal focus to search. (Wheel/touch OUTSIDE still clear above, and
      // awayIfOutside still reads an in-card wheel/touch as a return for
      // flights already tracking that card.)
      if (event.type === 'pointerdown') {
        const card = safeClosestElement(event.target, '.download-card');
        const id = safeGetAttribute(card, 'data-workshop-id');
        if (card && id) {
          downloadHadFocusRef.current = true;
          focusedDownloadIdRef.current = id;
          downloadCardElRef.current.set(id, card);
          downloadAwayByIdRef.current.delete(id);
          noteDownloadCardFocusLanding(id);
        }
      }
    };
    // Live-card resolution (mirroring AllWallpapersView): resolve the
    // event's own card root and refresh the captured element on identity
    // match, so a remounted card's in-card events read as inside rather
    // than away. A stale detached capture is live-resolved via the
    // current element ref / a `[data-workshop-id]` query BEFORE deciding.
    const insideCardFor = (id: string, target: EventTarget | null): boolean => {
      if (!(target instanceof Element)) return false;
      const card = safeClosestElement(target, '.download-card');
      if (card) {
        const cid = safeGetAttribute(card, 'data-workshop-id') ?? safeGetAttribute(card, 'data-download-id');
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
        // this flight's own card first — when one exists on this surface
        // the id-less event card is a different card, never inside; only
        // when no live card for this id exists at all does the
        // null-initiation fallback (no card captured) count it inside.
        const live = liveCardForId(id);
        if (live) { downloadCardElRef.current.set(id, live); return false; }
        return downloadCardElRef.current.get(id) == null;
      }
      let cardEl = downloadCardElRef.current.get(id);
      if (cardEl && !safeIsConnected(cardEl)) {
        const live = liveCardForId(id);
        if (live) { downloadCardElRef.current.set(id, live); cardEl = live; }
      }
      return safeIsConnected(cardEl) && safeContains(cardEl, target);
    };
    const awayIfOutside = (event: Event) => {
      for (const id of downloadInFlightRef.current) {
        const inside = insideCardFor(id, event.target);
        // User scroll input OUTSIDE this flight's card invalidates any
        // focus-landing reveal claim: the scroll that input produces
        // next is user-initiated, not focus-caused.
        if (!inside && (event.type === 'wheel' || event.type === 'touchmove' || event.type === 'pointerdown')) {
          downloadUserScrollSeqByIdRef.current.set(id, ++downloadRevealSeqRef.current);
        }
        // An event inside this flight's card is a RETURN: clear its stale
        // away record instead of leaving it set from an earlier move away.
        // A reveal scroll for this flight's card (above) is likewise not
        // an away move.
        if (inside) downloadAwayByIdRef.current.delete(id);
        else if (event.type === 'scroll' && isRevealScrollFor(id, event.target)) downloadAwayByIdRef.current.delete(id);
        else downloadAwayByIdRef.current.set(id, true);
      }
    };
    const onFocusIn = (event: Event) => {
      downloadHadFocusRef.current = insideCard(event.target);
      const card = safeClosestElement(event.target, '.download-card');
      focusedDownloadIdRef.current = safeGetAttribute(card, 'data-workshop-id');
      // Focus RETURNING to a card clears that card's stale away record
      // from a prior flight — without it, a later natural settle reads
      // the retained away flag and strands focus on <body>.
      if (focusedDownloadIdRef.current) {
        downloadAwayByIdRef.current.delete(focusedDownloadIdRef.current);
        downloadCardElRef.current.set(focusedDownloadIdRef.current, card);
        noteDownloadCardFocusLanding(focusedDownloadIdRef.current);
      }
    };
    const onScrollKey = (event: Event) => {
      const key = (event as KeyboardEvent).key;
      if (key !== 'ArrowLeft' && key !== 'ArrowRight' && key !== 'ArrowUp' && key !== 'ArrowDown'
        && key !== 'PageDown' && key !== 'PageUp' && key !== 'Home' && key !== 'End' && key !== ' ' && key !== 'Spacebar') return;
      // Keyboard scroll is user scroll input, like wheel/touch above:
      // bump the per-flight user-scroll seq so the scroll event it
      // produces next cannot pass the focus-landing reveal test and
      // delete the away record (AllWallpapersView parity) — for a flight
      // card focused (or its scroller focused/receiving the key), and
      // for the body-away path below.
      // Guarded activeElement/body reads, captured ONCE for this event: a
      // throwing document getter reads as "not body" (null) instead of
      // escaping the keyboard-scroll tracker, and every comparison below
      // (incl. the closing body-away gate) reuses these captures.
      const activeEl = safeActiveElement();
      const bodyEl = safeDocumentBody();
      const bodyAway = activeEl === bodyEl && bodyEl !== null && event.target === bodyEl;
      for (const id of downloadInFlightRef.current) {
        if (!bodyAway) {
          const activeCard = safeClosestElement(activeEl, '.download-card');
          const activeCardId = safeGetAttribute(activeCard, 'data-workshop-id') ?? safeGetAttribute(activeCard, 'data-download-id');
          const thisCardFocused = !!activeCard && (activeCardId === id || activeCardId === null);
          const targetInThisCard = insideCardFor(id, event.target);
          let scrollerHasCard = false;
          if (!thisCardFocused && !targetInThisCard) {
            let cardEl = downloadCardElRef.current.get(id) ?? null;
            if (!cardEl || !safeIsConnected(cardEl)) {
              cardEl = liveCardForId(id);
              if (cardEl) downloadCardElRef.current.set(id, cardEl);
            }
            const hasCard = (el: EventTarget | null): boolean => {
              try { return !!cardEl && el instanceof Node && el !== bodyEl && el.contains(cardEl); }
              catch { return false; }
            };
            scrollerHasCard = hasCard(event.target) || hasCard(activeEl as EventTarget | null);
          }
          if (!thisCardFocused && !targetInThisCard && !scrollerHasCard) continue;
        }
        downloadUserScrollSeqByIdRef.current.set(id, ++downloadRevealSeqRef.current);
      }
      if (activeEl !== bodyEl && event.target !== bodyEl) return;
      clearIfOutside(event);
      awayIfOutside(event);
    };
    document.addEventListener('pointerdown', clearIfOutside, true);
    document.addEventListener('pointerdown', awayIfOutside, true);
    document.addEventListener('wheel', clearIfOutside, true);
    document.addEventListener('wheel', awayIfOutside, true);
    // Touch-scroll / page-scroll away, like wheel (the Library gained
    // these in R19): ends had-focus recovery and cancels a flight's
    // recovery when the move outside happens via touch or scrollbar.
    document.addEventListener('touchmove', clearIfOutside, true);
    document.addEventListener('touchmove', awayIfOutside, true);
    document.addEventListener('scroll', clearIfOutside, true);
    document.addEventListener('scroll', awayIfOutside, true);
    document.addEventListener('keydown', onScrollKey, true);
    document.addEventListener('focusin', onFocusIn, true);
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
      document.removeEventListener('focusin', onFocusIn, true);
    };
  }, []);
  const beginDownloadFlight = useCallback((workshopId: string) => {
    downloadFlightGenRef.current.set(workshopId, (downloadFlightGenRef.current.get(workshopId) ?? 0) + 1);
    downloadDismissHandledGenRef.current.delete(workshopId);
    // Card lookup is best-effort (AllWallpapersView parity): even if
    // deriving/resolving the card throws (exotic id, hostile DOM), the
    // flight must still begin so the caller proceeds to mark
    // Cancelling/Retrying and run the backend action — a throwing lookup
    // must never strand the flight unregistered with no mark. The flight
    // registration below therefore stays OUTSIDE this try.
    try {
      const activeAtStart = document.activeElement;
      const derived = activeAtStart instanceof Element ? activeAtStart.closest('.download-card') : null;
      // Prefer the card the pointerdown tracker already captured for this id:
      // in WKWebView the initiating click never focuses, so the
      // activeElement-derived card is null (or a stale other card) and
      // overwriting with it would lose the pointerdown card (the null
      // fallback then reads EVERY card as inside this flight). Mirrors
      // AllWallpapersView's beginDownloadFlight. A stale detached capture
      // still enables the live-resolution refresh in insideCardFor.
      const existing = downloadCardElRef.current.get(workshopId) ?? null;
      // Only THIS card (or an id-less card) may be derived from the active
      // element — a dispatched activation for this id while focus sits in
      // ANOTHER card must not point this flight at that other card. A stale
      // detached capture live-resolves via the `[data-workshop-id]` query.
      const derivedId = derived?.getAttribute('data-workshop-id') ?? derived?.getAttribute('data-download-id') ?? null;
      const derivedForThis = derived && (derivedId === workshopId || derivedId === null) ? derived : null;
      const escaped = escapeCssAttributeValue(workshopId);
      const live = safeQuerySelector(`.download-card[data-workshop-id="${escaped}"], .download-card[data-download-id="${escaped}"]`);
      downloadCardElRef.current.set(workshopId,
        existing?.isConnected ? existing : (derivedForThis ?? live ?? existing));
    } catch { /* lookup failed: fall through to flight registration */ }
    downloadAwayByIdRef.current.delete(workshopId);
    downloadInFlightRef.current.add(workshopId);
  }, []);
  const endDownloadFlight = useCallback((workshopId: string) => {
    downloadInFlightRef.current.delete(workshopId);
    downloadCardElRef.current.delete(workshopId);
  }, []);
  const recoverFocus = useCallback((hadFocusAtInitiation?: boolean, workshopId?: string) => {
    if (hadFocusAtInitiation !== undefined && !hadFocusAtInitiation) return;
    // Settle-time snapshot (mirroring AllWallpapersView's recoverDownloadFocus):
    // re-establish the had-focus records at settle — the initiation capture
    // above is the snapshot, and a focusin-outside + blur before the settle
    // (the disable-drop itself) must not cancel this recovery. The frame
    // below rechecks the settle-time record: call sites end the flight
    // right after scheduling, so an away move between scheduling and the
    // frame never lands in the per-id away map — it only clears this
    // snapshot (via clearIfOutside in the tracker above).
    const settleKey = workshopId ?? '';
    downloadHadFocusRef.current = true;
    downloadSettleHadFocusByIdRef.current.set(settleKey, true);
    const clearMinted = () => {
      downloadSettleHadFocusByIdRef.current.delete(settleKey);
      if (workshopId === undefined || focusedDownloadIdRef.current === null || focusedDownloadIdRef.current === workshopId) {
        downloadHadFocusRef.current = false;
      }
    };
    requestAnimationFrame(() => {
      // Whole frame guarded with clearMinted in finally (AllWallpapersView
      // recoverDownloadFocus twin): a throwing frame read (away-map,
      // focus-recovery target, activeElement) must not strand this flight's
      // minted had-focus records to pair with a later unrelated settle.
      try {
      if (!downloadSettleHadFocusByIdRef.current.get(settleKey)) { clearMinted(); return; }
      downloadSettleHadFocusByIdRef.current.delete(settleKey);
      if (workshopId !== undefined && downloadAwayByIdRef.current.get(workshopId)) { clearMinted(); return; }
      // Consult the focused-id / other-in-flight records like the settle
      // effect below: this flight's late recovery must not yank focus to
      // search out from under ANOTHER download the user is still with
      // (its own settle owns that recovery). A focused id whose card is
      // no longer mounted is stale and does not block, and neither does a
      // merely-focused other card that is not itself in flight (Library
      // twin semantics): its focus was already lost to <body> (e.g. its
      // own Cancel unmounted on an error flip), so blocking on it would
      // strand THIS settle forever — only an other card that is itself
      // in flight and not away blocks.
      if (workshopId !== undefined) {
        let focusedId = focusedDownloadIdRef.current;
        if (focusedId && focusedId !== workshopId) {
          const escaped = escapeCssAttributeValue(focusedId);
          if (!safeQuerySelector(`.download-card[data-workshop-id="${escaped}"]`)) {
            focusedDownloadIdRef.current = null;
            focusedId = null;
          }
        }
        if (focusedId && focusedId !== workshopId
          && downloadInFlightRef.current.has(focusedId)
          && !downloadAwayByIdRef.current.get(focusedId)) { clearMinted(); return; }
        for (const other of downloadInFlightRef.current) {
          if (other !== workshopId && !downloadAwayByIdRef.current.get(other)) { clearMinted(); return; }
        }
      }
      if (safeFocusIsBody()) {
        if (!safeRecoverFocus()) safeFocusElement(safeQuerySelector<HTMLInputElement>('[aria-label="Search Workshop library"]'));
      }
      } finally {
        clearMinted();
      }
    });
  }, []);
  // A finished or cancelled card forgets its "Cancelling…" mark, so a new download starts clean.
  useEffect(() => {
    // Map guard + per-entry guarded state read: a null/non-object downloads
    // map (or a throwing entry/state getter for one id) reads as
    // not-downloading for that id instead of throwing the whole effect and
    // stranding every other id's Cancelling mark.
    const map: unknown = downloadsById;
    const mapRecord = map && typeof map === 'object' && !Array.isArray(map) ? map as Record<string, unknown> : null;
    let cancellingIds: string[] = [];
    try { cancellingIds = [...getCancellingDownloadsSnapshot()]; } catch { cancellingIds = []; }
    for (const id of cancellingIds) {
      let entryState: unknown;
      try {
        const entry: unknown = mapRecord ? mapRecord[id] : undefined;
        entryState = entry && typeof entry === 'object' ? (entry as { state?: unknown }).state : undefined;
      } catch { entryState = undefined; }
      if (entryState !== 'downloading') clearDownloadCancelling(id);
    }
  }, [downloadsById]);
  // A download card unmounting (dismissed, completed and pruned, or
  // removed) clears the focused-id record FOR THAT CARD: a stale id would
  // block a different card's settle recovery below. Runs before the
  // settle effect (declaration order) so the same commit's recovery
  // validates against the post-unmount records.
  const prevDownloadIdsRef = useRef<ReadonlySet<string>>(new Set());
  useEffect(() => {
    // Guarded map snapshot: only a plain non-array object map contributes
    // keys (a null/primitive/array map, or a throwing Object.keys on a
    // hostile proxy, snapshots as empty) instead of throwing the effect
    // and stranding every other id's cleanup below.
    const ids: ReadonlySet<string> = ((): ReadonlySet<string> => {
      try {
        const map: unknown = downloadsById;
        if (!map || typeof map !== 'object' || Array.isArray(map)) return new Set<string>();
        try { return new Set(Object.keys(map as Record<string, unknown>)); } catch { return new Set<string>(); }
      } catch { return new Set<string>(); }
    })();
    for (const id of prevDownloadIdsRef.current) {
      if (!ids.has(id)) {
        if (focusedDownloadIdRef.current === id) focusedDownloadIdRef.current = null;
        // Keep the captured card element while this download's flight is
        // active: deleting it mid-flight defeats insideCardFor's
        // live-resolution (a remounted card's events would then read as
        // "inside" via the null fallback, on ANY card). The flight's own
        // endDownloadFlight cleanup deletes it once the flight settles.
        if (!downloadInFlightRef.current.has(id)) downloadCardElRef.current.delete(id);
      }
    }
    prevDownloadIdsRef.current = ids;
  }, [downloadsById]);
  // A download state flip swaps Cancel for Retry/Dismiss (or removes the card):
  // recover focus lost to <body> the same way the Library does.
  const prevDownloadsRef = useRef<Record<string, { state: unknown }>>({});
  useEffect(() => {
    const prev = prevDownloadsRef.current;
    // Null-entry/missing-map guards: a corrupt downloadsById (null/non-object
    // map, or null/throwing entry, current or previous) reads as a state of
    // undefined — `prev[id].state` on a null previous entry must not throw
    // here, and one throwing entry getter must not abort the whole settle
    // scan (per-entry guarded reads + map guards on both sides).
    const stateOfDownload = (map: unknown, id: string): unknown => {
      try {
        if (!map || typeof map !== 'object' || Array.isArray(map)) return undefined;
        const entry: unknown = (map as Record<string, unknown>)[id];
        return entry && typeof entry === 'object' ? (entry as { state?: unknown }).state : undefined;
      } catch { return undefined; }
    };
    const prevKeys: string[] = (() => {
      try {
        return prev && typeof prev === 'object' && !Array.isArray(prev) ? Object.keys(prev as Record<string, unknown>) : [];
      } catch { return []; }
    })();
    // SINGLE-READ current snapshot, reused for BOTH the settling scan and
    // the retained previous-map below: each entry's state is read ONCE
    // into a plain `{ state }` copy (per-entry guarded; a non-object/array
    // map snapshots as empty). Re-reading `downloadsById` for the scan and
    // again for the snapshot gave a changing getter two different values
    // for one commit (scan vs. retained), and retaining the live map would
    // read MUTATED values next commit, pairing the scan against itself.
    const currentSnapshot: Record<string, { state: unknown }> = ((): Record<string, { state: unknown }> => {
      const out: Record<string, { state: unknown }> = {};
      try {
        const map: unknown = downloadsById;
        if (!map || typeof map !== 'object' || Array.isArray(map)) return out;
        let keys: string[] = [];
        try { keys = Object.keys(map as Record<string, unknown>); } catch { return out; }
        for (const id of keys) {
          let st: unknown;
          try {
            const entry: unknown = (map as Record<string, unknown>)[id];
            st = entry && typeof entry === 'object' ? (entry as { state?: unknown }).state : undefined;
          } catch { st = undefined; }
          out[id] = { state: st };
        }
      } catch { /* keep the collected prefix */ }
      return out;
    })();
    const stateOfSnapshot = (snap: Record<string, { state: unknown }>, id: string): unknown => {
      try { return snap[id]?.state; } catch { return undefined; }
    };
    const settlingIds = prevKeys.filter((id) => stateOfSnapshot(currentSnapshot, id) !== stateOfDownload(prev, id));
    prevDownloadsRef.current = currentSnapshot;
    // Only reclaim focus lost FROM a download card (had-focus record above,
    // cleared on any move away): a background settle while the user keyboard-
    // scrolls (focus on <body>) must not yank focus to search. And only for
    // the SETTLING download itself: its per-id away record must be clear,
    // focus must last have been in ITS card, and no other in-flight
    // download the user is still with may be mid-flight — card A's removal
    // while card B's cancel is in flight must not yank focus to search
    // (B's own settle owns that recovery).
    const eligible = settlingIds.some((id) => {
      if (downloadAwayByIdRef.current.get(id)) return false;
      let focusedId = focusedDownloadIdRef.current;
      // Validate the focused id is still MOUNTED: a completed/gone card
      // has no element in the document, and its stale id must not block
      // another flight's recovery (the unmount cleanup above normally
      // clears it, but a settle in the same commit as the unmount — or a
      // completed entry still in the map — must not pair with it). A
      // still-mounted OTHER card is a genuine different-flight focus and
      // keeps blocking, via the check below.
      if (focusedId && focusedId !== id) {
        const escaped = escapeCssAttributeValue(focusedId);
        // Non-object map guard: `focusedId in downloadsById` throws on a
        // null/primitive (string/number) map — only an object/function map
        // can contain the id; a throwing `in`/query reads as not mounted.
        const mounted = ((): boolean => {
          try {
            const map: unknown = downloadsById;
            if (!map || (typeof map !== 'object' && typeof map !== 'function')) return false;
            return focusedId in (map as Record<string, unknown>)
              && !!safeQuerySelector(`.download-card[data-workshop-id="${escaped}"]`);
          } catch { return false; }
        })();
        if (!mounted) { focusedDownloadIdRef.current = null; focusedId = null; }
      }
      if (focusedId && focusedId !== id) return false;
      for (const other of downloadInFlightRef.current) {
        if (!settlingIds.includes(other) && !downloadAwayByIdRef.current.get(other)) return false;
      }
      return true;
    });
    if (eligible && downloadHadFocusRef.current && safeFocusIsBody()) {
      downloadHadFocusRef.current = false;
      focusedDownloadIdRef.current = null;
      if (!safeRecoverFocus()) safeFocusElement(safeQuerySelector<HTMLInputElement>('[aria-label="Search Workshop library"]'));
    }
  }, [downloadsById]);
  // Live download cards: ONLY downloading/error are live — a cancelled (or
  // unknown-state) entry is terminal and must not render a live Cancel/
  // Retry card. Plain per-entry snapshots (id/title/state/error/percent
  // each read once, strings type-guarded): a null/foreign entry, a throwing
  // getter, a non-string title/error (a throwing React child), or a
  // duplicate workshopId degrades/skips per entry instead of throwing the
  // render or showing "[object Object]".
  const active: Array<{ workshopId: string; title: string; state: 'downloading' | 'error'; error: string; progressPercent: number }> = (() => {
    const out: Array<{ workshopId: string; title: string; state: 'downloading' | 'error'; error: string; progressPercent: number }> = [];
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
        if (!raw || typeof raw !== 'object' || Array.isArray(raw)) continue;
        const entry = raw as Record<string, unknown>;
        const readField = (field: string): unknown => {
          try { return entry[field]; } catch { return undefined; }
        };
        const state: unknown = readField('state');
        if (state !== 'downloading' && state !== 'error') continue;
        const workshopId: unknown = readField('workshopId');
        if (typeof workshopId !== 'string' || !workshopId || seen.has(workshopId)) continue;
        seen.add(workshopId);
        const title: unknown = readField('title');
        const error: unknown = readField('error');
        const pct: unknown = readField('progressPercent');
        out.push({
          workshopId,
          title: typeof title === 'string' ? title : '',
          state,
          error: typeof error === 'string' ? error : '',
          progressPercent: typeof pct === 'number' && Number.isFinite(pct) ? Math.max(0, Math.min(100, pct)) : 0,
        });
      } catch { /* skip this entry */ }
    }
    return out;
  })();
  // Had-focus at activation, ground-truthed like the Library's dismiss
  // twin: the global downloadHadFocusRef alone is cleared by the away
  // tracker on a wheel/scroll even while the button stays focused, so a
  // click/Enter captured from it alone reads false and recoverFocus
  // early-returns, stranding focus on <body>. The active element inside
  // ANY download card at click time is proof regardless of that record
  // (the dismiss twin's any-card check — requiring THIS card strands the
  // recovery when focus sits in another card at a dispatched activation);
  // the pointerdown/focus record for this card covers WKWebView clicks
  // that never focus. Establishing the record here also lets the away
  // tracker cancel recovery on any genuine move away during the flight.
  // Focused-id / card-element establishment stays this-card-scoped: an
  // activation for this id while focus sits in another card mints the
  // had-focus boolean but must NOT overwrite the focused id (that card's
  // own flight still owns it) nor point this flight's captured element at
  // the other card — and when that other card is itself in flight (and
  // not away), this initiation does not mint at all: the other flight
  // owns the coming recovery. The captured element is refreshed from
  // THIS card's live element either way.
  const hadFocusInDownloadCardAtActivation = (workshopId: string): boolean => {
    // Guarded whole-body: a hostile DOM / throwing closest/getAttribute /
    // selector escape must read as "no focus proof" (false) instead of
    // escaping the caller before beginDownloadFlight can register the
    // flight (stranding cancel/retry/dismiss with no mark and no action).
    // Recorded had-focus proof FIRST, before any activeElement read: a
    // throwing document.activeElement getter must not discard an already
    // recorded this-card focus proof (it returns true below without ever
    // reading the active element; only the card-element refresh, itself
    // guarded, still runs).
    let recordedForThisCard = false;
    try {
      recordedForThisCard = !!downloadHadFocusRef.current && focusedDownloadIdRef.current === workshopId;
    } catch { recordedForThisCard = false; }
    if (recordedForThisCard) {
      downloadHadFocusRef.current = true;
      focusedDownloadIdRef.current = workshopId;
      try {
        const escaped = escapeCssAttributeValue(workshopId);
        const live = safeQuerySelector(`.download-card[data-workshop-id="${escaped}"], .download-card[data-download-id="${escaped}"]`);
        if (live) downloadCardElRef.current.set(workshopId, live);
      } catch { /* card refresh is best-effort */ }
      return true;
    }
    try {
      const activeCard = safeClosestElement(safeActiveElement(), '.download-card');
      const activeCardId = safeGetAttribute(activeCard, 'data-workshop-id') ?? safeGetAttribute(activeCard, 'data-download-id');
      const insideThisCard = !!activeCard && (activeCardId === workshopId || activeCardId === null);
      const refreshThisCardEl = () => {
        if (insideThisCard && activeCard) {
          downloadCardElRef.current.set(workshopId, activeCard);
          return;
        }
        const escaped = escapeCssAttributeValue(workshopId);
        const live = safeQuerySelector(`.download-card[data-workshop-id="${escaped}"], .download-card[data-download-id="${escaped}"]`);
        if (live) downloadCardElRef.current.set(workshopId, live);
      };
      if (insideThisCard || recordedForThisCard) {
        downloadHadFocusRef.current = true;
        focusedDownloadIdRef.current = workshopId;
        refreshThisCardEl();
        return true;
      }
      if (activeCard) {
        refreshThisCardEl();
        if (activeCardId && downloadInFlightRef.current.has(activeCardId) && !downloadAwayByIdRef.current.get(activeCardId)) return false;
        downloadHadFocusRef.current = true;
        return true;
      }
      return false;
    } catch {
      return false;
    }
  };
  const cancel = (workshopId: string) => {
    if (isDownloadCancelling(workshopId)) return;
    const hadFocusAtInitiation = hadFocusInDownloadCardAtActivation(workshopId);
    // A retry flight for this download may already be tracked here (the
    // retry makes progress, the card swaps to downloading and its Cancel
    // shows while the retry promise is still pending): the cancel shares
    // that flight record, so beginning a fresh one must not erase its
    // recorded away state.
    const retryFlightShared = downloadInFlightRef.current.has(workshopId) && isDownloadRetrying(workshopId);
    if (!retryFlightShared) beginDownloadFlight(workshopId);
    markDownloadCancelling(workshopId);
    const clear = () => clearDownloadCancelling(workshopId);
    // The cancel settle must not end a flight a still-pending retry owns:
    // away moves after the ack would stop being recorded, and the retry
    // settle would then steal focus back. The retry's own settle ends it.
    // Dismiss handled this settle while the cancel was pending (it bumps
    // the flight generation): suppress the late toast/recovery instead of
    // re-minting a recovery snapshot that steals focus again.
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
    // Promise-normalize the invoke (synchronous call preserved): a
    // synchronous throw must land in the catch below (clear + toast +
    // recover + end flight) instead of escaping the click with the
    // Cancelling… mark stranded.
    let cancelPromise: Promise<boolean>;
    try { cancelPromise = Promise.resolve(cancelWorkshopDownload(workshopId)); }
    catch (err) { cancelPromise = Promise.reject(err); }
    void cancelPromise
      .then((found) => {
        if (found) {
          // A cancel begun DURING a retry shared that retry's flight
          // (retryFlightShared), so this settle defers the flight-end to
          // the retry below. It must clear the cancelling mark ITSELF
          // (generation-guarded like the legs below: a dismiss that
          // handled this settle owns any newer mark): leaving the mark
          // for the downloadsById effect lets the retry settle read
          // cancelBegunDuringRetry and defer BACK to this already-settled
          // cancel, stranding the shared flight (and the mark) forever
          // when no downloads change follows. An ordinary (non-retry)
          // cancel keeps the mark until the cancelled progress lands.
          if (retryFlightShared && !dismissHandledThisSettle()) clear();
          endFlightUnlessRetrying(); return;
        }
        // Generation guard BEFORE clear(): a late first-cancel settling after
        // a newer flight marked cancelling again must not remove that new
        // mark (which would re-enable Cancel for a duplicate cancel).
        if (dismissHandledThisSettle()) { endFlightUnlessRetrying(); return; }
        clear();
        toast.info('That download is not running yet. Try again in a moment.');
        recoverFocus(hadFocusAtInitiation, workshopId);
        endFlightUnlessRetrying();
      })
      .catch((e) => {
        // Same guard-before-clear ordering as the found leg above.
        if (dismissHandledThisSettle()) { endFlightUnlessRetrying(); return; }
        clear();
        toast.error(e, 'Could not cancel the download');
        recoverFocus(hadFocusAtInitiation, workshopId);
        endFlightUnlessRetrying();
      });
  };
  const dismiss = (workshopId: string) => {
    const hadFocusAtInitiation = hadFocusInDownloadCardAtActivation(workshopId);
    // A flight tracked for this id is owned by a still-pending settle
    // (a cancel whose download failed underneath it, or a retry): the
    // cancelling mark alone is not proof, since the error flip clears
    // it while the cancel promise is still pending. Like cancel/retry,
    // don't begin a fresh flight over it (that would erase its away
    // record) and don't end it from here — its settle ends it. Bump the
    // flight generation instead, so that late settle knows this dismiss
    // already handled it and suppresses its toast/recovery.
    const sharedFlight = downloadInFlightRef.current.has(workshopId);
    const handledGen = (downloadFlightGenRef.current.get(workshopId) ?? 0) + 1;
    downloadFlightGenRef.current.set(workshopId, handledGen);
    downloadDismissHandledGenRef.current.set(workshopId, handledGen);
    if (!sharedFlight) beginDownloadFlight(workshopId);
    try { dismissDownload(workshopId); }
    catch { /* guarded: cleanup in finally must still run without the throw escaping */ }
    finally {
      recoverFocus(hadFocusAtInitiation, workshopId);
      if (!sharedFlight) endDownloadFlight(workshopId);
    }
  };
  if (active.length === 0) return null;
  return (
    <>
      <SectionTitle>Downloads</SectionTitle>
      {active.map((d) => (
        <div key={d.workshopId} className="card download-card" data-workshop-id={d.workshopId}>
          <div className="download-row">
            <span>{d.title}</span>
            <span>{d.state === 'error' ? 'Failed' : `${Math.max(0, Math.min(100, Math.round(d.progressPercent) || 0))}%`}</span>
          </div>
          {d.state === 'error' ? (
            <>
              <div className="download-error">{d.error}</div>
              <div className="download-actions">
                <button type="button" className="button" disabled={retrying.has(d.workshopId)} aria-label={`Retry download: ${d.title}`} aria-busy={retrying.has(d.workshopId)} onClick={() => {
                  if (isDownloadRetrying(d.workshopId)) return;
                  const hadFocusAtInitiation = hadFocusInDownloadCardAtActivation(d.workshopId);
                  // Symmetric with cancel above: a still-tracked cancelling
                  // flight for this id owns the away record — don't erase it
                  // by beginning a fresh flight, and don't end the flight
                  // from this settle while the cancel is still pending.
                  const cancelFlightShared = downloadInFlightRef.current.has(d.workshopId) && isDownloadCancelling(d.workshopId);
                  // Snapshot the cancelling mark at retry start: a cancel
                  // begun DURING this retry (the card swaps to downloading
                  // and its Cancel shows while the retry promise is still
                  // pending) owns the mark/flight at settle — this settle
                  // must not clear either (see the finally below).
                  const cancellingAtRetryStart = isDownloadCancelling(d.workshopId);
                  if (!cancelFlightShared) beginDownloadFlight(d.workshopId);
                  markDownloadRetrying(d.workshopId);
                  // Same generation guard as cancel: a dismiss that handled
                  // this settle already recovered focus — don't re-mint it.
                  const flightGen = downloadFlightGenRef.current.get(d.workshopId) ?? 0;
                  // Record this retry as the shared mark's owner: a later
                  // cancel begun in a fresh instance bumps the shared
                  // generation past this flight, and this settle must
                  // still be able to clear the mark (below) when no newer
                  // retry has claimed ownership in the meantime.
                  sharedDownloadRetryOwnerGen.set(d.workshopId, flightGen);
                  // Keep the failed card until the retry makes progress (or fails again):
                  // the store replaces it with the downloading state on the first progress event.
                  // Promise-normalize (synchronous call preserved): a
                  // synchronous throw must route into catch/finally below
                  // instead of escaping with the Retrying… mark stranded.
                  let retryPromise: Promise<void>;
                  try { retryPromise = Promise.resolve(downloadWorkshopItem(d.workshopId)); }
                  catch (err) { retryPromise = Promise.reject(err); }
                  void retryPromise
                    .catch((e) => {
                      // Generation check like the cancel legs: a retry whose
                      // flight was dismissed/superseded while pending (the
                      // dismiss bumped the generation, or a newer flight
                      // claimed it) must not toast over that settlement.
                      let genNow = flightGen;
                      try { genNow = downloadFlightGenRef.current.get(d.workshopId) ?? 0; } catch { genNow = flightGen; }
                      if (genNow !== flightGen) return;
                      let cancelledMsg = false;
                      try { cancelledMsg = isCancelMessage(e); } catch { cancelledMsg = false; }
                      if (!cancelledMsg) toast.error(e, 'Download failed');
                    })
                    .finally(() => {
                      const genNow = downloadFlightGenRef.current.get(d.workshopId) ?? 0;
                      const ownsFlight = genNow === flightGen
                        || genNow === downloadDismissHandledGenRef.current.get(d.workshopId);
                      // Generation guard BEFORE clear (like the cancel
                      // legs above): a late retry settling after a dismiss
                      // + a newer flight must not remove the new flight's
                      // retrying mark. But generation-foreign alone must
                      // not strand the shared mark: when this flight was
                      // superseded by a cancel begun in a fresh instance
                      // (its empty in-flight set missed the shared retry
                      // flight, so begin bumped the shared generation),
                      // this retry still owned the mark and no newer retry
                      // has claimed it (owner still == this flight, or the
                      // superseding flight is a cancelling one) — clear it.
                      const retryOwnerGen = sharedDownloadRetryOwnerGen.get(d.workshopId);
                      const supersededByCancel = genNow !== flightGen
                        && isDownloadCancelling(d.workshopId)
                        && (retryOwnerGen === flightGen || retryOwnerGen === undefined);
                      if (ownsFlight || retryOwnerGen === flightGen || supersededByCancel) {
                        clearDownloadRetrying(d.workshopId);
                        if (retryOwnerGen === flightGen) sharedDownloadRetryOwnerGen.delete(d.workshopId);
                      }
                      if (genNow === flightGen) {
                        recoverFocus(hadFocusAtInitiation, d.workshopId);
                      }
                      // Mutual-deferral guard (AllWallpapersView parity): when
                      // THIS settle owns the flight, clear the cancelling mark
                      // synchronously BEFORE the end-flight check below. The
                      // cancel settle (found-running) defers its flight-end
                      // to this retry while the retrying mark stands, and its
                      // cancelling mark is normally cleared by the
                      // downloadsById effect — but a retry that rejects before
                      // that effect fires (no state change, or the view
                      // unmounted) would then defer to a cancel that already
                      // settled, stranding the shared in-flight record (and
                      // the "Cancelling…" mark) forever. Owning the flight
                      // (generation unchanged, or the dismiss-handled
                      // generation) means no newer flight owns that mark, so
                      // this settle ends the shared record itself; a
                      // superseded settle (ownsFlight false) leaves both the
                      // mark and the flight to the newer cancel, as before.
                      const cancelBegunDuringRetry = !cancellingAtRetryStart && isDownloadCancelling(d.workshopId);
                      if (ownsFlight && !cancelBegunDuringRetry) clearDownloadCancelling(d.workshopId);
                      if (!isDownloadCancelling(d.workshopId) && ownsFlight && !cancelBegunDuringRetry) endDownloadFlight(d.workshopId);
                    });
                }}>{retrying.has(d.workshopId) ? 'Retrying…' : 'Retry'}</button>
                <button type="button" className="button" disabled={retrying.has(d.workshopId)} aria-label={`Dismiss download: ${d.title}`} onClick={() => dismiss(d.workshopId)}>Dismiss</button>
              </div>
            </>
          ) : (
            <>
              <div className="progress" role="progressbar" aria-label={`Downloading ${d.title}`}
                aria-valuemin={0} aria-valuemax={100} aria-valuenow={Math.max(0, Math.min(100, Math.round(d.progressPercent) || 0))}>
                <div style={{ width: `${Math.max(0, Math.min(100, d.progressPercent) || 0)}%` }} />
              </div>
              <div className="download-actions">
                <button type="button" className="button" disabled={cancelling.has(d.workshopId)} aria-label={`Cancel download: ${d.title}`} onClick={() => cancel(d.workshopId)}>{cancelling.has(d.workshopId) ? 'Cancelling…' : 'Cancel'}</button>
              </div>
            </>
          )}
        </div>
      ))}
    </>
  );
};

/** Library-refresh syncing lives in a shared module registry (like the
 *  cancelling marks in WallpaperCard): the Installed view unmounts when
 *  the user leaves the Workshop tab mid-scan, and a mount-local flag
 *  would remount enabled — a second click fires a concurrent duplicate
 *  scan (and a duplicate toast) while the first is still running. */
let sharedSyncing = false;
const syncingListeners = new Set<() => void>();
const setSharedSyncing = (value: boolean): void => {
  if (sharedSyncing === value) return;
  sharedSyncing = value;
  // Per-listener guarded: one throwing subscriber must not break the
  // others (or escape into runSync's claim, stranding its flight).
  syncingListeners.forEach((listener) => { try { listener(); } catch { /* guarded */ } });
};
const subscribeSharedSyncing = (listener: () => void): (() => void) => {
  syncingListeners.add(listener);
  return () => { syncingListeners.delete(listener); };
};
const useSharedSyncing = (): boolean =>
  useSyncExternalStore(subscribeSharedSyncing, () => sharedSyncing, () => false);

/** Load-retry flight is MODULE-shared (like the syncing flag above): the
 *  Installed view unmounts when the user leaves the Workshop tab (or its
 *  parent remounts) mid-refresh, and a mount-local in-flight ref/seq would
 *  remount enabled — a second click fires a concurrent duplicate
 *  `refreshAll` and overwrites the initiation snapshot. The shared seq
 *  also keeps a superseded flight's reject from clearing a newer flight's
 *  initiation refs across mounts. */
let sharedLoadRetrying = false;
let sharedLoadRetryInFlight = false;
let sharedLoadRetrySeq = 0;
const loadRetryingListeners = new Set<() => void>();
const setSharedLoadRetrying = (value: boolean): void => {
  if (sharedLoadRetrying === value) return;
  sharedLoadRetrying = value;
  loadRetryingListeners.forEach((listener) => { try { listener(); } catch { /* guarded */ } });
};
const subscribeSharedLoadRetrying = (listener: () => void): (() => void) => {
  loadRetryingListeners.add(listener);
  return () => { loadRetryingListeners.delete(listener); };
};
const useSharedLoadRetrying = (): boolean =>
  useSyncExternalStore(subscribeSharedLoadRetrying, () => sharedLoadRetrying, () => false);

const InstalledWorkshopView: React.FC<{ onBrowse: () => void; onOpenDetails: () => void; active?: boolean }> = ({ onBrowse, onOpenDetails, active = true }) => {
  const wallpapers = useAppStore((s) => s.wallpapers);
  const loaded = useAppStore((s) => s.loaded);
  const loadFailed = useAppStore((s) => s.loadFailed);
  const selectedMonitorId = useAppStore((s) => s.selectedMonitorId);
  const monitors = useAppStore((s) => s.monitors);
  const selectWallpaper = useAppStore((s) => s.selectWallpaper);
  const applyMonitorSource = useAppStore((s) => s.applyMonitorSource);
  const syncLocalSteamFolders = useAppStore((s) => s.syncLocalSteamFolders);
  const setWallpaperFavorite = useAppStore((s) => s.setWallpaperFavorite);
  const refreshAll = useAppStore((s) => s.refreshAll);

  const [filter, setFilter] = useState<WorkshopFilter>('all');
  const [query, setQuery] = useState('');
  const syncing = useSharedSyncing();
  const setSyncing = setSharedSyncing;
  const [applyingId, setApplyingId] = useState<string | null>(null);
  // Newest-click-wins apply seq: a click while another apply is in flight
  // supersedes it (the store's per-monitor seq guards the landing), so only
  // the newest click may toast — an older settle must not speak over it.
  const applySeqRef = useRef(0);
  // Per-id applying flight seq: an id-match alone is not ownership — in
  // an A→B→A rapid sequence the first A flight settling after the
  // second A started would clear the second A's applying state.
  const applyingSeqByIdRef = useRef(new Map<string, number>());
  const searchRef = useRef<HTMLInputElement>(null);
  // Both tab contents stay mounted (hidden) once visited: while Installed is hidden its
  // search box must not answer "/" — pass an empty ref until this tab is the active one.
  const inactiveSlashRef = useRef<HTMLInputElement>(null);
  useSlashToFocus(active ? searchRef : inactiveSlashRef);

  // Guarded installed-render snapshots: a non-array wallpapers/monitors
  // list (or a hostile iterator) degrades to empty instead of throwing
  // `.filter`/`.find` in render; per-entry fields are read once below.
  const safeWallpapers: WallpaperItem[] = (() => {
    try { return Array.isArray(wallpapers) ? wallpapers : []; } catch { return []; }
  })();
  const items = useMemo(() => filterWorkshopItems(safeWallpapers, filter, query), [safeWallpapers, filter, query]);
  const workshopCount = useMemo(() => {
    // Whole-iteration guard: a hostile array (throwing filter/iterator)
    // counts as 0 instead of throwing the render.
    try {
      return safeWallpapers.filter((w) => {
        try {
          if (!w || typeof w !== 'object') return false;
          const type: unknown = (w as { type?: unknown }).type;
          const workshopId: unknown = (w as { workshopId?: unknown }).workshopId;
          const wallpaperId: unknown = (w as { wallpaperId?: unknown }).wallpaperId;
          // Renderable-valid only (renderItems parity): an entry with no usable
          // string wallpaperId renders no card, so counting it would pose a
          // summary/banner/empty-state count over an empty grid.
          return canonicalWorkshopWallpaperType(type) !== 'photo' && typeof workshopId === 'string' && !!workshopId
            && typeof wallpaperId === 'string' && !!wallpaperId;
        } catch { return false; }
      }).length;
    } catch { return 0; }
  }, [safeWallpapers]);
  const safeMonitors: unknown[] = (() => {
    try { return Array.isArray(monitors) ? monitors : []; } catch { return []; }
  })();
  // Active-monitor snapshot: monitorId/activeSource read ONCE (plain
  // fields), so a throwing/changing getter can neither throw the render
  // nor make the canApply/active derivations disagree.
  const activeMonitorSnapshot = ((): { monitorId: string | null; activeSource: { kind: string; wallpaperId?: string; playlistId?: string } | undefined } => {
    let found: unknown;
    // Single-read monitorId: the id captured during the scan IS the
    // snapshot's monitorId — the found entry is never re-read, so a
    // getter that flips/throws on a second read cannot make the scan
    // verdict and the snapshot disagree.
    let foundMonitorId: string | null = null;
    try {
      for (const m of safeMonitors) {
        try {
          if (!m || typeof m !== 'object') continue;
          const mid: unknown = (m as { monitorId?: unknown }).monitorId;
          if (mid === selectedMonitorId) {
            found = m;
            foundMonitorId = typeof mid === 'string' && mid ? mid : null;
            break;
          }
          if (found === undefined) {
            found = m;
            foundMonitorId = typeof mid === 'string' && mid ? mid : null;
          }
        } catch { /* skip this entry */ }
      }
    } catch { /* hostile iteration: keep the entry captured so far */ }
    if (!found || typeof found !== 'object') return { monitorId: null, activeSource: undefined };
    const monitorId: string | null = foundMonitorId;
    let activeSource: { kind: string; wallpaperId?: string; playlistId?: string } | undefined;
    try {
      const src: unknown = (found as { activeSource?: unknown }).activeSource;
      if (src && typeof src === 'object' && !Array.isArray(src)) {
        const kind: unknown = (src as { kind?: unknown }).kind;
        if (typeof kind === 'string' && kind) {
          const wid: unknown = (src as { wallpaperId?: unknown }).wallpaperId;
          const pid: unknown = (src as { playlistId?: unknown }).playlistId;
          activeSource = {
            kind,
            ...(typeof wid === 'string' ? { wallpaperId: wid } : {}),
            ...(typeof pid === 'string' ? { playlistId: pid } : {}),
          };
        }
      }
    } catch { activeSource = undefined; }
    return { monitorId, activeSource };
  })();
  const activeMonitorId = activeMonitorSnapshot.monitorId;
  const activeSource = activeMonitorSnapshot.activeSource;
  // Plain per-item render snapshots: fields read ONCE into plain values,
  // entries without a usable string wallpaperId skipped (they cannot key
  // or render a card) — a hostile item can neither throw the grid render
  // nor feed a non-string child into WallpaperCard.
  const renderItems = useMemo(() => items.flatMap((w) => {
    try {
      if (!w || typeof w !== 'object') return [];
      const entry = w as unknown as Record<string, unknown>;
      const readField = (field: string): unknown => {
        try { return entry[field]; } catch { return undefined; }
      };
      const wallpaperId: unknown = readField('wallpaperId');
      if (typeof wallpaperId !== 'string' || !wallpaperId) return [];
      const title: unknown = readField('title');
      const workshopId: unknown = readField('workshopId');
      const previewPath: unknown = readField('previewPath');
      const bytes: unknown = readField('bytes');
      const installDir: unknown = readField('installDir');
      return [{
        wallpaperId,
        workshopId: typeof workshopId === 'string' ? workshopId : undefined,
        title: typeof title === 'string' ? title : '',
        type: readField('type'),
        previewPath: typeof previewPath === 'string' ? previewPath : undefined,
        bytes: typeof bytes === 'number' && Number.isFinite(bytes) ? bytes : 0,
        installDir: typeof installDir === 'string' ? installDir : '',
        windowsOnly: readField('windowsOnly') === true,
        audioReactive: readField('audioReactive') === true,
        isFavorite: readField('isFavorite') === true,
      } as unknown as WallpaperItem];
    } catch { return []; }
  }), [items]);

  const syncBtnRef = useRef<HTMLButtonElement>(null);
  const syncHadFocusRef = useRef(false);
  // WKWebView mouse presses never focus the Refresh button, so a pointerdown
  // inside it mints this record (like the Downloads tracker): runSync ORs it
  // with the activeElement test instead of stranding the settle on <body>.
  const syncPointerHadFocusRef = useRef(false);
  const syncAwayRef = useRef(false);
  const syncInFlightRef = useRef(false);
  const loadRetryHadFocusRef = useRef(false);
  // Initiation snapshot for the load-retry readers below: captured at the
  // Retry click (had-focus at activation, like the Downloads recoveries),
  // because the live record above is cleared by the tracker's focusin-outside
  // handling — and a focusin+blur is how a focused control's disable-drop /
  // unmount-drop is experienced, so judging by the live record alone strands
  // focus on <body>. Genuine away moves (pointer/wheel/touch/scroll/keyboard
  // scroll) still clear the snapshot in the tracker; focusin does not.
  const loadRetryInitiationHadFocusRef = useRef(false);
  // Load-retry flight ownership: the Retry buttons stay disabled while a
  // refreshAll flight is running (a second click must not fire a concurrent
  // duplicate refresh or overwrite the initiation snapshot), and a flight's
  // reject may clear the initiation refs ONLY if it still owns them — a
  // late reject from a superseded flight must not erase a newer flight's
  // snapshot (which its settle recovery reads).
  const loadRetrying = useSharedLoadRetrying();
  const setLoadRetrying = setSharedLoadRetrying;
  const onLoadRetry = (event: React.MouseEvent<HTMLButtonElement>) => {
    // Synchronous in-flight guard (module-shared, not mount-local — see
    // the registry above): a second activation in the same tick, before
    // the disabled render lands, or from a remount while a flight from
    // the previous mount is still running, must not fire a duplicate.
    if (loadRetrying || sharedLoadRetryInFlight) return;
    // Guarded initiation reads BEFORE the in-flight claim: a throwing
    // `currentTarget`/`activeElement` read must not strand
    // sharedLoadRetryInFlight=true with no flight following it (every
    // Retry would stay disabled forever). The button/had-focus snapshot
    // is taken first, guarded per read; only then is the flight claimed.
    const retryButton: HTMLButtonElement | null = (() => {
      try { return event.currentTarget ?? null; } catch { return null; }
    })();
    let hadFocusAtInitiation = false;
    try { hadFocusAtInitiation = document.activeElement === retryButton; } catch { hadFocusAtInitiation = false; }
    try { hadFocusAtInitiation = hadFocusAtInitiation || !!loadRetryHadFocusRef.current; } catch { /* keep the activeElement verdict */ }
    sharedLoadRetryInFlight = true;
    const flight = ++sharedLoadRetrySeq;
    loadRetryHadFocusRef.current = hadFocusAtInitiation;
    loadRetryInitiationHadFocusRef.current = hadFocusAtInitiation;
    setLoadRetrying(true);
    let rejected = false;
    let refreshPromise: Promise<void>;
    try { refreshPromise = Promise.resolve(refreshAll()); } catch (err) { refreshPromise = Promise.reject(err); }
    void refreshPromise
      .catch(() => { rejected = true; })
      .finally(() => {
        if (sharedLoadRetrySeq !== flight) return;
        sharedLoadRetryInFlight = false;
        setLoadRetrying(false);
        // Resolved-but-blocked: refreshAll RESOLVED yet the load still
        // failed (live loadFailed stands — a dropped/failed refresh that
        // resolves without landing) leaves the Retry block mounted and
        // re-enabled with focus stranded on <body>. Treat it exactly like
        // the rejected path below (refocus + clear the records); only a
        // landed success (loadFailed cleared, block unmounted) leaves the
        // records for the successor effects above.
        const stillFailed = (() => {
          // Truthiness parity with the render (`loadFailed && …`): a
          // truthy non-boolean loadFailed still shows the Retry block,
          // so the settle must judge it failed too — === true would
          // strand focus on <body> over the re-enabled Retry.
          try {
            const raw: unknown = useAppStore.getState().loadFailed;
            return !!raw;
          } catch { return false; }
        })();
        if (!rejected && !stillFailed) return;
        // Disabled-now focus recovery on rejection: disabling the focused
        // Retry dropped its focus to <body>. Success unmounts the block
        // (the effects above reclaim to search), but a REJECTED retry
        // re-enables the same button with focus stranded on <body> — hand
        // focus back to the Retry successor (else search) when the
        // initiation snapshot still stands (no away move cleared it).
        // Re-minted through the frame so a post-settle away move (which
        // clears the initiation record) cancels the recovery.
        const shouldRecover = hadFocusAtInitiation && loadRetryInitiationHadFocusRef.current;
        loadRetryHadFocusRef.current = false;
        loadRetryInitiationHadFocusRef.current = false;
        if (!shouldRecover || !active) return;
        loadRetryInitiationHadFocusRef.current = true;
        requestAnimationFrame(() => {
          const stillOwed = loadRetryInitiationHadFocusRef.current;
          loadRetryInitiationHadFocusRef.current = false;
          loadRetryHadFocusRef.current = false;
          if (!stillOwed) return;
          if (!safeFocusIsBody()) return;
          const retryAlive = (() => {
            try { return !!retryButton?.isConnected && !retryButton.disabled; } catch { return false; }
          })();
          if (retryAlive && safeFocusElement(retryButton)) { /* handed back to Retry */ }
          else if (!safeFocusElement(searchRef.current)) safeFocusElement(safeQuerySelector<HTMLInputElement>('[aria-label="Search Workshop library"]'));
        });
      });
  };
  // Away tracking for the load-retry / refresh recoveries below (mirroring
  // AllWallpapersView): a pointer/wheel/focus/keyboard-scroll move outside
  // the owning control during the flight (or before a background settle)
  // ends its right to reclaim focus to search.
  useEffect(() => {
    const insideRetryBlock = (target: EventTarget | null) =>
      safeClosestElement(target, '[data-focus-block="load-retry"]') !== null;
    const insideSyncBtn = (target: EventTarget | null): boolean => {
      try {
        const btn = syncBtnRef.current;
        return !!btn && target instanceof Node && btn.contains(target);
      } catch { return false; }
    };
    const onAway = (event: Event) => {
      // Reveal-scroll exemption (mirroring AllWallpapersView's load-retry
      // tracker): tabbing to a below-fold Retry makes the browser scroll
      // its scroller (the event target, outside the block) while focus
      // sits on the button inside the block — or, for a WKWebView press
      // that never focused, while the pointerdown record above says the
      // block held the press. Treating that scroll as an away move wiped
      // the had-focus record AND the initiation snapshot before the
      // click could capture them, stranding a successful retry's focus
      // on <body>. Only a scroll while focus/a press record is outside
      // every load-retry block clears.
      if (event.type === 'scroll') {
        // Guarded activeElement/closest reads: a throwing document
        // getter or closest reads as no in-block focus proof instead of
        // escaping the scroll tracker.
        if (safeClosestElement(safeActiveElement(), '[data-focus-block="load-retry"]')) return;
        if (loadRetryHadFocusRef.current || loadRetryInitiationHadFocusRef.current) {
          const block = safeQuerySelector('[data-focus-block="load-retry"]');
          const targetContainsBlock = ((): boolean => {
            try { return !!block && event.target instanceof Node && event.target.contains(block); }
            catch { return false; }
          })();
          if (targetContainsBlock) return;
        }
      }
      // A PRESS inside the load-retry block mints its had-focus record: a
      // WKWebView mouse click never focuses the Retry button, so the click
      // handlers' activeElement test alone would strand focus on <body>
      // when the block unmounts (mirrors the Downloads tracker at :158).
      if (event.type === 'pointerdown' && insideRetryBlock(event.target)) loadRetryHadFocusRef.current = true;
      else if (!insideRetryBlock(event.target)) {
        loadRetryHadFocusRef.current = false;
        // The initiation snapshot is exempt from focusin clearing (a
        // focusin+blur is how a disable-drop is experienced/simulated):
        // genuine away moves still clear it, the disable-drop must not
        // self-cancel the very recovery the settle exists to perform.
        if (event.type !== 'focusin') loadRetryInitiationHadFocusRef.current = false;
      }
      if (event.type === 'pointerdown' && insideSyncBtn(event.target)) syncPointerHadFocusRef.current = true;
      else if (!insideSyncBtn(event.target)) syncPointerHadFocusRef.current = false;
      // Focusin deliberately does NOT mark sync away (Library design): the
      // keyboard Refresh disables its focused button, and the resulting
      // focus drop is experienced as a focusin+blur — marking it away would
      // self-cancel the settle recovery and strand focus on <body>.
      // Pointer/wheel/touch/scroll/keyboard moves are the away signals.
      if (event.type !== 'focusin' && syncInFlightRef.current && !insideSyncBtn(event.target)) syncAwayRef.current = true;
    };
    const onScrollKey = (event: Event) => {
      const key = (event as KeyboardEvent).key;
      if (key !== 'ArrowLeft' && key !== 'ArrowRight' && key !== 'ArrowUp' && key !== 'ArrowDown'
        && key !== 'PageDown' && key !== 'PageUp' && key !== 'Home' && key !== 'End' && key !== ' ' && key !== 'Spacebar') return;
      // Guarded body verdicts: a throwing activeElement/body read reads
      // as "not provably body" instead of escaping the scroll-key tracker.
      const targetIsBody = ((): boolean => {
        try { return event.target === document.body; } catch { return false; }
      })();
      if (!safeFocusIsBody() && !targetIsBody) return;
      loadRetryHadFocusRef.current = false;
      loadRetryInitiationHadFocusRef.current = false;
      syncPointerHadFocusRef.current = false;
      if (syncInFlightRef.current) syncAwayRef.current = true;
    };
    document.addEventListener('pointerdown', onAway, true);
    document.addEventListener('wheel', onAway, true);
    // Touch-scroll / page-scroll away, like wheel (Library R19 parity).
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
  const runSync = async () => {
    // A sync already running (started from a previous mount of this view)
    // owns the scan: never fire a concurrent duplicate. The early return
    // must still CONSUME the pointer-minted had-focus record: a press that
    // lands here never starts a sync in this instance, so leaving the mint
    // standing lets a LATER sync (keyboard-initiated, no press) falsely
    // claim it and reclaim focus on settle.
    if (sharedSyncing) { syncPointerHadFocusRef.current = false; return; }
    // Had-focus at initiation: only a refresh started from its own focused
    // button may reclaim focus on settle (the disable drops it to <body>).
    // A WKWebView mouse Refresh never focuses the button, so the
    // pointerdown-inside record minted above counts too; consume it here so
    // a press that never clicked cannot mint a later sync.
    // Guarded initiation reads BEFORE the in-flight claim (onLoadRetry
    // parity): a throwing activeElement/button read must neither escape
    // the click (stranding the sync unstarted with the pointer mint already
    // consumed) nor skip the claim — the pointer verdict stands alone.
    let hadFocusAtInitiation = false;
    try { hadFocusAtInitiation = !!syncPointerHadFocusRef.current; } catch { hadFocusAtInitiation = false; }
    try { syncPointerHadFocusRef.current = false; } catch { /* guarded */ }
    try {
      const syncButton = syncBtnRef.current;
      hadFocusAtInitiation = hadFocusAtInitiation || (!!syncButton && document.activeElement === syncButton);
    } catch { /* keep the pointer verdict */ }
    syncHadFocusRef.current = hadFocusAtInitiation;
    syncAwayRef.current = false;
    syncInFlightRef.current = true;
    setSyncing(true);
    try {
      await syncLocalSteamFolders();
      toast.success('Library refreshed from the Steam app');
    } catch (err) {
      toast.error(err, 'Could not refresh');
    } finally { syncInFlightRef.current = false; setSyncing(false); }
  };
  const apply = useCallback((id: string) => {
    // No global in-flight block: a slow apply must not lock out the rest of
    // Installed. The newest click supersedes via the store's per-monitor
    // apply seq; only this card's own applying state disables it (below).
    if (!activeMonitorId) return;
    // Seq + wallpaper lookup INSIDE the try (Library twin pattern): a
    // throwing lookup (foreign store shape — null list, throwing getter)
    // must land in the catch (toast) and the finally (clear this flight's
    // applying state) instead of escaping before any handler attaches and
    // stranding the Apply button on its applying state forever.
    void (async () => {
      let seq = 0;
      let title = 'Wallpaper';
      try {
        seq = ++applySeqRef.current;
        // Sanitized RENDER snapshot (find + title), never a live store
        // re-read: `renderItems` entries are plain snapshots whose
        // wallpaperId/title were read once and string-guarded at render,
        // so a hostile live entry (throwing/non-string title, changing
        // getter) can neither throw the apply nor pair a different title
        // with this apply's toasts/trust gate. An empty snapshot title
        // reads as the generic 'Wallpaper' label.
        const wallpaper = renderItems.find((w) => w.wallpaperId === id);
        title = wallpaper?.title ? wallpaper.title : 'Wallpaper';
        applyingSeqByIdRef.current.set(id, seq);
        setApplyingId(id);
        if (wallpaper && isApplicationWallpaperType(wallpaper.type) && !await ensureApplicationTrusted(wallpaper)) {
          if (seq === applySeqRef.current) toast.info(`“${title}” was not run — it needs your trust first.`);
          return;
        }
        if (seq !== applySeqRef.current) return;
        await applyMonitorSource(activeMonitorId, { kind: 'workshop', wallpaperId: id });
        if (seq === applySeqRef.current) toast.success(`Now showing ${title}`);
      } catch (err) {
        if (seq === applySeqRef.current) toast.error(err, `Could not set ${title}`);
      } finally {
        // Clear only the flight that owns this id's applying state: a
        // superseded flight for the same id (A→B→A) must not clear the
        // newer flight's state on its way out.
        if (applyingSeqByIdRef.current.get(id) !== seq) return;
        applyingSeqByIdRef.current.delete(id);
        setApplyingId((current) => (current === id ? null : current));
      }
    })();
  }, [activeMonitorId, applyMonitorSource, renderItems]);
  const details = useCallback((id: string) => {
    // Guarded select: a synchronous throw from selectWallpaper must not
    // strand the click without its drawer — the drawer still opens.
    try { selectWallpaper(id); } catch { /* guarded: drawer still opens below */ }
    onOpenDetails();
  }, [selectWallpaper, onOpenDetails]);
  const favorite = useCallback((id: string, next: boolean) => {
    // Promise-normalize (synchronous call preserved): a synchronous throw
    // lands in the catch (toast) instead of escaping the card's caller.
    let favoritePromise: Promise<void>;
    try { favoritePromise = Promise.resolve(setWallpaperFavorite(id, next)); }
    catch (err) { favoritePromise = Promise.reject(err); }
    return favoritePromise.catch((err) => { toast.error(err, 'Could not update favorites'); });
  }, [setWallpaperFavorite]);

  // A load-error Retry button (banner or empty state) unmounts on success:
  // move focus to the search box instead of dropping it on <body>, mirroring
  // the Library. Only while this tab is the active one — while hidden, the
  // search box must not steal focus from the Discover tab.
  const wasLoadFailed = useRef(false);
  useEffect(() => {
    if (wasLoadFailed.current && !loadFailed) {
      // safeFocusIsBody FIRST (guarded): when focus is provably stranded
      // on <body> the reclaim below fires and no closest proof is needed
      // (body is never inside the block); only a non-body verdict needs
      // the guarded closest read to decide whether the records survive.
      const strandedOnBody = safeFocusIsBody();
      // Only clear when the focused control actually unmounted: the empty
      // block can persist after a successful load (filtered no-match) with
      // e.g. Browse Discover still focused inside it.
      const focusStillInBlock = strandedOnBody
        ? false
        : safeClosestElement(safeActiveElement(), '[data-focus-block="load-retry"]') !== null;
      // Judge by the initiation snapshot OR the live record: the live record
      // is cleared by a focusin-outside (the disable/unmount drop itself),
      // which must not self-cancel a Retry-initiated recovery.
      if ((loadRetryInitiationHadFocusRef.current || loadRetryHadFocusRef.current) && active && strandedOnBody) safeFocusElement(searchRef.current);
      if (!focusStillInBlock) { loadRetryHadFocusRef.current = false; loadRetryInitiationHadFocusRef.current = false; }
    }
    wasLoadFailed.current = loadFailed;
  }, [loadFailed, active]);
  // Block-unmount reclaim on ANY path (not only the loadFailed transition
  // above): the Retry lives in the load-error banner (stale list) or the
  // empty state, and either block can unmount while loadFailed stays true
  // — items becoming non-empty swaps the empty block for the banner, the
  // unfiltered count dropping to 0 swaps the banner for the empty state.
  // The focused Retry unmounts with its block (focus drops to <body>);
  // reclaim to search once, and CLEAR the stale had-focus either way so a
  // later unrelated transition never pairs with it.
  const prevLoadRetryBlocksRef = useRef('');
  const prevRetryKindRef = useRef<string | null | undefined>(undefined);
  useEffect(() => {
    const banner = loadFailed && workshopCount > 0;
    // Rendered-valid gate (renderItems parity): a filtered list holding only
    // entries with no usable wallpaperId renders no cards, so the empty
    // block must key off the rendered length, not the raw filtered length.
    const emptyBlock = renderItems.length === 0 && (loaded || loadFailed);
    const key = `${banner ? 1 : 0}:${emptyBlock ? 1 : 0}`;
    // Which Retry button is actually rendered: the banner's, or the empty
    // state's (only while workshopCount is 0). The empty BLOCK can persist
    // across a workshopCount 0→>0 swap (filtered items still empty) while
    // its Retry unmounts for the banner's — presence of the specific Retry
    // the focus record belongs to, not just of a block.
    const retryKind = banner ? 'banner' : (loadFailed && workshopCount === 0 && emptyBlock) ? 'empty' : null;
    const prevKey = prevLoadRetryBlocksRef.current;
    const prevRetryKind = prevRetryKindRef.current;
    prevLoadRetryBlocksRef.current = key;
    prevRetryKindRef.current = retryKind;
    if (!prevKey) return;
    if (prevKey === key && prevRetryKind === retryKind) return;
    const blockGone = (prevKey[0] === '1' && !banner) || (prevKey[2] === '1' && !emptyBlock);
    const retrySwapped = !!prevRetryKind && prevRetryKind !== retryKind;
    if ((!blockGone && !retrySwapped) || !(loadRetryInitiationHadFocusRef.current || loadRetryHadFocusRef.current)) return;
    // Only clear the record when the focused control ACTUALLY unmounted:
    // a Retry swap (empty-state <-> banner) can leave the block that held
    // focus mounted with its other control (e.g. Browse Discover) still
    // focused — clearing here would strand that control when ITS block
    // later unmounts. Focus still inside a mounted load-retry block means
    // the control survived; keep the record for that later unmount.
    // safeFocusIsBody FIRST (guarded): a provably stranded-on-<body>
    // verdict reclaims below with no closest read needed (body is never
    // inside the block); only a non-body verdict consults the guarded
    // closest proof that would keep the records for a later unmount.
    const strandedOnBody = safeFocusIsBody();
    if (!strandedOnBody && safeClosestElement(safeActiveElement(), '[data-focus-block="load-retry"]')) return;
    loadRetryHadFocusRef.current = false;
    loadRetryInitiationHadFocusRef.current = false;
    if (active && strandedOnBody) safeFocusElement(searchRef.current);
  }, [loadFailed, workshopCount, renderItems.length, loaded, active]);
  // Refresh library is disabled while syncing, which drops its focus to
  // <body>: on settle, mirror the Retry recovery above and land on search —
  // only when the flight started from the focused button and the user did
  // not move away during it. syncHadFocusRef is the initiation snapshot
  // (captured in runSync before the disable-drop, never touched by the
  // tracker); syncAwayRef is exempt from focusin marking above, so the
  // drop itself cannot cancel this recovery.
  const wasSyncing = useRef(false);
  useEffect(() => {
    if (wasSyncing.current && !syncing) {
      if (syncHadFocusRef.current && !syncAwayRef.current && active && safeFocusIsBody()) safeFocusElement(searchRef.current);
      syncHadFocusRef.current = false;
    }
    wasSyncing.current = syncing;
  }, [syncing, active]);

  return (
    <div>
      <div className="workshop-installed-summary">{workshopCount} {workshopCount === 1 ? 'wallpaper' : 'wallpapers'}</div>
      <DownloadsList onRecoverFocus={() => { if (active) safeFocusElement(searchRef.current); }} />
      <div className="library-filters">
        <SegmentedControl label="Workshop filter" value={filter} options={FILTERS} onChange={setFilter} />
      </div>
      <div className="library-toolbar">
        <label className="field-box library-search">
          <Search size={14} aria-hidden="true" />
          <input ref={searchRef} type="search" aria-label="Search Workshop library" value={query}
            onChange={(e) => setQuery(e.target.value)} placeholder="Search title, tags or Workshop ID…" />
        </label>
        <button type="button" ref={syncBtnRef} className="button" disabled={syncing} onPointerDown={() => { syncPointerHadFocusRef.current = true; }} onClick={() => void runSync()}>
          <RefreshCw size={14} /> {syncing ? 'Refreshing…' : 'Refresh library'}
        </button>
      </div>

      {loadFailed && workshopCount > 0 && (
        <div role="alert" className="offline-notice" style={{ marginBottom: 12 }} data-focus-block="load-retry" onFocusCapture={() => { loadRetryHadFocusRef.current = true; }}>
          <span>Could not refresh your installed wallpapers — showing the last loaded list.</span>
          <button type="button" className="button" disabled={loadRetrying} aria-busy={loadRetrying} onPointerDown={() => { loadRetryHadFocusRef.current = true; }} onClick={onLoadRetry}>Retry</button>
        </div>
      )}
      <VirtualGrid items={renderItems} getKey={(w) => w.wallpaperId} label="Installed Workshop wallpapers"
        renderItem={(w, cell) => (
          <WallpaperCard id={w.wallpaperId} title={w.title} preview={wallpaperPreviewSrc(w)}
            kind={workshopWallpaperTypeLabel(w.type)} badge={w.windowsOnly ? 'Windows only' : isLocalSteamItem(w) ? 'Steam app' : undefined}
            audioReactive={w.audioReactive}
            active={activeSource?.kind === 'workshop' && activeSource.wallpaperId === w.wallpaperId}
            applying={applyingId === w.wallpaperId}
            favorite={!!w.isFavorite} canApply={!!activeMonitorId} tabIndex={cell.tabIndex}
            onApply={apply} onDetails={details} onFavorite={favorite} />
        )} />
      {renderItems.length === 0 && !loaded && !loadFailed && (
        <div className="view-loading" role="status">Loading…</div>
      )}
      {renderItems.length === 0 && (loaded || loadFailed) && (
        <div className="empty-state" role={loadFailed && workshopCount === 0 ? 'alert' : 'status'} data-focus-block="load-retry" onFocusCapture={() => { loadRetryHadFocusRef.current = true; }}>
          {/* Key off the unfiltered count: a stale list exists but the
              filter/search excludes all of it — that is a no-match state,
              not a load failure (the banner above carries the refresh
              failure against the stale list). */}
          {loadFailed && workshopCount === 0
            ? 'Could not load your installed wallpapers.'
            : workshopCount === 0 ? 'No Workshop wallpapers installed yet.' : 'No installed wallpapers match.'}
          <div className="empty-actions">
            <button type="button" className="button button-primary" onClick={onBrowse}>Browse Discover</button>
            {/* Single Retry: with a stale list the banner above already carries
                it, so the empty state only retries when there is no banner. */}
            {loadFailed && workshopCount === 0 && <button type="button" className="button" disabled={loadRetrying} aria-busy={loadRetrying} onPointerDown={() => { loadRetryHadFocusRef.current = true; }} onClick={onLoadRetry}>Retry</button>}
          </div>
        </div>
      )}
    </div>
  );
};

const WORKSHOP_TAB_KEY = 'truongpaper.workshopTab';

function loadWorkshopTab(): 'discover' | 'installed' {
  try { return localStorage.getItem(WORKSHOP_TAB_KEY) === 'installed' ? 'installed' : 'discover'; }
  catch { return 'discover'; }
}

export const SteamWorkshopView: React.FC<{ onOpenDetails?: () => void }> = ({ onOpenDetails = () => {} }) => {
  // Remembered like the Library filters: leaving and coming back keeps the tab you were on.
  // ONE loadWorkshopTab read feeds both the tab state and the visited seed
  // below: two reads could disagree (a storage mock/value flipping between
  // them), leaving the selected tab's content unmounted.
  const [initialTab] = useState<'discover' | 'installed'>(loadWorkshopTab);
  const [tab, setTabState] = useState<'discover' | 'installed'>(initialTab);
  const setTab = (next: 'discover' | 'installed') => {
    setTabState(next);
    try { localStorage.setItem(WORKSHOP_TAB_KEY, next); } catch { /* preferences just reset next launch */ }
  };
  // Both tab contents stay mounted (hidden) once visited, so switching tabs preserves the
  // Installed filter/search and any syncing/cancelling state instead of discarding them.
  const [visited, setVisited] = useState<ReadonlySet<'discover' | 'installed'>>(() => new Set([initialTab]));
  useEffect(() => { setVisited((set) => (set.has(tab) ? set : new Set(set).add(tab))); }, [tab]);
  return <div>
    <ViewHeader title="Workshop" subtitle="Find your next wallpaper." actions={<WorkshopImport />} />
    <SteamStatusLine />
    <div className="workshop-tabs"><SegmentedControl label="Workshop section" value={tab} options={[["discover", "Discover"], ["installed", "Installed"]]} onChange={setTab} /></div>
    {visited.has('discover') && <div hidden={tab !== 'discover'}><WorkshopBrowser active={tab === 'discover'} /></div>}
    {visited.has('installed') && <div hidden={tab !== 'installed'}><InstalledWorkshopView active={tab === 'installed'} onBrowse={() => setTab('discover')} onOpenDetails={onOpenDetails} /></div>}
  </div>;
};
