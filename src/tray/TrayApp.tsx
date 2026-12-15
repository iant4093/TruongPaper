import { Dropdown } from '../components/Dropdown';
// src/tray/TrayApp.tsx
import React, { useEffect, useRef, useState } from 'react';
import { WebviewWindow, getCurrentWebviewWindow } from '@tauri-apps/api/webviewWindow';
import { open } from '@tauri-apps/plugin-shell';
import { Thumb } from '../components/ui';
import { OFFLINE_NOTICE, formatBytes, photoAlbumTitle, photoPreviewSrc, safeAlbumUrl, sourceKey, WALLPAPER_TYPE_LABEL, wallpaperPreviewSrc } from '../lib/format';
import { currentWallpaperForMonitor, useAppStore } from '../store/useAppStore';
import type { MonitorInfo, PhotoStatus, WallpaperSource } from '../types/ipc';
import { LoadErrorCard } from '../components/LoadErrorCard';
import { FeedbackHost } from '../components/Feedback';
import { CancelledError } from '../store/feedback';

/** Guarded error text (mirrors `safeErrorText` in `../tray/tray-main`): each
 *  read (`instanceof`, the `message` getter, `String(...)`) is isolated, so a
 *  revoked proxy, a throwing `message`/`toString` getter, or a null-prototype
 *  throw degrades to the fallback instead of throwing while a catch is
 *  surfacing the error. Used in EVERY catch below in place of raw
 *  `String(error)`. */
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

/** Guarded cancelled check: `instanceof` itself can throw on a revoked
 *  proxy, which must never escape a catch while classifying the error. */
const isCancelledError = (error: unknown): boolean => {
  try { return error instanceof CancelledError; } catch { return false; }
};

export const TrayApp: React.FC = () => {
  const initAppListeners = useAppStore((s) => s.initAppListeners);
  const photoStatus = useAppStore((s) => s.photoStatus);
  const monitors = useAppStore((s) => s.monitors);
  const wallpapers = useAppStore((s) => s.wallpapers);
  const selectedMonitorId = useAppStore((s) => s.selectedMonitorId);
  const playbackNext = useAppStore((s) => s.playbackNext);
  const applyMonitorSource = useAppStore((s) => s.applyMonitorSource);
  const setPhotoFavorite = useAppStore((s) => s.setPhotoFavorite);
  const blacklistAndSkipPhoto = useAppStore((s) => s.blacklistAndSkipPhoto);
  const setPlaybackPaused = useAppStore((s) => s.setPlaybackPaused);
  const retryPhotoNow = useAppStore((s) => s.retryPhotoNow);
  const selectMonitor = useAppStore((s) => s.selectMonitor);
  const wallpaperErrors = useAppStore((s) => s.wallpaperErrors);
  const dismissWallpaperError = useAppStore((s) => s.dismissWallpaperError);
  const refreshLive = useAppStore((s) => s.refreshLive);
  const nextRef = useRef<HTMLButtonElement>(null);
  // Per-monitor in-flight marks: switching displays mid-action must not show
  // (or clear) another display's busy state.
  const [switchingMonitorIds, setSwitchingMonitorIds] = useState<ReadonlySet<string>>(new Set());
  // For playbackNext (Next photo / Next in playlist): the busy mark is NOT
  // cleared when the command settles — the item change lands afterwards via
  // wallpaper://changed. Remember the active-item tuple at click time; the
  // watcher below clears the mark only when that monitor's item changes.
  const pendingSwitchTuplesRef = useRef(new Map<string, { token: number; tuple: string }>());
  const switchAttemptSeqRef = useRef(0);
  const switchFailsafeTimersRef = useRef(new Map<string, number>());
  useEffect(() => () => {
    // Per-timer guarded cleanup: one throwing `clearTimeout` (or a hostile
    // map read/clear) must not skip the remaining timers or escape unmount.
    let timers: Array<[string, number]> = [];
    try { timers = [...switchFailsafeTimersRef.current.entries()]; } catch { timers = []; }
    for (const [, timer] of timers) {
      try { window.clearTimeout(timer); } catch { /* per-timer isolation */ }
    }
    try { switchFailsafeTimersRef.current.clear(); } catch { /* map already gone */ }
  }, []);
  const itemTuple = (m: MonitorInfo | undefined, ps: PhotoStatus | null | undefined): string => {
    // Guarded: a hostile monitor/photo entry (throwing `activeSource` /
    // `monitorId` getter, a nullish source) degrades to the empty tuple
    // instead of escaping the watcher/showPhotos paths.
    try {
      return m ? `${sourceKey(m.activeSource)}|${m.activeWallpaperId ?? ''}|${ps?.currentPhotoByMonitor?.[m.monitorId]?.id ?? ''}` : '';
    } catch { return ''; }
  };
  const [pausingMonitorIds, setPausingMonitorIds] = useState<ReadonlySet<string>>(new Set());
  // Photo-favorite write in flight, keyed by photo id: a second click while
  // the write runs must not race a duplicate toggle.
  const [favoritePendingId, setFavoritePendingId] = useState<string | null>(null);
  const [actionError, setActionError] = useState<string | null>(null);
  // Focus-refresh sequence: a refresh started on focus may only clear/set the
  // action error while it is still the latest word — a newer action (or a
  // newer focus) supersedes it.
  const refreshSeqRef = useRef(0);
  const run = (action: () => Promise<unknown>, landed?: (state: { photoStatus: PhotoStatus | null }) => boolean) => {
    const seq = ++refreshSeqRef.current;
    setActionError(null);
    // Promise-normalized invocation: a SYNCHRONOUS throw from `action()`
    // (or a non-promise return, e.g. a foreign store action replacing
    // `retryPhotoNow`) must land in the same catch below instead of
    // escaping the click handler — and so a `.finally` the caller attached
    // to its own normalized action promise always runs.
    let actionPromise: Promise<unknown>;
    try {
      actionPromise = Promise.resolve(action());
    } catch (error) {
      actionPromise = Promise.reject(error);
    }
    actionPromise.catch(async (error) => {
      // A parked untrusted-Application prompt (rendered below) owns that outcome;
      // showing "CancelledError" here would be noise next to the dialog.
      // Seq-guarded: a stale action settling after a newer one spoke must not
      // overwrite the current error state.
      if (seq !== refreshSeqRef.current) return;
      // Several actions await a follow-up photo-status refresh after their
      // own invoke: that refresh failing does not mean the action failed.
      // Re-read live state once (like the retry/hide paths) and suppress the
      // error when the caller's landed check passes against the fresh state.
      if (landed) {
        try { await refreshLive(); } catch { /* fall through to the live check */ }
        // The landed check itself is wrapped safe: a throwing `getState()`
        // or a hostile state/entry read inside the caller's landed body
        // degrades to "not landed" (the original error still surfaces
        // below) instead of escaping this catch as an unhandled rejection.
        let landedOk = false;
        try { landedOk = seq === refreshSeqRef.current && landed(useAppStore.getState()); } catch { landedOk = false; }
        if (landedOk) return;
      }
      if (seq === refreshSeqRef.current && !isCancelledError(error)) setActionError(safeErrorText(error));
    });
  };

  const [initAttempt, setInitAttempt] = useState(0);
  const initFailedRef = useRef(false);
  // Init-attempt token: only the LATEST init attempt may write
  // initFailedRef — a zombie attempt settling late (after a newer attempt
  // already spoke) must neither resurrect a stale failure nor clear a
  // newer attempt's failure.
  const initSeqRef = useRef(0);
  // Bounds the automatic while-focused init retry (see the failure catch
  // below): one retry per continuous focused period, re-armed by a
  // genuine focus gain / focusin so a persistently failing init cannot
  // spin in a tight retry loop.
  const initRetryWhileFocusedRef = useRef(false);
  /** Guarded focus read: a throwing `hasFocus` falls back to visibility. */
  const isDocumentFocused = (): boolean => {
    try { return document.hasFocus(); } catch {
      try { return !document.hidden; } catch { return false; }
    }
  };
  useEffect(() => {
    let cancelled = false;
    let cleanup: (() => void) | undefined;
    const seq = ++refreshSeqRef.current;
    const initSeq = ++initSeqRef.current;
    // Promise-normalized through the `.catch` path below: a SYNCHRONOUS
    // throw from `initAppListeners` (or a non-promise return) must land in
    // the same failure handling (initFailed) instead of escaping the
    // effect — `Promise.resolve(...)` tames the non-promise case and the
    // try/catch routes a sync throw into a rejected promise.
    let initPromise: Promise<unknown>;
    try {
      initPromise = Promise.resolve(initAppListeners({ light: true }));
    } catch (error) {
      initPromise = Promise.reject(error);
    }
    void initPromise
      .then((fn) => {
        if (initSeq === initSeqRef.current) initFailedRef.current = false;
        // A successful (re)init clears the init-failure error it supersedes,
        // seq-guarded so a newer action's error is never erased. The focus
        // handler's refresh seq is captured before this effect runs, so a
        // focus-triggered retry's own seq is the latest capture here.
        if (!cancelled && seq === refreshSeqRef.current) setActionError(null);
        // Guarded cleanup capture/call: a non-function resolution (or a
        // throwing cleanup) must not trip the failure path below.
        const cleanupFn = typeof fn === 'function' ? fn as () => void : undefined;
        if (cancelled) {
          try { cleanupFn?.(); } catch { /* already gone */ }
        } else cleanup = cleanupFn;
      })
      .catch((error) => {
        // Remember the failure: the focus handler below re-attempts init on
        // the next focus instead of leaving listeners dead until remount.
        if (initSeq === initSeqRef.current) {
          initFailedRef.current = true;
          // While-focused retry (checked ON FAILURE SET): the registration
          // completion check below only ran once, so a failure settling
          // after it — while the popover sits open and already focused,
          // with no further focus transition coming — re-triggers the
          // listener retry right here, bounded to one automatic retry
          // per continuous focused period.
          try {
            if (isDocumentFocused() && !initRetryWhileFocusedRef.current) {
              initRetryWhileFocusedRef.current = true;
              initFailedRef.current = false;
              setInitAttempt((n) => n + 1);
            }
          } catch { /* a hostile focus read never escapes the catch */ }
        }
        if (!cancelled && seq === refreshSeqRef.current) setActionError(`Could not load TruongPaper status: ${safeErrorText(error)}`);
      });
    return () => {
      cancelled = true;
      try {
        if (typeof cleanup === 'function') cleanup();
      } catch { /* already gone */ }
    };
  }, [initAppListeners, initAttempt]);

  // The popover keeps its own store, so reload edits made in Studio each time it opens.
  useEffect(() => {
    let unlisten: (() => void) | undefined;
    let windowFocusFallback: (() => void) | null = null;
    let cancelled = false;
    const onFocusIn = (): void => {
      // focusin recovery: the window may ALREADY be focused (so no
      // focus/focusChanged transition ever fires) when init failed; the
      // next element focus inside the popover retries listener init and
      // re-arms the bounded while-focused retry.
      try {
        if (initFailedRef.current) {
          initFailedRef.current = false;
          initRetryWhileFocusedRef.current = false;
          setInitAttempt((n) => n + 1);
        }
      } catch { /* a hostile ref read never escapes the listener */ }
    };
    const onFocused = () => {
      // A genuine focus gain re-arms the bounded while-focused retry.
      try { initRetryWhileFocusedRef.current = false; } catch { /* ref write guarded */ }
      // A failed listener init retries on focus (once per failure).
      if (initFailedRef.current) {
        initFailedRef.current = false;
        setInitAttempt((n) => n + 1);
      }
      // Only what changes while the popover is closed; library and settings arrive by event.
      // Seq-guarded: a stale refresh must not clear a newer action's error
      // (or overwrite it with its own) when it finally settles.
      const seq = ++refreshSeqRef.current;
      // Promise-normalized: a synchronous throw (or non-promise return)
      // from `refreshLive` must land in the catch below instead of
      // escaping `onFocused` and skipping the trust-prompt focus guard.
      let refreshPromise: Promise<unknown>;
      try {
        refreshPromise = Promise.resolve(refreshLive());
      } catch (error) {
        refreshPromise = Promise.reject(error);
      }
      refreshPromise
        .then(() => { if (seq === refreshSeqRef.current) setActionError(null); })
        .catch((error) => { if (seq === refreshSeqRef.current) setActionError(safeErrorText(error)); });
      // Never move focus behind a pending trust prompt: it owns focus while open.
      // The store slot alone isn't enough — the wrapper-held prompt stays mounted
      // (with its backdrop) while a confirm is in flight after the slot cleared.
      let promptOpen = false;
      try { promptOpen = !!useAppStore.getState()?.pendingUntrustedApplication; } catch { promptOpen = false; }
      if (!promptOpen) {
        try { promptOpen = !!document.querySelector('.tray-shell .modal-backdrop'); } catch { promptOpen = false; }
      }
      if (!promptOpen) {
        // Guarded: a throwing ref read or `focus()` must never escape the
        // focus handler (it would skip the remaining focus handling).
        try { nextRef.current?.focus(); } catch { /* focus is best-effort */ }
      }
    };
    // DOM-focus fallback registration, shared by the asynchronous
    // registration-failure path below and the synchronous one: a
    // registration failure must not silently disable focus handling
    // forever, so fall back to the DOM window focus event with the same
    // retry + refresh + focus behavior. Fully guarded: every read/write
    // degrades instead of escaping into a promise catch or the effect.
    const registerDomFocusFallback = (): void => {
      try {
        if (cancelled) return;
        windowFocusFallback = onFocused;
        try { window.addEventListener('focus', windowFocusFallback); } catch { /* no window events */ }
        // Already-focused retry, mirrored from the registration-success
        // completion below: the DOM focus event never fires for the focus
        // already held, so a failed init would never retry while focused.
        let focusedNow = false;
        try { focusedNow = document.hasFocus(); } catch {
          try { focusedNow = !document.hidden; } catch { focusedNow = false; }
        }
        try {
          if (focusedNow && initFailedRef.current) {
            initFailedRef.current = false;
            setInitAttempt((n) => n + 1);
          }
        } catch { /* a hostile ref read never escapes the fallback */ }
      } catch { /* fallback registration never escapes */ }
    };
    // Guarded constructor + call: a SYNCHRONOUS throw from
    // `getCurrentWebviewWindow()` or `.onFocusChanged(...)` (including a
    // non-promise return whose `.then` access throws) must not escape
    // the effect — it lands in the same DOM fallback as an asynchronous
    // registration failure, the `focusin` listeners below still
    // register, and the effect cleanup is always returned.
    try {
      // Promise-normalized registration: `Promise.resolve(...)` tames a
      // non-promise return (whose `.then` access would throw) or a hostile
      // thenable, so the chain below always exists and a registration
      // failure (sync throw above, rejection here) lands in the same DOM
      // fallback instead of escaping the effect.
      void Promise.resolve(getCurrentWebviewWindow()
        .onFocusChanged(({ payload: focused }) => { if (focused) onFocused(); }))
        .then((fn) => {
          if (cancelled) {
            try { if (typeof fn === 'function') fn(); } catch { /* already gone */ }
            return;
          }
          unlisten = fn;
          // Already focused when registration lands: no false→true transition
          // will ever fire for this focus, so a failed init would otherwise
          // never retry while the popover sits open and focused.
          let focusedNow = false;
          try { focusedNow = document.hasFocus(); } catch {
            // Guarded fallback: a throwing `document.hidden` read must not
            // escape this `.then` (it would reject into the DOM-fallback
            // `.catch` below and lose the registration entirely).
            try { focusedNow = !document.hidden; } catch { focusedNow = false; }
          }
          if (focusedNow && initFailedRef.current) {
            initFailedRef.current = false;
            setInitAttempt((n) => n + 1);
          }
        })
        .catch(() => registerDomFocusFallback());
    } catch {
      registerDomFocusFallback();
    }
    try { window.addEventListener('focusin', onFocusIn); } catch { /* no window events */ }
    try { document.addEventListener('focusin', onFocusIn); } catch { /* no document events */ }
    return () => {
      cancelled = true;
      try {
        if (typeof unlisten === 'function') unlisten();
      } catch { /* already gone */ }
      if (windowFocusFallback) {
        try { window.removeEventListener('focus', windowFocusFallback); } catch { /* already gone */ }
      }
      try { window.removeEventListener('focusin', onFocusIn); } catch { /* already gone */ }
      try { document.removeEventListener('focusin', onFocusIn); } catch { /* already gone */ }
    };
  }, [refreshLive]);

  // Escape closes the popover.
  useEffect(() => {
    const onKey = (event: KeyboardEvent) => {
      // Guarded hide: a synchronous throw from `getCurrentWebviewWindow()`
      // or `.hide()` (or a non-promise return whose `.catch` access would
      // throw) must never escape the keydown listener.
      try {
        if (event.key !== 'Escape') return;
        let hidePromise: Promise<unknown>;
        try {
          hidePromise = Promise.resolve(getCurrentWebviewWindow().hide());
        } catch { return; }
        void hidePromise.catch(() => {});
      } catch { /* a hostile event read never escapes the listener */ }
    };
    try { document.addEventListener('keydown', onKey); } catch { /* no document events */ }
    return () => {
      try { document.removeEventListener('keydown', onKey); } catch { /* already gone */ }
    };
  }, []);

  const activeMonitor = ((): MonitorInfo | undefined => {
    // Guarded derivation: a foreign non-array list, a hostile iteration
    // step, or a throwing per-entry `monitorId` getter degrades instead of
    // escaping render into the tray boundary. Only USABLE entries count
    // (a non-empty string `monitorId`, read once per entry): the match is
    // the first usable entry naming the selected monitor, and the fallback
    // is the first usable entry overall — never a raw `monitors[0]` whose
    // id may be empty/non-string/throwing (an unusable active id would
    // also suppress the auto-reselect effect below).
    try {
      if (!Array.isArray(monitors)) return undefined;
      let selectedUsable: string | undefined;
      try {
        selectedUsable = typeof selectedMonitorId === 'string' && selectedMonitorId
          ? selectedMonitorId : undefined;
      } catch { selectedUsable = undefined; }
      let firstUsable: MonitorInfo | undefined;
      for (const monitor of monitors) {
        let id: unknown;
        try { id = monitor?.monitorId; } catch { continue; }
        if (typeof id !== 'string' || !id) continue;
        if (firstUsable === undefined) firstUsable = monitor;
        if (selectedUsable !== undefined && id === selectedUsable) return monitor;
      }
      return firstUsable;
    } catch {
      // Hostile iteration step: fall back to an index scan for the first
      // usable entry (index reads may still work when iteration throws).
      try {
        if (!Array.isArray(monitors)) return undefined;
        for (let i = 0; i < monitors.length; i += 1) {
          let candidate: MonitorInfo | undefined;
          try { candidate = monitors[i]; } catch { continue; }
          let id: unknown;
          try { id = candidate?.monitorId; } catch { continue; }
          if (typeof id === 'string' && id) return candidate;
        }
        return undefined;
      } catch { return undefined; }
    }
  })();
  const activeMonitorId = ((): string | undefined => {
    try {
      const id: unknown = activeMonitor?.monitorId;
      // Usable-only: an empty-string id reads as no active monitor, so the
      // auto-reselect effect below fires on the first usable fallback.
      return typeof id === 'string' && id ? id : undefined;
    } catch { return undefined; }
  })();
  const isPaused = ((): boolean => {
    try { return !!activeMonitor?.userPaused; } catch { return false; }
  })();
  // Guarded monitor snapshot for the display dropdown / name below: the
  // list and each entry's `monitorId`/`name` are read under their own
  // guards (a throwing getter degrades that FIELD to '' — the entry, and
  // therefore the dropdown's count, is preserved, mirroring App's
  // monitorKey encoding) instead of escaping render. Mirrors the guarded
  // `activeMonitor` derivation above.
  const guardedMonitorOptions = ((): Array<readonly [string, string]> => {
    const out: Array<readonly [string, string]> = [];
    try {
      if (!Array.isArray(monitors)) return out;
      for (const monitor of monitors) {
        let id: unknown;
        try { id = monitor?.monitorId; } catch { id = undefined; }
        // Exclude non-usable ids: an entry whose monitorId is not a
        // non-empty string can never be selected/displayed as the active
        // display, so it does not belong in the dropdown options.
        if (typeof id !== 'string' || id.length === 0) continue;
        let name: unknown;
        try { name = monitor?.name; } catch { name = undefined; }
        out.push([id, typeof name === 'string' ? name : ''] as const);
      }
    } catch { /* hostile list iteration: keep the entries read so far */ }
    return out;
  })();
  const activeMonitorName = ((): string | undefined => {
    try {
      const name: unknown = activeMonitor?.name;
      return typeof name === 'string' ? name : undefined;
    } catch { return undefined; }
  })();
  const { wallpaper: currentWallpaper, photo: currentPhoto } =
    currentWallpaperForMonitor(activeMonitor, wallpapers, photoStatus);
  const activeSourceKind = ((): string | undefined => {
    try { return activeMonitor?.activeSource?.kind; } catch { return undefined; }
  })();
  const isPlaylist = activeSourceKind === 'playlist';
  const canRotate = isPlaylist || activeSourceKind === 'photo_api';
  // Derived from the SUBSCRIBED photoStatus snapshot above (no second
  // selector): guarded per read so a throwing `albumTitles` getter (or a
  // foreign non-object value) degrades to undefined instead of escaping
  // render into the tray boundary.
  const albumTitles = ((): Record<string, string> | undefined => {
    try {
      const value: unknown = photoStatus?.albumTitles;
      return value && typeof value === 'object' && !Array.isArray(value)
        ? value as Record<string, string> : undefined;
    } catch { return undefined; }
  })();
  // Guarded current-item derivations: every field read (`title`,
  // `albumSlug`, `filePath` via the preview helpers, `type`/`bytes`,
  // photo dims/`isFavorite`) is captured under its own guard — a throwing
  // getter on a seeded/foreign entry degrades that leg to its fallback
  // instead of escaping render into the tray boundary.
  const currentPhotoIsFavorite = ((): boolean => {
    try { return !!currentPhoto?.isFavorite; } catch { return false; }
  })();
  const currentTitle = ((): string => {
    let wallpaperTitle: unknown;
    try { wallpaperTitle = currentWallpaper?.title; } catch { wallpaperTitle = undefined; }
    // Blank (empty/whitespace-only) titles fall through like a missing one.
    if (typeof wallpaperTitle === 'string' && wallpaperTitle.trim()) return wallpaperTitle;
    if (currentPhoto) {
      try {
        const photoTitle: unknown = photoAlbumTitle(currentPhoto, albumTitles);
        if (typeof photoTitle === 'string' && photoTitle.trim()) return photoTitle;
      } catch { /* fall through to the default */ }
    }
    return 'No wallpaper selected';
  })();
  const currentPreview = ((): string | undefined => {
    try {
      const wallpaperSrc = wallpaperPreviewSrc(currentWallpaper);
      if (wallpaperSrc) return wallpaperSrc;
    } catch { /* fall through to the photo preview */ }
    try { return photoPreviewSrc(currentPhoto); } catch { return undefined; }
  })();
  const currentDetails = ((): string | null => {
    try {
      if (currentWallpaper) {
        let typeLabel: string | undefined;
        try {
          const type: unknown = currentWallpaper.type;
          typeLabel = typeof type === 'string' && Object.hasOwn(WALLPAPER_TYPE_LABEL, type)
            ? WALLPAPER_TYPE_LABEL[type as keyof typeof WALLPAPER_TYPE_LABEL] : undefined;
        } catch { typeLabel = undefined; }
        let bytes: unknown;
        try { bytes = currentWallpaper.bytes; } catch { bytes = undefined; }
        return `${typeLabel ?? 'Wallpaper'} · ${formatBytes(typeof bytes === 'number' ? bytes : 0)}`;
      }
      let width: unknown;
      let height: unknown;
      try { width = currentPhoto?.width; } catch { width = undefined; }
      try { height = currentPhoto?.height; } catch { height = undefined; }
      if (width && height) {
        let bytes: unknown;
        try { bytes = currentPhoto?.bytes; } catch { bytes = undefined; }
        return `${String(width)} × ${String(height)} · ${formatBytes(typeof bytes === 'number' ? bytes : 0)}`;
      }
      return null;
    } catch { return null; }
  })();
  // Guarded photo-status legs for the cache line below (throwing
  // `cachedBytes`/`offline` getters degrade to 0/false, never render).
  const hasPhotoStatus = ((): boolean => {
    try { return !!photoStatus; } catch { return false; }
  })();
  const photoCachedBytes = ((): number => {
    try {
      const value: unknown = photoStatus?.cachedBytes;
      return typeof value === 'number' ? value : 0;
    } catch { return 0; }
  })();
  const photoOffline = ((): boolean => {
    try { return !!photoStatus?.offline; } catch { return false; }
  })();

  const loadFailure = ((): typeof wallpaperErrors[string] | undefined => {
    try {
      if (!activeMonitorId) return undefined;
      const map: unknown = wallpaperErrors;
      if (!map || typeof map !== 'object') return undefined;
      // OWN-property only: an inherited entry (Object.prototype pollution,
      // a prototype-carried error for this monitor id) must not pose as
      // this display's live load failure. `hasOwn` is guarded by the
      // surrounding try (a hostile map/proxy degrades to no failure).
      if (!Object.hasOwn(map as Record<string, unknown>, activeMonitorId)) return undefined;
      return (map as Record<string, typeof wallpaperErrors[string] | undefined>)[activeMonitorId];
    } catch { return undefined; }
  })();
  const failedTitle = loadFailure
    ? ((): string => {
        try {
          const wid: unknown = loadFailure.wallpaperId;
          const hit = Array.isArray(wallpapers) ? wallpapers.find((w) => { try { return !!w && w.wallpaperId === wid; } catch { return false; } }) : undefined;
          return typeof hit?.title === 'string' && hit.title ? hit.title : 'Wallpaper';
        } catch { return 'Wallpaper'; }
      })()
    : '';
  const loadFailureMessage = ((): string => {
    try {
      const m: unknown = loadFailure?.message;
      return typeof m === 'string' && m ? m : 'Wallpaper failed to load';
    } catch { return 'Wallpaper failed to load'; }
  })();
  // Scoped per monitor (a set, not a single id): two displays' retries can
  // overlap after a mid-retry switch, and neither may clear or inherit the
  // other's "Trying…" mark.
  const [retryingMonitorIds, setRetryingMonitorIds] = useState<ReadonlySet<string>>(new Set());
  const retryingLoad = !!activeMonitorId && retryingMonitorIds.has(activeMonitorId);
  const switching = !!activeMonitorId && switchingMonitorIds.has(activeMonitorId);
  const retryLoad = () => {
    if (!activeMonitor || !loadFailure || retryingLoad) return;
    // The display's own source (a playlist stays a playlist), not only the item that failed.
    // Guarded capture: a throwing `activeSource`/`monitorId` getter (or a
    // foreign non-object source / non-string id) aborts the retry instead
    // of escaping the click handler — the failure card stays up.
    let source: WallpaperSource;
    let monitorId: string;
    try {
      const capturedSource: unknown = activeMonitor.activeSource;
      const capturedMonitorId: unknown = activeMonitor.monitorId;
      if (!capturedSource || typeof capturedSource !== 'object'
        || typeof capturedMonitorId !== 'string' || !capturedMonitorId) return;
      source = capturedSource as WallpaperSource;
      monitorId = capturedMonitorId;
    } catch { return; }
    // Mutually exclusive with an in-flight Next/switch on this display.
    if (switchingMonitorIds.has(monitorId)) return;
    // Keep the card until the retry settles so a failure doesn't lose it (and its error).
    const failureAtStart = loadFailure;
    const seq = ++refreshSeqRef.current;
    setRetryingMonitorIds((set) => new Set(set).add(monitorId));
    setActionError(null);
    // Promise-normalized invocation: a synchronous throw (or non-promise
    // return) from `applyMonitorSource` must still land in the chain
    // below so the `finally` that clears this display's retrying mark is
    // ALWAYS attached (a sync throw before `.then` would strand it).
    let applyPromise: Promise<unknown>;
    try {
      applyPromise = Promise.resolve(applyMonitorSource(monitorId, source));
    } catch (error) {
      applyPromise = Promise.reject(error);
    }
    applyPromise
      // Dismiss only the error instance captured at retry start: a fresh error
      // landing during the retry must survive this settle.
      .then(() => {
        // Success leg: dismiss ONLY the captured error instance, wrapped
        // Promise-normalized in its OWN try — a sync throw (or a rejecting
        // thenable from a foreign `dismissWallpaperError` replacement) must
        // not escape this `.then` as an unhandled rejection or land in the
        // failure `.catch` below as a bogus retry failure.
        let stillCaptured = false;
        try { stillCaptured = useAppStore.getState().wallpaperErrors?.[monitorId] === failureAtStart; } catch { stillCaptured = false; }
        if (!stillCaptured) return;
        try { void Promise.resolve(dismissWallpaperError(monitorId)).catch(() => {}); } catch { /* hostile dismiss: keep card */ }
      })
      .catch(async (error) => {
        // Like the Next path: the retry may have landed with only its
        // follow-up refresh failing. Re-read live state once; if the error
        // instance captured at retry start is gone (landed/cleared), the
        // retry worked — no error over a successful retry.
        try { await refreshLive(); } catch { /* fall through to the live check */ }
        const landed = ((): boolean => { try { return useAppStore.getState().wallpaperErrors?.[monitorId] === undefined; } catch { return false; } })();
        if (!landed && seq === refreshSeqRef.current && !isCancelledError(error)) setActionError(safeErrorText(error));
      })
      .finally(() => setRetryingMonitorIds((set) => { const next = new Set(set); next.delete(monitorId); return next; }));
  };
  const switchDisplay = (monitorId: string) => {
    // The previous display's error/retry state must not follow the switch.
    refreshSeqRef.current += 1;
    setActionError(null);
    // Promise-normalized/guarded: a synchronous throw from `selectMonitor`
    // (or a rejecting thenable returned by a foreign/async replacement)
    // must not escape the dropdown handler or the auto-reselect effect —
    // selection is best-effort and the next landing repairs it.
    try {
      void Promise.resolve(selectMonitor(monitorId)).catch(() => {});
    } catch { /* selection is best-effort */ }
  };
  // Automatic reselection (the selected display vanished; activeMonitor fell
  // back to the first remaining display) routes through switchDisplay's
  // clearing too, so the previous display's action error cannot follow it.
  useEffect(() => {
    if (activeMonitorId) switchDisplay(activeMonitorId);
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [activeMonitorId]);

  const showPhotos = async () => {
    // Next is ignored while a load retry is in flight on this display
    // (mutual exclusion with Retry), and while a switch is already running.
    if (!activeMonitorId || switching || retryingLoad) return;
    const monitorId = activeMonitorId;
    const seq = ++refreshSeqRef.current;
    const beforeTuple = itemTuple(activeMonitor, photoStatus);
    setSwitchingMonitorIds((set) => new Set(set).add(monitorId));
    setActionError(null);
    if (canRotate) {
      // playbackNext: keep the mark until the monitor's active item
      // actually changes (watcher below) — clearing on command settle
      // would re-enable Next before wallpaper://changed lands and invite
      // a double-advance. A rejection clears it in the catch instead.
      const attemptToken = ++switchAttemptSeqRef.current;
      // Guarded set leg: a hostile/replaced pending map (throwing `set` or
      // ref read) must not escape `showPhotos` before the failsafe and the
      // `playbackNext` advance run — the catch/failsafe legs below treat a
      // missing entry as this attempt's to clear.
      try {
        pendingSwitchTuplesRef.current.set(monitorId, { token: attemptToken, tuple: beforeTuple });
      } catch { /* no watcher entry: failsafe/catch still clear the mark */ }
      // Failsafe: if the item never changes (identical next item, backend
      // no-op), the watcher can never fire — clear the mark after a bound
      // instead of stranding Next disabled forever (mirrors PlaybackBar).
      // Guarded timer calls: a throwing map read, `clearTimeout`, or
      // `setTimeout` must not escape `showPhotos` before `playbackNext`
      // runs — the failsafe is best-effort, the advance is not.
      try {
        const prevTimer = switchFailsafeTimersRef.current.get(monitorId);
        if (prevTimer !== undefined) {
          try { window.clearTimeout(prevTimer); } catch { /* previous failsafe stays armed */ }
        }
      } catch { /* hostile timer map: arm a fresh failsafe below */ }
      try {
        switchFailsafeTimersRef.current.set(monitorId, window.setTimeout(() => {
          try {
            try { switchFailsafeTimersRef.current.delete(monitorId); } catch { /* map gone */ }
            // Per-leg guarded pending read: an entry READABLE with a
            // different token is a newer attempt's (never clear it); a
            // matching token, an absent entry (the guarded `set` above
            // failed), or an unreadable get/token leg all mean THIS
            // attempt's mark is the one to clear — each leg isolated so a
            // throwing `delete` cannot skip the mark clear (or vice versa).
            let clearOwed = true;
            try {
              const entry: unknown = pendingSwitchTuplesRef.current.get(monitorId);
              if (entry !== undefined && entry !== null) {
                let token: unknown;
                let tokenReadOk = true;
                try { token = (entry as { token?: unknown }).token; } catch { tokenReadOk = false; }
                if (tokenReadOk && token !== attemptToken) clearOwed = false;
              }
            } catch { clearOwed = true; }
            if (clearOwed) {
              try { pendingSwitchTuplesRef.current.delete(monitorId); } catch { /* map gone */ }
              try { setSwitchingMonitorIds((set) => { const next = new Set(set); next.delete(monitorId); return next; }); } catch { /* mark clear best-effort */ }
            }
          } catch { /* a failsafe callback never escapes the timer */ }
        }, 8000));
      } catch { /* no failsafe armed: the watcher/catch below still clear the mark */ }
      const clearSwitchMark = () => {
        // Per-leg guarded (get/token/delete each isolated): only a readable
        // FOREIGN token blocks the clear; a matching token, an absent entry
        // (guarded `set` failed / watcher already spent it), or an
        // unreadable read leg clears this attempt's mark. A throwing
        // `delete` never skips the switching-mark clear.
        let clearOwed = true;
        try {
          const entry: unknown = pendingSwitchTuplesRef.current.get(monitorId);
          if (entry !== undefined && entry !== null) {
            let token: unknown;
            let tokenReadOk = true;
            try { token = (entry as { token?: unknown }).token; } catch { tokenReadOk = false; }
            if (tokenReadOk && token !== attemptToken) clearOwed = false;
          }
        } catch { clearOwed = true; }
        if (!clearOwed) return;
        try { pendingSwitchTuplesRef.current.delete(monitorId); } catch { /* map gone */ }
        try { setSwitchingMonitorIds((set) => { const next = new Set(set); next.delete(monitorId); return next; }); } catch { /* mark clear best-effort */ }
      };
      try {
        await playbackNext(monitorId);
      } catch (error) {
        // Photo rotation and playlist advances alike await a follow-up
        // refresh after the rotate itself: that refresh failing does not
        // mean the item didn't advance. Re-read live state once (for both
        // kinds); if the item tuple moved, the advance worked — don't show
        // the rejection as a failure.
        try { await refreshLive(); } catch { /* fall through to the tuple check */ }
        const fresh = ((): ReturnType<typeof useAppStore.getState> | null => {
          try { return useAppStore.getState(); } catch { return null; }
        })();
        const freshMonitor = ((): MonitorInfo | undefined => {
          if (!fresh) return undefined;
          try {
            return Array.isArray(fresh.monitors)
              ? fresh.monitors.find((m) => { try { return m?.monitorId === monitorId; } catch { return false; } })
              : undefined;
          } catch { return undefined; }
        })();
        if (fresh && freshMonitor && itemTuple(freshMonitor, fresh.photoStatus) !== beforeTuple) {
          clearSwitchMark();
          return;
        }
        clearSwitchMark();
        if (seq === refreshSeqRef.current && !isCancelledError(error)) setActionError(safeErrorText(error));
      }
      return;
    }
    try {
      await applyMonitorSource(monitorId, { kind: 'photo_api' });
    } catch (error) {
      // The apply itself may have succeeded with only its follow-up refresh
      // failing: re-read live state once; if this display is now on photos,
      // the apply worked — no error toast over a successful switch.
      try { await refreshLive(); } catch { /* fall through to the live check */ }
      const fresh = ((): ReturnType<typeof useAppStore.getState> | null => {
        try { return useAppStore.getState(); } catch { return null; }
      })();
      const freshMonitor = ((): MonitorInfo | undefined => {
        if (!fresh) return undefined;
        try {
          return Array.isArray(fresh.monitors)
            ? fresh.monitors.find((m) => { try { return m?.monitorId === monitorId; } catch { return false; } })
            : undefined;
        } catch { return undefined; }
      })();
      const freshKind = ((): unknown => {
        try { return freshMonitor?.activeSource?.kind; } catch { return undefined; }
      })();
      if (freshKind === 'photo_api') {
        if (seq === refreshSeqRef.current) setActionError(null);
      } else if (seq === refreshSeqRef.current && !isCancelledError(error)) setActionError(safeErrorText(error));
    } finally {
      setSwitchingMonitorIds((set) => { const next = new Set(set); next.delete(monitorId); return next; });
    }
  };

  // Clear a playbackNext switching mark only when that monitor's active
  // item actually changes (source / wallpaper id / current photo id) —
  // the store update behind wallpaper://changed — or when the monitor
  // goes away.
  useEffect(() => {
    // Per-leg guarded pending-map ops: the ref read, `size`, `forEach`
    // (and the per-entry `tuple` read inside it), and each `delete` are
    // isolated — a hostile/replaced map leg degrades only that leg (an
    // unreadable `size` still attempts the scan; a throwing entry is
    // skipped, not aborting the remaining monitors; a throwing `delete`
    // keeps that monitor's switching mark for the next pass).
    let pending: Map<string, { token: number; tuple: string }>;
    try {
      const raw: unknown = pendingSwitchTuplesRef.current;
      if (!raw || (typeof raw !== 'object' && typeof raw !== 'function')) return;
      pending = raw as Map<string, { token: number; tuple: string }>;
    } catch { return; }
    let pendingSize: unknown;
    try { pendingSize = pending.size; } catch { pendingSize = undefined; }
    if (pendingSize === 0) return;
    const cleared: string[] = [];
    try {
      pending.forEach((before, monitorId) => {
        try {
          const monitor = ((): MonitorInfo | undefined => {
            try {
              return Array.isArray(monitors)
                ? monitors.find((m) => { try { return m?.monitorId === monitorId; } catch { return false; } })
                : undefined;
            } catch { return undefined; }
          })();
          if (!monitor) { cleared.push(monitorId); return; }
          let beforeTuple: unknown;
          try { beforeTuple = (before as { tuple?: unknown } | null | undefined)?.tuple; } catch { return; }
          if (itemTuple(monitor, photoStatus) !== beforeTuple) cleared.push(monitorId);
        } catch { /* this entry only: keep its pending mark */ }
      });
    } catch { /* hostile forEach: keep the clears collected so far */ }
    if (cleared.length === 0) return;
    const deleted: string[] = [];
    for (const monitorId of cleared) {
      try {
        pending.delete(monitorId);
        deleted.push(monitorId);
      } catch { /* this monitor only: its mark clears on a later pass */ }
    }
    if (deleted.length === 0) return;
    setSwitchingMonitorIds((set) => {
      const next = new Set(set);
      deleted.forEach((monitorId) => next.delete(monitorId));
      return next;
    });
    // itemTuple is a pure function of monitors/photoStatus (recreated each
    // render), so monitors+photoStatus are the real triggers.
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [monitors, photoStatus]);
  // Hide (blacklist-and-skip) shares the switching busy set with Next:
  // Hide is disabled while switching, and Next is disabled while hiding,
  // so the two advancing actions can never run over each other.
  const hidePhoto = async () => {
    if (!activeMonitorId || !currentPhoto || switching || retryingLoad) return;
    const monitorId = activeMonitorId;
    // Guarded capture: a throwing/non-string `id` getter on the current
    // photo aborts the hide instead of escaping the click handler.
    let photoId: string;
    try {
      const capturedId: unknown = currentPhoto.id;
      if (typeof capturedId !== 'string' || !capturedId) return;
      photoId = capturedId;
    } catch { return; }
    const seq = ++refreshSeqRef.current;
    setActionError(null);
    setSwitchingMonitorIds((set) => new Set(set).add(monitorId));
    try { await blacklistAndSkipPhoto(photoId); }
    catch (error) {
      // Like the Next path: the blacklist/skip may have landed with only its
      // follow-up refresh failing. Re-read live state once; if this display's
      // photo has moved on from the hidden one, the skip worked — no error
      // over a successful hide.
      try { await refreshLive(); } catch { /* fall through to the live check */ }
      const fresh = ((): ReturnType<typeof useAppStore.getState> | null => {
        try { return useAppStore.getState(); } catch { return null; }
      })();
      const freshMonitor = ((): MonitorInfo | undefined => {
        if (!fresh) return undefined;
        try {
          return Array.isArray(fresh.monitors)
            ? fresh.monitors.find((m) => { try { return m?.monitorId === monitorId; } catch { return false; } })
            : undefined;
        } catch { return undefined; }
      })();
      const freshPhotoId = ((): string | null => {
        if (!fresh || !freshMonitor) return null;
        try {
          const freshPhoto = currentWallpaperForMonitor(freshMonitor, fresh.wallpapers, fresh.photoStatus).photo;
          const freshId: unknown = freshPhoto?.id;
          return typeof freshId === 'string' ? freshId : null;
        } catch { return photoId; }
      })();
      const advanced = !!freshMonitor && freshPhotoId !== photoId;
      if (!advanced && seq === refreshSeqRef.current && !isCancelledError(error)) setActionError(safeErrorText(error));
    } finally {
      setSwitchingMonitorIds((set) => { const next = new Set(set); next.delete(monitorId); return next; });
    }
  };
  const pausing = !!activeMonitorId && pausingMonitorIds.has(activeMonitorId);
  const togglePause = async () => {
    if (!activeMonitorId || pausing) return;
    const monitorId = activeMonitorId;
    const pausedAtStart = isPaused;
    const seq = ++refreshSeqRef.current;
    setActionError(null);
    setPausingMonitorIds((set) => new Set(set).add(monitorId));
    try { await setPlaybackPaused(!pausedAtStart, monitorId); }
    catch (error) { if (seq === refreshSeqRef.current && !isCancelledError(error)) setActionError(safeErrorText(error)); }
    finally { setPausingMonitorIds((set) => { const next = new Set(set); next.delete(monitorId); return next; }); }
  };

  return (
    <div className="app-window-frame tray-shell" style={{ width: 360, height: 480, padding: 14, display: 'flex', flexDirection: 'column', gap: 10 }}>

      <div style={{ position: 'relative', zIndex: 1, display: 'flex', justifyContent: 'space-between', alignItems: 'center' }}>
        <strong style={{ fontSize: 15, letterSpacing: '-0.01em' }}>TruongPaper</strong>
        <div style={{ display: 'flex', gap: 6 }}>
          <button
            type="button"
            className="button"
            style={{ padding: '5px 12px', fontSize: 12 }}
            onClick={async () => {
              // Bring the main studio window forward, then dismiss this popover.
              const seq = ++refreshSeqRef.current;
              try {
                const studio = await WebviewWindow.getByLabel('main');
                // Each window op is its OWN guarded leg (Promise-normalized,
                // sync throws included): one op failing — a rejecting
                // `show()`, a sync-throwing/non-promise `setFocus()` —
                // must not abort the remaining ops or skip dismissing
                // this popover, and must not surface as an action error
                // over a best-effort bring-to-front.
                const safeWindowOp = async (op: () => unknown): Promise<void> => {
                  try { await Promise.resolve(op()); } catch { /* this op only */ }
                };
                if (studio) {
                  await safeWindowOp(() => studio.unminimize());
                  await safeWindowOp(() => studio.show());
                  await safeWindowOp(() => studio.setFocus());
                }
                await safeWindowOp(() => getCurrentWebviewWindow().hide());
              } catch (error) { if (seq === refreshSeqRef.current) setActionError(safeErrorText(error)); }
            }}
          >
            Studio
          </button>
        </div>
      </div>

      {guardedMonitorOptions.length > 1 && (
        <Dropdown label="Display" className="tray-display" value={activeMonitorId ?? ''}
          options={guardedMonitorOptions} onChange={switchDisplay} />
      )}

      <div className="card tray-wallpaper-card">
        <div className="tray-wallpaper-content">
          <div className="tray-wallpaper-title" title={currentTitle}>
            {currentTitle}
          </div>
          {currentDetails && <div className="tray-wallpaper-meta">{currentDetails}</div>}
          {currentPreview && (
            <div className="tray-wallpaper-preview">
              <Thumb src={currentPreview} alt="" height={160} contain />
            </div>
          )}
        </div>

        <div className="tray-actions">
          <div style={{ display: 'flex', gap: 8 }}>
            <button
              type="button"
              className="button"
              style={{ flex: 1 }}
              disabled={!activeMonitorId || pausing}
              aria-busy={pausing}
              onClick={() => void togglePause()}
            >
              {pausing ? 'Working…' : isPaused ? 'Resume this display' : 'Pause this display'}
            </button>
            <button
              type="button"
              ref={nextRef}
              className="button button-primary"
              style={{ flex: 1 }}
              disabled={!activeMonitorId || switching || retryingLoad}
              onClick={() => void showPhotos()}
            >
              {switching ? 'Loading…' : isPlaylist ? 'Next in playlist' : canRotate ? 'Next photo' : 'Use photos'}
            </button>
          </div>

          {currentPhoto && (
            <div style={{ display: 'flex', gap: 6 }}>
              <button
                type="button"
                className="button"
                style={{ flex: 1 }}
                disabled={favoritePendingId !== null}
                aria-busy={favoritePendingId !== null}
                onClick={() => {
                  if (favoritePendingId !== null) return;
                  // Guarded capture: a throwing/non-string `id` (or an
                  // unreadable `isFavorite`) aborts the click instead of
                  // escaping the handler.
                  let photoId: string;
                  let target: boolean;
                  try {
                    const capturedId: unknown = currentPhoto.id;
                    if (typeof capturedId !== 'string' || !capturedId) return;
                    photoId = capturedId;
                    target = !currentPhotoIsFavorite;
                  } catch { return; }
                  setFavoritePendingId(photoId);
                  // The pending latch clears in this `finally`: inside an
                  // async action a synchronous throw (or non-promise
                  // return) from `setPhotoFavorite` still runs it, unlike
                  // `.finally` attached to the raw call result (whose
                  // access/attach a sync throw or non-promise would skip,
                  // stranding the latch). `run()` also normalizes the
                  // action invocation itself.
                  run(async () => {
                    try { await setPhotoFavorite(photoId, target); }
                    finally {
                      setFavoritePendingId((pending) => (pending === photoId ? null : pending));
                    }
                  }, (state) => {
                    // Guarded landed body: hostile photo-status reads
                    // (throwing getters, non-array lists, throwing entry
                    // ids) degrade to "not landed" instead of escaping
                    // run()'s catch.
                    try {
                      const ps = state.photoStatus;
                      if (!ps) return false;
                      let favoritePhotos: unknown;
                      try { favoritePhotos = ps.favoritePhotos; } catch { favoritePhotos = undefined; }
                      const inFavorites = Array.isArray(favoritePhotos)
                        ? favoritePhotos.some((p) => { try { return !!p && p.id === photoId; } catch { return false; } })
                        : false;
                      if (target) return !!inFavorites;
                      let currentByMonitor: unknown;
                      try { currentByMonitor = ps.currentPhotoByMonitor; } catch { currentByMonitor = undefined; }
                      let currentEntries: unknown[] = [];
                      try {
                        currentEntries = currentByMonitor && typeof currentByMonitor === 'object'
                          ? Object.values(currentByMonitor) : [];
                      } catch { currentEntries = []; }
                      let unusedQueue: unknown;
                      try { unusedQueue = ps.unusedQueue; } catch { unusedQueue = undefined; }
                      const queueEntries: unknown[] = Array.isArray(unusedQueue) ? unusedQueue : [];
                      const entry = [...currentEntries, ...queueEntries]
                        .find((p) => { try { return !!p && (p as { id?: unknown }).id === photoId; } catch { return false; } }) as { isFavorite?: unknown } | undefined;
                      let entryIsFavorite = false;
                      try { entryIsFavorite = entry?.isFavorite === true; } catch { entryIsFavorite = false; }
                      return !inFavorites && !entryIsFavorite;
                    } catch { return false; }
                  });
                }}>
                {currentPhotoIsFavorite ? '★ Favorited' : '☆ Favorite'}
              </button>
              <button
                type="button"
                className="button"
                style={{ flex: 1 }}
                disabled={switching || retryingLoad}
                aria-busy={switching || retryingLoad}
                onClick={() => void hidePhoto()}
              >
                Hide
              </button>
              <button
                type="button"
                className="button"
                style={{ flex: 1 }}
                onClick={() => run(async () => {
                  // Capture guarded inside run's promise try: the URL is
                  // built (single read) INSIDE the async action, so a
                  // throwing slug/url getter rejects into run's catch
                  // (action error) instead of escaping the click.
                  const url = safeAlbumUrl(currentPhoto);
                  await open(url);
                })}
              >
                Open album
              </button>
            </div>
          )}
          {loadFailure && activeMonitorId && (
            <LoadErrorCard className="tray-load-error" title={failedTitle} message={loadFailureMessage}
              monitorName={guardedMonitorOptions.length > 1 ? activeMonitorName : undefined}
              retrying={retryingLoad}
              actionsDisabled={switching}
              onRetry={retryLoad} onDismiss={() => {
                // Wrapped safe (Promise-normalized): a sync throw or a
                // rejecting thenable from a foreign `dismissWallpaperError`
                // replacement must not escape the card's click handler.
                try { void Promise.resolve(dismissWallpaperError(activeMonitorId)).catch(() => {}); } catch { /* card stays */ }
              }} />
          )}
          {actionError && <div className="tray-wallpaper-error" role="alert" title={actionError}>{actionError}</div>}
        </div>
      </div>

      {hasPhotoStatus && (
        <div className="tray-cache-status">
          {formatBytes(photoCachedBytes)} cached
          {photoOffline && (
            <div className="tray-offline" role="status">
              {OFFLINE_NOTICE}{' '}
              <button type="button" className="button button-quiet" onClick={() => run(retryPhotoNow, (state) => {
                try {
                  const ps = state.photoStatus;
                  if (!ps) return false;
                  try { return !ps.offline; } catch { return false; }
                } catch { return false; }
              })}>Retry now</button>
            </div>
          )}
        </div>
      )}

      {/* FeedbackHost (floating toasts off — the tray has no room for them) mounts the
          generic confirm dialog and the untrusted-Application prompt: a tray-initiated
          apply of an untrusted Application parks in the store, and without this prompt
          surface it would silently do nothing.
          Residual risk, no credible frontend mitigation: the pending apply lives only in
          this webview's in-memory store. If the tray webview is destroyed while a prompt
          is showing (idle-close timeout in the backend/tray host), the pending apply is
          lost with it — the backend keeps no durable pending state to re-surface on the
          next mount. Extending that timeout is a tray-host (Rust) change, not done here. */}
      <FeedbackHost floatingToasts={false} />
    </div>
  );
};
