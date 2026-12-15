import React, { useEffect, useRef, useSyncExternalStore } from 'react';
import { AudioLines, Check, Info, Star } from 'lucide-react';
import { Thumb } from './ui';
import { useAppStore } from '../store/useAppStore';

/**
 * Workshop-download retries in flight, keyed by workshop id — one shared
 * registry for every surface that renders a retry (the Library download
 * cards and the Workshop view's Downloads list), held as an external store
 * (immutable snapshots swapped on every write, subscribers notified) so a
 * view remounting mid-retry (tab switch) reflects the still-running retry
 * instead of snapshotting a local set at mount and stranding its
 * "Retrying…" mark (or re-enabling its button) after the retry settles.
 */
/** Per-subscriber guarded notify: one throwing listener (a hostile/
 *  foreign subscriber) must not break the remaining subscribers or escape
 *  into the registry write that triggered the notification. */
const notifyListeners = (listeners: ReadonlySet<() => void>): void => {
  listeners.forEach((listener) => { try { listener(); } catch { /* guarded */ } });
};

/** Guarded DOM reads for the focus-recovery effects/trackers below: a
 *  throwing `document.activeElement`/`document.body` getter (or a throwing
 *  `contains`) reads as no active element / not-body / not-contained
 *  instead of escaping the effect or capture handler. Recovery only
 *  fires on a POSITIVE body verdict (`safeFocusIsBody`). */
const safeActiveElement = (): unknown => {
  try { return document.activeElement; } catch { return null; }
};
const safeDocumentBody = (): unknown => {
  try { return document.body; } catch { return null; }
};
const safeFocusIsBody = (): boolean => {
  try { return document.body !== null && document.activeElement === document.body; } catch { return false; }
};
const safeContains = (container: unknown, node: unknown): boolean => {
  try { return container instanceof Node && node instanceof Node && container.contains(node); } catch { return false; }
};
const safeClosestElement = (el: unknown, selector: string): Element | null => {
  try { return el instanceof Element ? el.closest?.(selector) ?? null : null; } catch { return null; }
};
/** Guarded focus restore: true when the rights may be CONSUMED — the
 *  focus landed without throwing, or there is no element left to
 *  restore to (rights spent). False only when a present element's
 *  focus() threw (or is unusable): callers PRESERVE their had-focus
 *  rights then instead of consuming them before a throwing restore. */
const safeFocusConsumesRights = (el: unknown): boolean => {
  try {
    if (!el) return true;
    if (typeof (el as { focus?: unknown }).focus !== 'function') return false;
    (el as HTMLElement).focus();
    return true;
  } catch { return false; }
};

let retryingDownloadsSnapshot: ReadonlySet<string> = new Set();
const retryingDownloadsListeners = new Set<() => void>();
const notifyRetryingDownloads = () => { notifyListeners(retryingDownloadsListeners); };
export const subscribeRetryingDownloads = (listener: () => void): (() => void) => {
  retryingDownloadsListeners.add(listener);
  return () => { retryingDownloadsListeners.delete(listener); };
};
export const getRetryingDownloadsSnapshot = (): ReadonlySet<string> => retryingDownloadsSnapshot;
export const useRetryingDownloads = (): ReadonlySet<string> =>
  useSyncExternalStore(subscribeRetryingDownloads, getRetryingDownloadsSnapshot, getRetryingDownloadsSnapshot);
export const isDownloadRetrying = (workshopId: string): boolean => retryingDownloadsSnapshot.has(workshopId);
export const markDownloadRetrying = (workshopId: string): void => {
  // A (re)download start for this id supersedes any stale Cancelling mark
  // a previously cancelled-while-unmounted download left behind.
  clearDownloadCancelling(workshopId);
  if (retryingDownloadsSnapshot.has(workshopId)) return;
  retryingDownloadsSnapshot = new Set(retryingDownloadsSnapshot).add(workshopId);
  notifyRetryingDownloads();
};
export const clearDownloadRetrying = (workshopId: string): void => {
  if (!retryingDownloadsSnapshot.has(workshopId)) return;
  const next = new Set(retryingDownloadsSnapshot);
  next.delete(workshopId);
  retryingDownloadsSnapshot = next;
  notifyRetryingDownloads();
};

/**
 * Download cancels in flight, keyed by workshop id — the same shared-registry
 * pattern as the retries above (one registry for every surface that renders a
 * cancel: the Library download cards and the Workshop view's Downloads list),
 * so a view remounting mid-cancel still shows "Cancelling…" and a duplicate
 * cancel cannot start from the other surface while one is already running.
 */
let cancellingDownloadsSnapshot: ReadonlySet<string> = new Set();
const cancellingDownloadsListeners = new Set<() => void>();
const notifyCancellingDownloads = () => { notifyListeners(cancellingDownloadsListeners); };
export const subscribeCancellingDownloads = (listener: () => void): (() => void) => {
  cancellingDownloadsListeners.add(listener);
  return () => { cancellingDownloadsListeners.delete(listener); };
};
export const getCancellingDownloadsSnapshot = (): ReadonlySet<string> => cancellingDownloadsSnapshot;
export const useCancellingDownloads = (): ReadonlySet<string> =>
  useSyncExternalStore(subscribeCancellingDownloads, getCancellingDownloadsSnapshot, getCancellingDownloadsSnapshot);
export const isDownloadCancelling = (workshopId: string): boolean => cancellingDownloadsSnapshot.has(workshopId);
export const markDownloadCancelling = (workshopId: string): void => {
  if (cancellingDownloadsSnapshot.has(workshopId)) return;
  cancellingDownloadsSnapshot = new Set(cancellingDownloadsSnapshot).add(workshopId);
  notifyCancellingDownloads();
};
export const clearDownloadCancelling = (workshopId: string): void => {
  if (!cancellingDownloadsSnapshot.has(workshopId)) return;
  const next = new Set(cancellingDownloadsSnapshot);
  next.delete(workshopId);
  cancellingDownloadsSnapshot = next;
  notifyCancellingDownloads();
};

/**
 * Central Cancelling-mark clearing: subscribe to the store's download
 * states at module level, so a download that finishes/cancels while NO
 * surface is mounted still clears its mark. The mounted-surface effects
 * alone left the mark behind in that case, and a later download of the
 * same id inherited a disabled "Cancelling…" button. (The mark is also
 * cleared on download start — see markDownloadRetrying and the direct
 * download call sites — as a second line of defence.)
 */
try {
  useAppStore.subscribe((state, prevState) => {
    try {
      if (state.downloadsById === prevState.downloadsById) return;
      if (cancellingDownloadsSnapshot.size === 0) return;
      const downloads = state.downloadsById as Record<string, { state?: unknown } | undefined> | null | undefined;
      for (const id of [...cancellingDownloadsSnapshot]) {
        // Per-id guard: a throwing entry/state read for ONE id reads
        // as not-downloading for that id only — it must not abort the
        // loop and strand every other id's Cancelling mark.
        let entryState: unknown;
        try {
          entryState = downloads ? (downloads[id] as { state?: unknown } | undefined)?.state : undefined;
        } catch { entryState = undefined; }
        if (entryState !== 'downloading') {
          try { clearDownloadCancelling(id); } catch { /* guarded */ }
        }
      }
    } catch { /* foreign store shape: mounted effects still converge */ }
  });
} catch { /* store unavailable at import: mounted effects still converge */ }

/**
 * Favorite writes in flight, keyed by wallpaper id — a shared registry like
 * the download retries above, so a card remounting mid-write (virtualized
 * grid scroll, filter switch) still shows its star disabled instead of
 * re-enabling it and racing a second toggle, and the details drawer's
 * favorite toggle can guard on the same write. Held as an external store
 * (immutable snapshots, subscribers notified) for the same remount reason.
 */
let favoritePendingSnapshot: ReadonlySet<string> = new Set();
const favoritePendingListeners = new Set<() => void>();
const notifyFavoritePending = () => { notifyListeners(favoritePendingListeners); };
const subscribeFavoritePending = (listener: () => void): (() => void) => {
  favoritePendingListeners.add(listener);
  return () => { favoritePendingListeners.delete(listener); };
};
const getFavoritePendingSnapshot = (): ReadonlySet<string> => favoritePendingSnapshot;
export const useFavoritePendingSet = (): ReadonlySet<string> =>
  useSyncExternalStore(subscribeFavoritePending, getFavoritePendingSnapshot, getFavoritePendingSnapshot);
export const useWallpaperFavoritePending = (wallpaperId: string): boolean =>
  useFavoritePendingSet().has(wallpaperId);
export const isWallpaperFavoritePending = (wallpaperId: string): boolean => favoritePendingSnapshot.has(wallpaperId);
/** Claim a favorite write for `wallpaperId`; false when one is already running. */
export const beginWallpaperFavorite = (wallpaperId: string): boolean => {
  if (favoritePendingSnapshot.has(wallpaperId)) return false;
  favoritePendingSnapshot = new Set(favoritePendingSnapshot).add(wallpaperId);
  notifyFavoritePending();
  return true;
};
export const endWallpaperFavorite = (wallpaperId: string): void => {
  if (!favoritePendingSnapshot.has(wallpaperId)) return;
  const next = new Set(favoritePendingSnapshot);
  next.delete(wallpaperId);
  favoritePendingSnapshot = next;
  notifyFavoritePending();
};

/**
 * Library-removal writes in flight, keyed by wallpaper id — a shared
 * registry like the favorite writes above, so the details drawer's Remove
 * guards this card's star (and vice versa): starring a wallpaper while its
 * removal is in flight would race the delete. Held as an external store for
 * the same remount reason as the favorite registry.
 */
let wallpaperRemovingSnapshot: ReadonlySet<string> = new Set();
const wallpaperRemovingListeners = new Set<() => void>();
const notifyWallpaperRemoving = () => { notifyListeners(wallpaperRemovingListeners); };
const subscribeWallpaperRemoving = (listener: () => void): (() => void) => {
  wallpaperRemovingListeners.add(listener);
  return () => { wallpaperRemovingListeners.delete(listener); };
};
const getWallpaperRemovingSnapshot = (): ReadonlySet<string> => wallpaperRemovingSnapshot;
export const useWallpaperRemovingSet = (): ReadonlySet<string> =>
  useSyncExternalStore(subscribeWallpaperRemoving, getWallpaperRemovingSnapshot, getWallpaperRemovingSnapshot);
export const useWallpaperRemoving = (wallpaperId: string): boolean =>
  useWallpaperRemovingSet().has(wallpaperId);
export const isWallpaperRemoving = (wallpaperId: string): boolean => wallpaperRemovingSnapshot.has(wallpaperId);
/** Claim a removal for `wallpaperId`; false when one is already running. */
export const beginWallpaperRemoving = (wallpaperId: string): boolean => {
  if (wallpaperRemovingSnapshot.has(wallpaperId)) return false;
  wallpaperRemovingSnapshot = new Set(wallpaperRemovingSnapshot).add(wallpaperId);
  notifyWallpaperRemoving();
  return true;
};
export const endWallpaperRemoving = (wallpaperId: string): void => {
  if (!wallpaperRemovingSnapshot.has(wallpaperId)) return;
  const next = new Set(wallpaperRemovingSnapshot);
  next.delete(wallpaperId);
  wallpaperRemovingSnapshot = next;
  notifyWallpaperRemoving();
};

/** Whether any modal is open in the DOM right now (shared, observed once).
 *  Guarded: a throwing querySelector (hostile document stub) reads as
 *  no modal instead of escaping every card handler that probed it. */
export const anyModalOpenInDom = (): boolean => {
  try { return typeof document !== 'undefined' && !!document.querySelector('[aria-modal="true"], .modal-backdrop'); }
  catch { return false; }
};
/** Per-tick cached modal query for per-card event handlers: dozens of cards
 *  each ran a full-document querySelector on every wheel/scroll/focus event.
 *  The first caller in a frame computes it; later callers in the same frame
 *  reuse it, and the next frame recomputes. */
let anyModalOpenCache: boolean | null = null;
/** One guarded observer invalidating the per-frame cache when a modal
 *  mounts/unmounts mid-frame (childList changes under <body>): without it,
 *  a modal opening after the first caller in the frame computed `false`
 *  kept handlers reading "no modal" until the next frame. The rAF clearing
 *  below stays as the throttle for frames with no DOM change. */
let anyModalCacheObserver: MutationObserver | null = null;
const ensureAnyModalCacheObserver = (): void => {
  if (anyModalCacheObserver) return;
  // Guarded body read: a throwing document.body getter reads as no
  // body (the per-frame cache+rAF fallback still applies) instead of
  // escaping the card handler that probed the modal state.
  if (typeof MutationObserver === 'undefined' || typeof document === 'undefined' || !safeDocumentBody()) return;
  // Latch only AFTER a successful observe: a throwing constructor or
  // observe() must leave the slot empty so the next caller retries,
  // instead of pinning a dead observer forever. Attribute watch mirrors
  // subscribeAnyModalOpen below: a modal can appear/disappear by gaining
  // or losing `aria-modal`/modal `class` without any childList change.
  let observer: MutationObserver | null = null;
  try {
    observer = new MutationObserver(() => { anyModalOpenCache = null; });
    observer.observe(document.body, { childList: true, subtree: true, attributes: true, attributeFilter: ['aria-modal', 'class'] });
    anyModalCacheObserver = observer;
  } catch {
    try { observer?.disconnect(); } catch { /* guarded */ }
    anyModalCacheObserver = null;
  }
};
const anyModalOpenInDomCached = (): boolean => {
  ensureAnyModalCacheObserver();
  if (anyModalOpenCache !== null) return anyModalOpenCache;
  anyModalOpenCache = anyModalOpenInDom();
  if (typeof requestAnimationFrame === 'function') {
    // Guarded rAF: a throwing requestAnimationFrame must not escape into
    // the card event handler that probed the modal state — fall back to
    // an uncached read instead of a stale/missing cache.
    try {
      requestAnimationFrame(() => { anyModalOpenCache = null; });
    } catch {
      anyModalOpenCache = null;
    }
  } else {
    anyModalOpenCache = null;
  }
  return anyModalOpenCache ?? anyModalOpenInDom();
};
let anyModalOpenSnapshot = false;
const anyModalListeners = new Set<() => void>();
let anyModalObserver: MutationObserver | null = null;
const subscribeAnyModalOpen = (listener: () => void): (() => void) => {
  anyModalListeners.add(listener);
  // Never rewrite the snapshot silently: an existing subscriber would keep
  // rendering the stale value (and React flags a snapshot that changed
  // without notification). Recompute and notify everyone on a change.
  const nextSnapshot = anyModalOpenInDom();
  if (nextSnapshot !== anyModalOpenSnapshot) {
    anyModalOpenSnapshot = nextSnapshot;
    notifyListeners(anyModalListeners);
  }
  // Guarded body read: a throwing document.body getter must not break
  // the subscription (React would lose the store entirely) — the
  // subscribe FALLBACK is the snapshot computed above (and recomputed
  // on the next subscribe), with no observer installed.
  const subscribeBody: unknown = safeDocumentBody();
  if (!anyModalObserver && typeof MutationObserver !== 'undefined' && subscribeBody) {
    // Guarded construction/observation, latched only after success: a
    // throwing MutationObserver constructor or observe() must not break
    // the subscription (React would lose the store entirely) nor pin a
    // dead observer — the next subscribe retries from the empty slot.
    let observer: MutationObserver | null = null;
    try {
      observer = new MutationObserver(() => {
        const next = anyModalOpenInDom();
        if (next !== anyModalOpenSnapshot) {
          anyModalOpenSnapshot = next;
          notifyListeners(anyModalListeners);
        }
      });
      observer.observe(subscribeBody as Node, { childList: true, subtree: true, attributes: true, attributeFilter: ['aria-modal', 'class'] });
      anyModalObserver = observer;
    } catch {
      try { observer?.disconnect(); } catch { /* guarded */ }
      anyModalObserver = null;
    }
  }
  return () => {
    anyModalListeners.delete(listener);
    if (anyModalListeners.size === 0 && anyModalObserver) {
      const observer = anyModalObserver;
      // Guarded teardown: a throwing disconnect must not escape the
      // unsubscribe, and the latch clears in `finally` either way so the
      // next subscribe retries from the empty slot instead of pinning a
      // dead observer.
      try { observer.disconnect(); } catch { /* guarded */ }
      finally { if (anyModalObserver === observer) anyModalObserver = null; }
    }
  };
};
const getAnyModalOpenSnapshot = (): boolean => anyModalOpenSnapshot;
export const useAnyModalOpen = (): boolean =>
  useSyncExternalStore(subscribeAnyModalOpen, getAnyModalOpenSnapshot, getAnyModalOpenSnapshot);

export interface WallpaperCardProps {
  /** Passed back to every handler, so parents can use one stable callback for all cards. */
  id: string;
  title: string;
  preview: string | null | undefined;
  kind: string;
  /** Short badge on the thumbnail, e.g. "Windows only". */
  badge?: string;
  /** The wallpaper on screen for the chosen display. It is the highlighted tile. */
  active?: boolean;
  audioReactive?: boolean;
  canApply: boolean;
  applying?: boolean;
  /** Undefined hides the star (the Photography tile cannot be starred). */
  favorite?: boolean;
  tabIndex?: 0 | -1;
  onApply: (id: string) => void;
  onDetails?: (id: string) => void;
  /** May return a promise: the star stays disabled while the write is in flight. */
  onFavorite?: (id: string, next: boolean) => void | Promise<void>;
}

const WallpaperCardBase: React.FC<WallpaperCardProps> = ({
  id, title, preview, kind, badge, active, audioReactive, canApply, applying, favorite, tabIndex = 0,
  onApply, onDetails, onFavorite,
}) => {
  const thumb = <Thumb src={preview} alt={title} height="auto" lazy />;
  const chips = <>
    {active && <span className="wallpaper-active"><Check size={11} />Current</span>}
    {badge && <span className="wallpaper-badge">{badge}</span>}
  </>;
  const tileRef = useRef<HTMLDivElement>(null);
  const cardRef = useRef<HTMLElement>(null);
  const applyRef = useRef<HTMLButtonElement>(null);
  const applyHadFocusRef = useRef(false);
  const wasApplyDisabledRef = useRef(false);
  // A pointer press outside this card: a blur to <body> during it is a real
  // click-away (focus deliberately abandoned), unlike the programmatic
  // disable-blur from Apply's own click, whose press landed inside the card.
  const pointerAwayRef = useRef(false);
  // A press outside this card (outside any modal) that a later settle must
  // honour as a click-away even when it landed on a non-focusable element
  // and focus never moved — unlike pointerAwayRef it survives pointerup,
  // and is cleared by a focus return to this card or a new apply cycle.
  // SEPARATE per action: a shared flag let one action's settle consumption
  // (or cycle-start reset) erase the other's away record.
  const applyAwayRef = useRef(false);
  const starAwayRef = useRef(false);
  const modalSuppressedRecoveryRef = useRef(false);
  // Previous applying value, so a new apply cycle (false→true) is the only
  // effect run that clears a stale click-away at cycle start — clearing on
  // every run while applying would erase a click-away registered during the
  // flight before the settle gets to consume it.
  const prevApplyingRef = useRef(false);
  const applyingRef = useRef(false);
  applyingRef.current = !!applying;
  // Favorite write in flight (shared registry above): the star is disabled
  // until the write settles, across remounts and on the drawer's toggle.
  const favoritePending = useWallpaperFavoritePending(id);
  // A drawer Remove in flight for this wallpaper (shared removing registry)
  // disables the star just like a favorite write does.
  const removing = useWallpaperRemoving(id);
  const idRef = useRef(id);
  idRef.current = id;
  const starRef = useRef<HTMLButtonElement>(null);
  const starHadFocusRef = useRef(false);
  const starModalSuppressedRef = useRef(false);
  const favoritePendingRenderRef = useRef(false);
  // `removing` disables the star exactly like a favorite write (below), so
  // its disable-blur keeps the recovery record the same way pending does.
  favoritePendingRenderRef.current = favoritePending || removing;
  const prevFavoritePendingRef = useRef(false);
  const prevRemovingRef = useRef(false);
  const modalOpenPresent = useAnyModalOpen();
  // Star focus recovery mirrors Apply's guards: disabling the star drops
  // its focus to <body>; on settle hand it back only when focus was
  // actually lost — never past a click-away (pointer/wheel/keyboard
  // scroll below) or a real focus move outside the card, and never while
  // a modal owns focus (deferred, not forfeited, until the modal closes).
  useEffect(() => {
    const wasPending = prevFavoritePendingRef.current;
    prevFavoritePendingRef.current = favoritePending;
    // `removing` disables the star too (611 below): its settle is a star
    // settle for focus-recovery purposes, so track it alongside pending.
    const wasRemoving = prevRemovingRef.current;
    prevRemovingRef.current = removing;
    // Own cycle-start reset: a stale star away record from an earlier cycle
    // must not block this cycle's recovery.
    if ((!wasPending && favoritePending) || (!wasRemoving && removing)) starAwayRef.current = false;
    const settled = (wasPending || wasRemoving) && !favoritePending && !removing;
    if (modalOpenPresent || anyModalOpenInDom()) {
      if (settled) starModalSuppressedRef.current = true;
      return;
    }
    const due = settled || starModalSuppressedRef.current;
    starModalSuppressedRef.current = false;
    if (!due || !starHadFocusRef.current) return;
    const activeEl = safeActiveElement();
    const bodyEl = safeDocumentBody();
    const focusOnBody = bodyEl !== null && activeEl === bodyEl;
    // Focus already back on the star (never left, or landed back there):
    // preserve the record instead of consuming it (Apply mirror) — a
    // no-op recovery here must not eat the rights a later disable-drop
    // settle needs, since no onFocus will re-arm them while the star
    // simply stays focused.
    if (activeEl === starRef.current) return;
    if (!focusOnBody && activeEl !== starRef.current) {
      starHadFocusRef.current = false;
      starAwayRef.current = false;
      return;
    }
    if (starAwayRef.current) { starHadFocusRef.current = false; starAwayRef.current = false; return; }
    // Guarded restore with rights preserved on throw: only a landed
    // focus (or a vanished star) consumes the had-focus record — a
    // throwing focus keeps it for the next settle trigger.
    if (focusOnBody && safeFocusConsumesRights(starRef.current)) starHadFocusRef.current = false;
  }, [favoritePending, removing, modalOpenPresent]);
  // Focus inside a modal (the Application trust prompt opened from Apply)
  // is modal-owned, not a user move away: recovery rights survive it and
  // are merely suppressed while the modal is open. DOM presence of any
  // open modal counts, not only the focused element being inside it.
  const inModal = (node: Node | null | undefined): boolean => {
    // Guarded reads (round-54 hostile activeElement): a throwing
    // document.activeElement getter, a throwing contains/closest, or a
    // throwing modal query must read as "no focus-in-card proof" / no
    // modal ancestry instead of escaping the card's capture handlers
    // (pointerdown/focusin) into the event dispatch.
    const modalAncestry = (n: Node | null | undefined): boolean => {
      try { return n instanceof Element && !!n.closest?.('[aria-modal="true"], .modal-backdrop'); }
      catch { return false; }
    };
    let activeEl: unknown = null;
    try { activeEl = document.activeElement; } catch { activeEl = null; }
    let focusInThisCard = false;
    try { focusInThisCard = activeEl instanceof Node && !!cardRef.current?.contains(activeEl); }
    catch { focusInThisCard = false; }
    // Early-out before the document query: focus inside THIS card means no
    // modal owns focus, so only the node's own modal ancestry can count.
    if (focusInThisCard) return modalAncestry(node);
    let anyOpen = false;
    try { anyOpen = anyModalOpenInDomCached(); } catch { anyOpen = false; }
    return anyOpen || modalAncestry(node);
  };
  // Recovery rights end when focus leaves this card entirely for a real
  // control: Apply's own blur only sees the first hop (often to an in-card
  // control), so listen at the document level for focus landing outside.
  useEffect(() => {
    const onFocusIn = (event: FocusEvent) => {
      const target = event.target;
      if (target instanceof Node && cardRef.current && safeContains(cardRef.current, target)) {
        // Focus returning into this card (notably back to Apply) cancels
        // any earlier click-away / away-press record.
        applyAwayRef.current = false;
        starAwayRef.current = false;
        if (target === applyRef.current) pointerAwayRef.current = false;
        return;
      }
      if (target instanceof Node && cardRef.current && !safeContains(cardRef.current, target)) {
        if (!inModal(target)) { applyHadFocusRef.current = false; starHadFocusRef.current = false; applyAwayRef.current = false; starAwayRef.current = false; }
      }
    };
    const onPointerDown = (event: Event) => {
      const target = event.target;
      const outside = !!(target instanceof Node && cardRef.current && !safeContains(cardRef.current, target));
      pointerAwayRef.current = outside;
      if (outside) {
        if (!inModal(target)) { applyAwayRef.current = true; starAwayRef.current = true; }
      } else {
        applyAwayRef.current = false;
        starAwayRef.current = false;
      }
    };
    const onPointerUp = () => { pointerAwayRef.current = false; };
    // In-flight gate (mirror the keydown handler below): wheel/touch/scroll
    // away records only count while an apply/favorite flight is running.
    // Unconditional pre-flight records poisoned the NEXT flight's cycle —
    // a scroll before any flight set the away flags, and cycle-start
    // clearing keyed on effect transitions missed remount/in-flight starts.
    const inFlight = () => !!applyingRef.current || isWallpaperFavoritePending(idRef.current) || isWallpaperRemoving(idRef.current);
    // Wheel-away cancels focus recovery like pointer-away: scrolling outside
    // the card during an apply is a deliberate move away, so the settle must
    // not reclaim focus to the tile.
    const onWheel = (event: Event) => {
      if (!inFlight()) return;
      const target = event.target;
      if (target instanceof Node && cardRef.current && !safeContains(cardRef.current, target) && !inModal(target)) { applyAwayRef.current = true; starAwayRef.current = true; }
    };
    // Touch-scroll / page-scroll away tracking, same rule as wheel-away.
    const onTouchScroll = (event: Event) => {
      if (!inFlight()) return;
      const target = event.target;
      if (target instanceof Node && cardRef.current && !safeContains(cardRef.current, target) && !inModal(target)) { applyAwayRef.current = true; starAwayRef.current = true; }
    };
    // Keyboard scroll/navigation on <body> during an apply/favorite flight
    // is a move away too: PageDown/Up/Home/End/Space and ALL FOUR arrow keys
    // with focus lost to the body set the same away flags wheel/pointer-away
    // set, so the settle does not reclaim focus to the tile/star.
    const onKeyDown = (event: Event) => {
      const key = (event as KeyboardEvent).key;
      if (key !== 'PageDown' && key !== 'PageUp' && key !== 'Home' && key !== 'End' && key !== ' ' && key !== 'Spacebar'
        && key !== 'ArrowLeft' && key !== 'ArrowRight' && key !== 'ArrowUp' && key !== 'ArrowDown') return;
      if (!applyingRef.current && !isWallpaperFavoritePending(idRef.current) && !isWallpaperRemoving(idRef.current)) return;
      const activeEl = safeActiveElement();
      const bodyEl = safeDocumentBody();
      const onBody = bodyEl !== null && (activeEl === bodyEl || event.target === bodyEl);
      if (!onBody) return;
      if (inModal(event.target as Node)) return;
      applyAwayRef.current = true;
      starAwayRef.current = true;
    };
    document.addEventListener('keydown', onKeyDown, true);
    document.addEventListener('wheel', onWheel, true);
    document.addEventListener('touchmove', onTouchScroll, true);
    document.addEventListener('scroll', onTouchScroll, true);
    document.addEventListener('focusin', onFocusIn);
    document.addEventListener('pointerdown', onPointerDown, true);
    document.addEventListener('mousedown', onPointerDown, true);
    document.addEventListener('pointerup', onPointerUp, true);
    document.addEventListener('mouseup', onPointerUp, true);
    document.addEventListener('pointercancel', onPointerUp, true);
    document.addEventListener('lostpointercapture', onPointerUp, true);
    // Release outside the window may never reach the document: clear the
    // away-press at window level too (window blur already handled below).
    window.addEventListener('pointerup', onPointerUp, true);
    window.addEventListener('mouseup', onPointerUp, true);
    window.addEventListener('blur', onPointerUp);
    return () => {
      document.removeEventListener('keydown', onKeyDown, true);
      document.removeEventListener('wheel', onWheel, true);
      document.removeEventListener('touchmove', onTouchScroll, true);
      document.removeEventListener('scroll', onTouchScroll, true);
      document.removeEventListener('focusin', onFocusIn);
      document.removeEventListener('pointerdown', onPointerDown, true);
      document.removeEventListener('mousedown', onPointerDown, true);
      document.removeEventListener('pointerup', onPointerUp, true);
      document.removeEventListener('mouseup', onPointerUp, true);
      document.removeEventListener('pointercancel', onPointerUp, true);
      document.removeEventListener('lostpointercapture', onPointerUp, true);
      window.removeEventListener('pointerup', onPointerUp, true);
      window.removeEventListener('mouseup', onPointerUp, true);
      window.removeEventListener('blur', onPointerUp);
    };
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, []);
  // Disabling Apply (applying, or becoming the current wallpaper) drops focus
  // to <body>: when the action settles, give focus back to the tile instead of
  // stranding it — but only if focus was actually lost, never stealing it.
  // Recovery must not require a prior disabled render: a single transition
  // straight to disabled (becoming current, losing its display) drops focus
  // the same way, so any transition that leaves Apply disabled while focus
  // is on <body> recovers — as does the re-enable settle after a disabled
  // spell (applying flips off), which the prior-disabled flag still covers.
  useEffect(() => {
    const applyDisabled = !canApply || !!active || !!applying || removing;
    const wasDisabled = wasApplyDisabledRef.current;
    wasApplyDisabledRef.current = applyDisabled;
    // A new apply cycle starts here: a click-away registered BEFORE it
    // (already spent by the press that applied, or a stale record) must
    // not block this cycle's recovery. Clicks away during the cycle set
    // the flag again after this pass. Only the false→true transition is
    // cycle start: this effect also re-runs while applying (canApply/active/
    // modal changes), and clearing on those runs would erase a click-away
    // registered during the flight before the settle consumes it. The flag
    // is otherwise consumed only at the settle below or on focus return.
    const wasApplyingCycle = prevApplyingRef.current;
    prevApplyingRef.current = !!applying;
    if (applying && !wasApplyingCycle) applyAwayRef.current = false;
    if (!applyHadFocusRef.current) { modalSuppressedRecoveryRef.current = false; if (!applying) applyAwayRef.current = false; return; }
    const activeEl = safeActiveElement();
    const bodyEl = safeDocumentBody();
    const focusOnBody = bodyEl !== null && activeEl === bodyEl;
    // While a modal owns focus (the trust prompt from this Apply), recovery
    // is suppressed, not forfeited: keep the rights so the settle after the
    // modal closes can still land focus on the tile. A settle consumed
    // under the modal is remembered, and this effect re-runs on modal
    // close (modalOpenPresent dep) to land it then.
    if (inModal(activeEl instanceof Node ? activeEl : null) || modalOpenPresent) {
      if ((applyDisabled || wasDisabled) && !applying) modalSuppressedRecoveryRef.current = true;
      return;
    }
    // Normal restore: focus is back on Apply itself (never left, or landed
    // back there) — consume any modal-suppressed record so a stale deferred
    // recovery cannot fire on a later cycle.
    if (activeEl === applyRef.current) modalSuppressedRecoveryRef.current = false;
    // Focus that is on a real control now (anything that is neither lost to
    // <body> nor still on this Apply button) ends recovery rights in EVERY
    // branch: a stale had-focus must not later reclaim focus the user has
    // deliberately put elsewhere just because it happens to hit <body> first.
    if (!focusOnBody && activeEl !== applyRef.current) {
      applyHadFocusRef.current = false;
      modalSuppressedRecoveryRef.current = false;
      applyAwayRef.current = false;
      return;
    }
    // Click-away on a non-focusable outside element during the in-flight
    // apply registered no focus change at all: consume the flag here so
    // the settle does not steal focus back to the tile.
    if (applyAwayRef.current && !applying && focusOnBody) {
      applyHadFocusRef.current = false;
      modalSuppressedRecoveryRef.current = false;
      applyAwayRef.current = false;
      return;
    }
    if ((applyDisabled || wasDisabled || modalSuppressedRecoveryRef.current) && !applying && focusOnBody) {
      // Guarded restore with rights preserved on throw: only a landed
      // focus (or a vanished tile) consumes the had-focus +
      // modal-suppressed records.
      if (safeFocusConsumesRights(tileRef.current)) {
        applyHadFocusRef.current = false;
        modalSuppressedRecoveryRef.current = false;
      }
    }
  }, [canApply, active, applying, removing, modalOpenPresent]);
  return (
    <article ref={cardRef} className={`wallpaper-card${active ? ' is-current' : ''}`} data-wallpaper-id={id}
      onBlurCapture={(event) => {
        // Focus leaving the card entirely (to a real outside control, or to
        // <body> from an in-card control other than Apply itself — Apply's
        // own disable-loss to <body> keeps recovery rights) ends them, even
        // when the first hop was Apply -> in-card control.
        const next = event.relatedTarget as Node | null;
        const fromApply = event.target === applyRef.current;
        // The star's own pending disable-blur keeps its record (its blur
        // handler below guards the same way); every other article-level
        // blur-to-body/outside ends the star record too.
        const fromStarPending = event.target === starRef.current && favoritePendingRenderRef.current;
        if (next) {
          if (cardRef.current && !safeContains(cardRef.current, next) && !inModal(next)) { applyHadFocusRef.current = false; if (!fromStarPending) starHadFocusRef.current = false; }
        } else if (safeFocusIsBody() && (!fromApply || pointerAwayRef.current)) {
          // Blur to <body> is a click-away when the press landed outside the
          // card (or focus left another in-card control); Apply's own
          // programmatic disable-blur (press inside the card) keeps rights.
          // The STAR record ends here too: its own blur handler only sees
          // star-sourced blurs, so a blur-to-body from another control (or
          // the star's focus having been recorded before a tile hop) left
          // stale star rights that a later mouse favorite's settle honored
          // by stealing focus back to the star.
          applyHadFocusRef.current = false;
          if (!fromStarPending) starHadFocusRef.current = false;
          pointerAwayRef.current = false;
        }
      }}>
      <div className="wallpaper-media">
        {/* Clicking a tile does nothing: the highlight always marks what is on screen. It stays
            focusable for arrow-key moves, and Enter/Space set it as the wallpaper. */}
        <div ref={tileRef} className="wallpaper-select" data-grid-select="" tabIndex={tabIndex} role="button"
          aria-disabled={!canApply || active || !!applying || removing} aria-keyshortcuts="Enter Space"
          aria-label={`${title}${badge ? `, ${badge}` : ''}${active ? ', current wallpaper' : ''}`}
          onKeyDown={(event) => {
            const isSpace = event.key === ' ';
            const isEnter = event.key === 'Enter';
            if (!isSpace && !isEnter) return;
            // Modified activations (Ctrl/Cmd/Alt+Enter/Space) are the user's
            // other commands, not this tile's apply: never preventDefault
            // those (Ctrl+Space is, e.g., an IME switch).
            if (event.ctrlKey || event.metaKey || event.altKey) return;
            // Space on the tile never scrolls the page, even while disabled
            // (a disabled tile's Space is then simply a no-op).
            if (isSpace) event.preventDefault();
            // Held-down repeat must not machine-gun applies: only the
            // initial Enter/Space press activates the tile.
            if (event.repeat) return;
            if (removing || isWallpaperRemoving(id)) return;
            // Flight begin: clear this cycle's away record always.
            if (canApply && !active && !applying) { applyAwayRef.current = false; onApply(id); }
          }}>
          {thumb}{chips}
        </div>
        {favorite !== undefined && onFavorite && (
          <button type="button" ref={starRef} className={`wallpaper-star${favorite ? ' is-on' : ''}`} aria-pressed={favorite}
            aria-label={favorite ? `Remove ${title} from favorites` : `Add ${title} to favorites`}
            disabled={favoritePending || removing} aria-busy={favoritePending || removing || undefined}
            onFocus={() => { starHadFocusRef.current = true; starAwayRef.current = false; applyHadFocusRef.current = false; }}
            onBlur={(event) => {
              if (favoritePendingRenderRef.current) return;
              const card = safeClosestElement(event.currentTarget, '.wallpaper-card');
              if (!(event.relatedTarget instanceof Node && safeContains(card, event.relatedTarget))) starHadFocusRef.current = false;
            }}
            onClick={async () => {
              if (removing || isWallpaperRemoving(id)) return;
              if (!beginWallpaperFavorite(id)) return;
              // Flight begin: clear this cycle's away record always (not
              // only on the effect's pending transition, which a remount
              // mid-flight or a same-tick modal toggle can miss).
              starAwayRef.current = false;
              try { await onFavorite(id, !favorite); }
              catch { /* the parent surfaces the failure */ }
              finally { endWallpaperFavorite(id); }
            }}>
            <Star size={14} fill={favorite ? 'currentColor' : 'none'} />
          </button>
        )}
      </div>
      <div className="wallpaper-info">
        <div className="wallpaper-title" title={title}>{title}</div>
        <div className="wallpaper-meta">{kind}{audioReactive && <AudioLines size={12} aria-label="Reacts to sound" />}</div>
        <div className="wallpaper-actions">
          <button ref={applyRef} type="button" className="button wallpaper-apply" disabled={!canApply || active || applying || removing}
            aria-label={`${active ? 'Currently using' : applying ? 'Applying' : 'Set as wallpaper:'} ${title}`}
            onFocus={() => { applyHadFocusRef.current = true; pointerAwayRef.current = false; applyAwayRef.current = false; starHadFocusRef.current = false; }}
            onBlur={(event) => {
              // Moving focus to a real control outside this card ends recovery
              // rights; losing it to <body> (our own disable) keeps them.
              const next = event.relatedTarget as Node | null;
              const card = safeClosestElement(event.currentTarget, '.wallpaper-card');
              if (next && !safeContains(card, next) && !inModal(next)) applyHadFocusRef.current = false;
            }}
            onClick={() => {
              // Full predicate (a dispatched click reaches a disabled
              // button): refuse exactly what the disabled prop refuses.
              if (removing || isWallpaperRemoving(id) || !canApply || active || applying) return;
              // Flight begin: clear this cycle's away record always.
              applyAwayRef.current = false;
              onApply(id);
            }}>
            {active ? <><Check size={13} />Current</> : applying ? 'Applying…' : 'Set as wallpaper'}
          </button>
          {onDetails && (
            <button type="button" className="icon-button wallpaper-details-button" aria-label={`Details for ${title}`}
              title="Details" onClick={() => onDetails(id)}>
              <Info size={15} />
            </button>
          )}
        </div>
      </div>
    </article>
  );
};

/** Memoized: with stable callbacks a store update only re-renders the cards whose data changed. */
export const WallpaperCard = React.memo(WallpaperCardBase);

export interface DownloadCardProps {
  workshopId: string;
  title: string;
  preview: string | null | undefined;
  /** 0..100 */
  percent: number;
  failed?: boolean;
  error?: string | null;
  cancelling?: boolean;
  /** A retry is already running: its button is inert until it settles. */
  retrying?: boolean;
  tabIndex?: 0 | -1;
  onCancel: (workshopId: string) => void;
  onRetry: (workshopId: string) => void;
  onDismiss: (workshopId: string) => void;
  /** Notified on unmount so the host can drop a stale focused-card record. */
  onCardUnmount?: (workshopId: string) => void;
}

/** A Workshop download in the library grid: grayed out, with a progress bar until it is installed. */
const DownloadCardBase: React.FC<DownloadCardProps> = ({
  workshopId, title, preview, percent, failed, error, cancelling, retrying, tabIndex = 0, onCancel, onRetry, onDismiss, onCardUnmount,
}) => {
  // Unmount cleanup: clear the host's focused-id record for this card so a
  // later settle for ANOTHER card is not blocked by this card's stale id.
  // The callback/id live in refs and cleanup runs only on real unmount
  // (empty deps): an identity change of onCardUnmount while mounted must
  // not run the cleanup and spuriously clear the host's records.
  const onCardUnmountRef = useRef(onCardUnmount);
  onCardUnmountRef.current = onCardUnmount;
  const workshopIdRef = useRef(workshopId);
  workshopIdRef.current = workshopId;
  useEffect(() => () => { onCardUnmountRef.current?.(workshopIdRef.current); }, []);
  const pct = Number.isFinite(percent) ? Math.max(0, Math.min(100, Math.round(percent))) : 0;
  return (
    <article className={`wallpaper-card is-downloading${failed ? ' is-failed' : ''}`} aria-busy={!failed} data-workshop-id={workshopId}>
      <div className="wallpaper-media">
        {/* Focusable for arrow-key moves through the grid; there is nothing to apply yet. */}
        <div className="wallpaper-select" data-grid-select="" tabIndex={tabIndex} role="img"
          aria-label={failed ? `${title}, download failed` : `${title}, downloading ${pct}%`}>
          <Thumb src={preview} alt="" height="auto" lazy />
        </div>
        <div className="wallpaper-progress" aria-hidden={failed ? 'true' : undefined}>
          <span className="wallpaper-progress-label">{failed ? 'Download failed' : `Downloading ${pct}%`}</span>
          {!failed && (
            <div className="progress" role="progressbar" aria-label={`Downloading ${title}`}
              aria-valuemin={0} aria-valuemax={100} aria-valuenow={pct}>
              <div style={{ width: `${pct}%` }} />
            </div>
          )}
        </div>
      </div>
      <div className="wallpaper-info">
        <div className="wallpaper-title" title={title}>{title}</div>
        <div className="wallpaper-meta" title={failed ? error ?? undefined : undefined}>
          {failed ? (error || 'Download failed') : 'Workshop download'}
        </div>
        <div className="wallpaper-actions">
          {failed ? (
            <>
              <button type="button" className="button wallpaper-apply" disabled={retrying} aria-label={`Retry download: ${title}`} aria-busy={retrying} onClick={() => onRetry(workshopId)}>{retrying ? 'Retrying…' : 'Retry'}</button>
              <button type="button" className="button" disabled={retrying} aria-label={`Dismiss download: ${title}`} onClick={() => onDismiss(workshopId)}>Dismiss</button>
            </>
          ) : (
            <button type="button" className="button wallpaper-apply" disabled={cancelling}
              aria-label={`Cancel download: ${title}`} onClick={() => onCancel(workshopId)}>
              {cancelling ? 'Cancelling…' : 'Cancel download'}
            </button>
          )}
        </div>
      </div>
    </article>
  );
};

export const DownloadCard = React.memo(DownloadCardBase);
