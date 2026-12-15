import { Dropdown } from './components/Dropdown';
import React, { Suspense, lazy, useCallback, useEffect, useLayoutEffect, useMemo, useRef, useState } from 'react';
import { isTopEscapeLayer, popEscapeLayer, pushEscapeLayer } from './lib/escapeStack';
import { Gamepad2, Images, LayoutGrid, ListMusic, Monitor, Settings as SettingsIcon } from 'lucide-react';
import { ContextMenu } from './components/ContextMenu';
import { DetailsDrawer } from './components/DetailsDrawer';
import { FeedbackHost, StatusBanner } from './components/Feedback';
import { PlaybackBar } from './components/PlaybackBar';
import { ResourceUsage } from './components/ResourceUsage';
import { WindowControls, WindowsCaptionButtons } from './components/WindowControls';
import { AllWallpapersView } from './components/views/AllWallpapersView';
import { useAppStore } from './store/useAppStore';
import { toast, useFeedback } from './store/feedback';
import { usePageVisible } from './lib/hooks';
import { rustTrim } from './lib/format';
import type { Playlist } from './types/ipc';
import type { PlaylistModeStash } from './components/PlaylistEditor';

// Everything except the Library is split out, so the first screen loads (and parses) less code.
const lazyView = <K extends string>(load: () => Promise<Record<K, React.ComponentType<any>>>, name: K) =>
  lazy(() => load().then((m) => ({ default: m[name] })));
const loaders = {
  photos: () => import('./components/views/PhotosApiView'),
  workshop: () => import('./components/views/SteamWorkshopView'),
  playlists: () => import('./components/views/PlaylistsView'),
  monitors: () => import('./components/views/MonitorsView'),
  settings: () => import('./components/views/SettingsView'),
};
/**
 * Retryable lazy components, cached by `name + resetNonce`. React `lazy`
 * caches a REJECTED chunk load on the component itself, so merely
 * remounting its error boundary (tab switch, modal reopen) re-throws the
 * cached rejection forever — switching tabs never actually retried a
 * failed chunk. Keying the component by a reset nonce lets the boundary
 * reset create a FRESH lazy component (whose first render re-invokes the
 * dynamic import) while the same nonce keeps returning the same component
 * (no remount per render). Only the latest generation per name is kept.
 */
const retryableLazyCache = new Map<string, React.ComponentType<any>>();
const retryableLazyView = <K extends string>(
  load: () => Promise<Record<K, React.ComponentType<any>>>,
  name: K,
  resetNonce: string | number,
): React.ComponentType<any> => {
  const key = `${name}:${resetNonce}`;
  const cached = retryableLazyCache.get(key);
  if (cached) return cached;
  const component = lazyView(load, name);
  for (const existingKey of [...retryableLazyCache.keys()]) {
    if (existingKey.startsWith(`${name}:`)) retryableLazyCache.delete(existingKey);
  }
  retryableLazyCache.set(key, component);
  return component;
};

/**
 * Recoverable fallback for render/boot errors (including lazy view chunks that fail to
 * load): shows the failure with a reload instead of a white screen. `main.tsx` wraps the
 * whole app in it; the app also wraps the current view so switching tabs retries.
 */
/**
 * Small per-modal boundary: a lazy modal chunk that fails to load (or throws while
 * rendering) must not take the whole Studio/draft down with it — the modal simply
 * does not appear, and the rest of the app keeps working.
 */
/**
 * Guarded error-text extraction, shared by every boundary and boot surface:
 * each read (`instanceof`, the `message` getter, `String(...)`) is isolated,
 * so a revoked proxy, a throwing `message`/`toString` getter, a
 * null-prototype throw, or a falsy throw degrades to a fallback string
 * instead of throwing while the fallback UI is being derived. Boundaries
 * call this in `getDerivedStateFromError` and cache the resulting STRING in
 * state — render never re-derives text from the caught value.
 */
export function safeErrorText(error: unknown): string {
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
}

/** Guarded `console.error` for boundary catches: a throwing console (spy,
 *  revoked proxy, hostile getter on an argument) must never escape a
 *  `componentDidCatch` into the root. */
export function safeConsoleError(...args: unknown[]): void {
  try { console.error(...args); } catch { /* logging never breaks the boundary */ }
}

/** Guarded reload for boundary fallback buttons: a throwing
 *  `window.location` read/accessor (hostile test double, revoked proxy)
 *  must never escape the click into the boundary/root — the fallback
 *  notice simply stays on screen. */
export function safeReload(): void {
  try { window.location.reload(); } catch { /* reload is best-effort */ }
}

export class ModalErrorBoundary extends React.Component<{ children: React.ReactNode; onError?: (error: unknown) => void }, { message: string; hasError: boolean }> {
  state: { message: string; hasError: boolean } = { message: '', hasError: false };

  static getDerivedStateFromError(error: unknown): { message: string; hasError: boolean } {
    try {
      return { message: safeErrorText(error), hasError: true };
    } catch {
      return { message: 'Unknown error', hasError: true };
    }
  }

  private reported = false;

  componentDidCatch(error: unknown): void {
    safeConsoleError('A modal failed to load', error);
    // The parent clears the modal-open store flag (so a stale open modal cannot
    // re-render into this boundary forever) and surfaces the failure; the boundary
    // itself is keyed by that open state at the call site, so reopening remounts
    // it with a fresh (null) error instead of latching the first failure. Report
    // only once per mount: the parent's cleanup flips the open flag, which can
    // remount this boundary and re-fire the same cached lazy rejection.
    if (this.reported) return;
    this.reported = true;
    // Guarded (mirroring `ErrorBoundary`): a throwing parent handler must
    // never escape the boundary's catch into the root.
    try { this.props.onError?.(error); } catch { /* the latch above already stands */ }
  }

  render(): React.ReactNode {
    // `hasError` is tracked SEPARATELY from the caught value: a falsy
    // thrown value (`throw ''` / `throw 0` / `throw null`) stored as
    // `error` alone reads as "no error", re-rendering the throwing
    // children into an unmount. The boolean records that a catch
    // happened regardless of what was thrown.
    if (!this.state.hasError) return this.props.children;
    // The message was derived (guarded) in `getDerivedStateFromError` and
    // cached as a plain string — render only reads that cached string.
    const message = this.state.message;
    // A failed lazy chunk stays rejected on this lazy component, so
    // remounting this boundary only re-throws: offer a reload, which
    // re-imports it. The rest of the app keeps working behind this notice.
    return (
      <div role="alert" style={{ position: 'fixed', right: 16, bottom: 16, zIndex: 120, display: 'flex', gap: 10, alignItems: 'center', maxWidth: 420, padding: '10px 12px' }} className="card">
        <span>That dialog could not be loaded: {message || 'Unknown error'}.</span>
        <button type="button" className="button button-primary" onClick={safeReload}>Reload app</button>
      </div>
    );
  }
}

/**
 * Mounts only when a lazy modal's chunk actually rendered (it sits inside the
 * same Suspense as the modal): clears that modal's reported-error episode so a
 * later failure toasts again. A failed chunk never mounts it, so the
 * catch → cleanup → remount re-throw stays a single episode (one toast).
 */
const ModalLoadSuccess: React.FC<{ onSuccess: () => void }> = ({ onSuccess }) => {
  useEffect(() => { onSuccess(); }, [onSuccess]);
  return null;
};

export class ErrorBoundary extends React.Component<{ children: React.ReactNode; onError?: (error: unknown) => void }, { message: string; hasError: boolean }> {
  state: { message: string; hasError: boolean } = { message: '', hasError: false };

  static getDerivedStateFromError(error: unknown): { message: string; hasError: boolean } {
    try {
      return { message: safeErrorText(error), hasError: true };
    } catch {
      return { message: 'Unknown error', hasError: true };
    }
  }

  componentDidCatch(error: unknown): void {
    safeConsoleError('TruongPaper hit a render error', error);
    // The parent records the failure (failed-only lazy-nonce rotation); a
    // throwing parent handler must never escape the boundary's catch.
    try { this.props.onError?.(error); } catch { /* the latch above already stands */ }
  }

  private reload = (): void => {
    safeReload();
  };

  render(): React.ReactNode {
    // `hasError` separate from the caught value (see ModalErrorBoundary):
    // a falsy throw must latch the fallback, not re-render children. The
    // message is the guarded string cached in `getDerivedStateFromError`.
    if (!this.state.hasError) return this.props.children;
    const message = this.state.message;
    return (
      <div role="alert" style={{ maxWidth: 480, margin: '12vh auto', padding: 24, textAlign: 'center' }}>
        <h1 style={{ fontSize: 20 }}>TruongPaper ran into a problem</h1>
        <p>{message || 'Unknown error'}</p>
        <button type="button" className="button button-primary" onClick={this.reload}>Reload TruongPaper</button>
      </div>
    );
  }
}

const EMPTY_FEEDBACK_TOASTS: never[] = [];

/** Stable no-op fallback for store-action selectors: a throwing action
 *  getter (or a foreign non-function replacement) degrades to this single
 *  identity instead of escaping the selector into render or handing
 *  callers a non-callable. */
const NOOP_ACTION = (): void => {};

/** Trim-match for ids (Rust trim BOTH sides, mirroring DetailsDrawer's
 *  `trimmedIdEquals` parity): a padded stored id still matches its trimmed
 *  counterpart in current-source/selection matching; a blank/empty trimmed
 *  id never matches (two empty ids are not the same entity). */
const trimmedIdEquals = (a: unknown, b: unknown): boolean => {
  try {
    return typeof a === 'string' && typeof b === 'string' && rustTrim(a) !== '' && rustTrim(a) === rustTrim(b);
  } catch { return false; }
};

/** First usable monitor entry of a list: the fallback when no entry
 *  matches the selected id is the first entry with a USABLE non-empty
 *  string `monitorId`, not blindly `[0]` — a null/primitive/array entry
 *  at the head (or one whose id is ''/non-string) is treated as missing
 *  and skipped instead of posing as the fallback display. Each entry
 *  probe is individually guarded (a throwing proxy/`Array.isArray` reads
 *  as missing and the scan continues). */
const firstUsableMonitorEntry = (list: readonly unknown[]): unknown => {
  // Manual next() loop: `for...of` steps the iterator BETWEEN entries,
  // outside any per-entry guard, so a hostile Symbol.iterator whose step
  // throws (or whose step/entry getters throw per-read) would escape the
  // selector into render. Every step is guarded here: a throwing next()
  // degrades to "no valid entry" instead of aborting the scan caller, and
  // a throwing step/entry read skips to the next step. The iterator
  // function and next function are each captured ONCE (single reads), and
  // the scan is bounded so a never-ending hostile iterator cannot hang.
  let iteratorFn: unknown;
  try { iteratorFn = (list as Iterable<unknown>)[Symbol.iterator]; } catch { return undefined; }
  if (typeof iteratorFn !== 'function') return undefined;
  let iterator: unknown;
  try {
    iterator = (iteratorFn as (this: unknown) => Iterator<unknown>).call(list);
  } catch { return undefined; }
  if (!iterator || (typeof iterator !== 'object' && typeof iterator !== 'function')) return undefined;
  const iteratorObject = iterator as Iterator<unknown>;
  let nextFn: unknown;
  try { nextFn = iteratorObject.next; } catch { return undefined; }
  if (typeof nextFn !== 'function') return undefined;
  const nextTyped = nextFn as (this: Iterator<unknown>) => IteratorResult<unknown, unknown>;
  for (let stepCount = 0; stepCount < 10_000; stepCount += 1) {
    let step: IteratorResult<unknown, unknown>;
    try { step = nextTyped.call(iteratorObject); } catch { return undefined; }
    if (!step || (typeof step !== 'object' && typeof step !== 'function')) return undefined;
    let done: unknown;
    try { done = step.done; } catch { continue; }
    if (done) return undefined;
    let entry: unknown;
    try { entry = step.value; } catch { continue; }
    try {
      if (entry && typeof entry === 'object' && !Array.isArray(entry)) {
        let entryId: unknown;
        try { entryId = (entry as { monitorId?: unknown }).monitorId; } catch { continue; }
        if (typeof entryId === 'string' && entryId.length > 0) return entry;
      }
    } catch { /* hostile entry: keep scanning for the first usable one */ }
  }
  return undefined;
};

/**
 * Isolation boundary for the shell feedback surfaces (`FeedbackHost`,
 * `StatusBanner`): they sit OUTSIDE the view/modal boundaries, so without
 * one a throw there would reach the whole-app boundary in `main.tsx` and
 * replace the entire Studio (losing any draft). Mirroring the tray's
 * banner isolation, a caught throw renders null — only that surface
 * disappears, the shell and the current view/draft keep working.
 */
export class ShellFeedbackErrorBoundary extends React.Component<
  { children: React.ReactNode; resetKey?: unknown; toasts?: unknown; confirm?: unknown; confirmQueue?: unknown; trust?: unknown },
  { hasError: boolean }
> {
  state: { hasError: boolean } = { hasError: false };

  static getDerivedStateFromError(): { hasError: boolean } {
    return { hasError: true };
  }

  // Catch-time record: the error identity plus the `resetKey`/`toasts`
  // prop identities AND the feedback store's toasts identity AS OF the
  // throwing commit (`componentDidCatch` runs with that commit's props).
  // There is deliberately NO prevProps fallback reset: the post-catch
  // `componentDidUpdate` can run BEFORE this record is written, so a
  // `resetKey`/`toasts` change that lands IN the same commit as the throw
  // would read as a fresh signal (prevProps differ) and immediately
  // re-render the throwing children (retry-looping a persistently
  // throwing surface). Without a record, reset relies on the store
  // subscription ONLY (below); with a record, prop resets compare against
  // the record (same-commit change equals it and is suppressed, a later
  // change resets). Every reset refreshes (clears) the record first, so
  // no stale record can fire a second reset for the same catch.
  lastCatchError: unknown = undefined;
  private lastCatchResetKey: unknown = undefined;
  private lastCatchToasts: unknown = undefined;
  private lastCatchStoreToasts: unknown = undefined;
  // Catch-time confirm/trust identities: the feedback surface renders the
  // confirm dialog and the untrusted-application prompt too, so a change
  // to either slot AFTER the catch is a fresh reset signal exactly like a
  // toasts change (a latch cleared only by toasts would strand a confirm/
  // trust-caused throw forever). Recorded per-field guarded below.
  private lastCatchConfirm: unknown = undefined;
  private lastCatchConfirmQueue: unknown = undefined;
  private lastCatchTrust: unknown = undefined;
  // Catch-time PROP identities for the confirm/trust slots (the App passes
  // its guarded confirm/queue/trust selectors as props): the prop reset
  // path compares against these as well as the store record, so a later
  // slot change resets even if the store subscription path is unavailable
  // or suppressed. An absent prop (`undefined`) is never a signal.
  private lastCatchConfirmProp: unknown = undefined;
  private lastCatchConfirmQueueProp: unknown = undefined;
  private lastCatchTrustProp: unknown = undefined;
  private hasCatchRecord = false;

  private clearCatchRecord(): void {
    this.hasCatchRecord = false;
    this.lastCatchError = undefined;
    this.lastCatchResetKey = undefined;
    this.lastCatchToasts = undefined;
    this.lastCatchStoreToasts = undefined;
    this.lastCatchConfirm = undefined;
    this.lastCatchConfirmQueue = undefined;
    this.lastCatchTrust = undefined;
    this.lastCatchConfirmProp = undefined;
    this.lastCatchConfirmQueueProp = undefined;
    this.lastCatchTrustProp = undefined;
  }

  /** Guarded single-field store read for the catch record / subscriptions:
   *  a throwing getter (or a nullish state) reads as `undefined`. */
  private readStoreField = (read: () => unknown): unknown => {
    try { return read(); } catch { return undefined; }
  };

  componentDidCatch(error: unknown): void {
    this.lastCatchError = error;
    try { this.lastCatchResetKey = this.props.resetKey; } catch { this.lastCatchResetKey = undefined; }
    try { this.lastCatchToasts = this.props.toasts; } catch { this.lastCatchToasts = undefined; }
    try { this.lastCatchStoreToasts = useFeedback.getState()?.toasts; } catch { this.lastCatchStoreToasts = undefined; }
    this.lastCatchConfirm = this.readStoreField(() => useFeedback.getState()?.confirm);
    this.lastCatchConfirmQueue = this.readStoreField(() => useFeedback.getState()?.confirmQueue);
    this.lastCatchTrust = this.readStoreField(() => useAppStore.getState()?.pendingUntrustedApplication);
    try { this.lastCatchConfirmProp = this.props.confirm; } catch { this.lastCatchConfirmProp = undefined; }
    try { this.lastCatchConfirmQueueProp = this.props.confirmQueue; } catch { this.lastCatchConfirmQueueProp = undefined; }
    try { this.lastCatchTrustProp = this.props.trust; } catch { this.lastCatchTrustProp = undefined; }
    this.hasCatchRecord = true;
    safeConsoleError('A TruongPaper feedback surface failed', error);
  }

  componentDidUpdate(): void {
    try {
      if (!this.state.hasError) {
        this.clearCatchRecord();
        return;
      }
    } catch { return; }
    // No catch record yet (this post-catch update beat componentDidCatch):
    // the prevProps fallback is REMOVED — a same-commit prop change must
    // not reset here. The subscription reset below is the only path until
    // a record exists; once written, only identities differing from the
    // record count as post-catch signals.
    if (!this.hasCatchRecord) return;
    let currentResetKey: unknown;
    let currentToasts: unknown;
    let currentConfirm: unknown;
    let currentConfirmQueue: unknown;
    let currentTrust: unknown;
    try { currentResetKey = this.props.resetKey; } catch { currentResetKey = undefined; }
    try { currentToasts = this.props.toasts; } catch { currentToasts = undefined; }
    try { currentConfirm = this.props.confirm; } catch { currentConfirm = undefined; }
    try { currentConfirmQueue = this.props.confirmQueue; } catch { currentConfirmQueue = undefined; }
    try { currentTrust = this.props.trust; } catch { currentTrust = undefined; }
    // Confirm/trust PROP signals (FeedbackHost renders both slots): a
    // post-catch change to either slot differs from BOTH the catch-time
    // store identity and the catch-time prop identity. An absent prop
    // (`undefined`) is never a signal — usages that pass no confirm/trust
    // props keep relying on the subscription reset alone.
    const confirmPropFresh = currentConfirm !== undefined
      && currentConfirm !== this.lastCatchConfirm
      && currentConfirm !== this.lastCatchConfirmProp;
    const confirmQueuePropFresh = currentConfirmQueue !== undefined
      && currentConfirmQueue !== this.lastCatchConfirmQueue
      && currentConfirmQueue !== this.lastCatchConfirmQueueProp;
    const trustPropFresh = currentTrust !== undefined
      && currentTrust !== this.lastCatchTrust
      && currentTrust !== this.lastCatchTrustProp;
    if (currentResetKey !== this.lastCatchResetKey || currentToasts !== this.lastCatchToasts
      || confirmPropFresh || confirmQueuePropFresh || trustPropFresh) {
      // Guarded setState, and the record is cleared ONLY after it succeeds:
      // a throwing setState must neither escape componentDidUpdate nor
      // consume the record (a later signal must still be able to retry
      // this reset against it).
      try { this.setState({ hasError: false }); } catch { return; }
      this.clearCatchRecord();
    }
  }

  // Subscription reset path: watch the feedback store itself, so a boundary
  // mounted around a feedback surface without props still clears its
  // latch when the toasts list identity changes AFTER the catch. This is
  // also the ONLY reset path while no catch record exists (see above).
  // The confirm slot (and its queue) are reset signals too: FeedbackHost
  // renders the confirm dialog, so a latch caused by a confirm entry must
  // clear when the confirm changes, not only when a toast arrives. The
  // app store's trust slot (`pendingUntrustedApplication`, also rendered
  // by FeedbackHost) gets the same treatment via its own subscription.
  private unsubscribeToasts: (() => void) | null = null;
  private unsubscribeTrust: (() => void) | null = null;

  /** Clear the latch exactly once for a verified post-catch signal.
   *  Guarded like the componentDidUpdate path: the record is cleared only
   *  after a successful setState, so a throwing setState leaves the record
   *  in place for a later retry signal; this catch can never reset twice. */
  private resetLatchFromSignal = (): void => {
    try { this.setState({ hasError: false }); } catch { return; }
    this.clearCatchRecord();
  };

  componentDidMount(): void {
    try {
      this.unsubscribeToasts = useFeedback.subscribe((state, prevState) => {
        try {
          if (!this.state.hasError) return;
          const nextToasts: unknown = this.readStoreField(() => state?.toasts);
          const prevToasts: unknown = this.readStoreField(() => prevState?.toasts);
          const nextConfirm: unknown = this.readStoreField(() => state?.confirm);
          const prevConfirm: unknown = this.readStoreField(() => prevState?.confirm);
          const nextQueue: unknown = this.readStoreField(() => state?.confirmQueue);
          const prevQueue: unknown = this.readStoreField(() => prevState?.confirmQueue);
          const toastsChanged = nextToasts !== prevToasts;
          const confirmChanged = nextConfirm !== prevConfirm;
          const queueChanged = nextQueue !== prevQueue;
          if (!toastsChanged && !confirmChanged && !queueChanged) return;
          // Same-commit suppression per signal: the store change that
          // produced the throwing commit is the catch-recorded identity —
          // not a signal. A signal is fresh when its changed identity
          // differs from the catch record (an `undefined` next value is
          // never suppression-equal, mirroring the toasts sentinel guard).
          if (this.hasCatchRecord) {
            const toastsFresh = toastsChanged && nextToasts !== undefined
              && nextToasts !== this.lastCatchStoreToasts
              && !((this.lastCatchToasts !== undefined) && nextToasts === this.lastCatchToasts);
            const confirmFresh = confirmChanged && nextConfirm !== undefined
              && nextConfirm !== this.lastCatchConfirm;
            const queueFresh = queueChanged && nextQueue !== undefined
              && nextQueue !== this.lastCatchConfirmQueue;
            // A changed-but-undefined identity cannot be proven same-commit
            // either; treat it as fresh (the subscription verified a change).
            const anyFresh = toastsFresh || confirmFresh || queueFresh
              || (toastsChanged && nextToasts === undefined)
              || (confirmChanged && nextConfirm === undefined)
              || (queueChanged && nextQueue === undefined);
            if (!anyFresh) return;
          }
          this.resetLatchFromSignal();
        } catch { /* a hostile store shape never escapes the subscription */ }
      });
    } catch { /* subscription unavailable: the latch holds until remount */ }
    try {
      this.unsubscribeTrust = useAppStore.subscribe((state, prevState) => {
        try {
          if (!this.state.hasError) return;
          const next: unknown = this.readStoreField(() => state?.pendingUntrustedApplication);
          const prev: unknown = this.readStoreField(() => prevState?.pendingUntrustedApplication);
          if (next === prev) return;
          // Same-commit suppression, mirroring the toasts guard above.
          if (this.hasCatchRecord && next !== undefined && next === this.lastCatchTrust) return;
          this.resetLatchFromSignal();
        } catch { /* a hostile store shape never escapes the subscription */ }
      });
    } catch { /* trust subscription unavailable: toasts/confirm resets still apply */ }
  }

  componentWillUnmount(): void {
    try { this.unsubscribeToasts?.(); } catch { /* already gone */ }
    this.unsubscribeToasts = null;
    try { this.unsubscribeTrust?.(); } catch { /* already gone */ }
    this.unsubscribeTrust = null;
  }

  render(): React.ReactNode {
    if (!this.state.hasError) return this.props.children;
    return null;
  }
}

export type StudioTab = 'all' | 'photos' | 'workshop' | 'playlists' | 'monitors' | 'settings';
export const STUDIO_TABS = [
  ['all', 'Library', LayoutGrid],
  ['photos', 'Photography', Images],
  ['workshop', 'Workshop', Gamepad2],
  ['playlists', 'Playlists', ListMusic],
  ['monitors', 'Displays', Monitor],
  ['settings', 'Settings', SettingsIcon],
] as const;
/** Guarded module-eval platform read: `navigator` may be absent (SSR/test
 *  contexts) or its `platform` getter may throw — module evaluation must
 *  degrade to '' (neither Mac nor Windows) instead of aborting the import. */
const moduleEvalPlatform = (): string => {
  try {
    if (typeof navigator === 'undefined') return '';
    // Single read: a per-read-varying `platform` getter must be decided
    // by the one value captured here, never re-read for the return.
    const platform: unknown = navigator.platform;
    return typeof platform === 'string' ? platform : '';
  } catch { return ''; }
};
// Single platform read decides BOTH variants: a per-read-varying
// `navigator.platform` getter must not pair one read's Mac verdict with a
// second read's Windows verdict (the old `isWindowsPlatform()` re-read the
// getter), producing a shell variant neither read alone would choose.
const moduleEvalPlatformValue = moduleEvalPlatform();
const nativeMacTitlebar = /Mac/.test(moduleEvalPlatformValue);
const windowsCaption = !nativeMacTitlebar && /Win/.test(moduleEvalPlatformValue);

/** True from the first time `flag` is true: keeps a lazily loaded modal mounted after it closes. */
function useEverTrue(flag: boolean) {
  const [seen, setSeen] = useState(flag);
  useEffect(() => { if (flag) setSeen(true); }, [flag]);
  return seen || flag;
}

export const App: React.FC = () => {
  const initAppListeners = useAppStore((s) => {
    try {
      const value: unknown = s.initAppListeners;
      return typeof value === 'function' ? value as typeof s.initAppListeners : NOOP_ACTION as typeof s.initAppListeners;
    } catch { return NOOP_ACTION as typeof s.initAppListeners; }
  });
  // While Studio sits hidden in the menu bar, drop the open view (and its decoded images)
  // after a short delay. The web view then gives that memory back; reopening rebuilds it.
  const pageVisible = usePageVisible();
  // Shell-feedback reset signals (mirroring the tray): the toasts array
  // identity from the feedback store (guarded read — a foreign store must
  // not throw here either) plus a show epoch bumped when the shell becomes
  // visible again / the window is focused, feeding
  // `ShellFeedbackErrorBoundary`'s latch reset.
  const feedbackToasts = useFeedback((s) => {
    try {
      const value: unknown = s.toasts;
      return Array.isArray(value) ? value : EMPTY_FEEDBACK_TOASTS;
    } catch { return EMPTY_FEEDBACK_TOASTS; }
  });
  // Confirm/trust slot identities for the FeedbackHost boundary's reset:
  // guarded single reads (a throwing getter degrades to the stable
  // null/empty sentinels, never a fresh identity per render), so a genuine
  // slot change after a catch is a prop reset signal even if the
  // boundary's store subscription is unavailable.
  const feedbackConfirm = useFeedback((s) => {
    try {
      const value: unknown = s.confirm;
      return value ?? null;
    } catch { return null; }
  });
  const feedbackConfirmQueue = useFeedback((s) => {
    try {
      const value: unknown = s.confirmQueue;
      return Array.isArray(value) ? value : EMPTY_FEEDBACK_TOASTS;
    } catch { return EMPTY_FEEDBACK_TOASTS; }
  });
  const feedbackTrust = useAppStore((s) => {
    try {
      const value: unknown = s.pendingUntrustedApplication;
      return value ?? null;
    } catch { return null; }
  });
  // Epoch seeded from the CURRENT visibility: mounting already-visible
  // must not mint a spurious "show" on the first effect pass (that post-
  // mount resetKey change could clear a freshly latched shell boundary).
  // Only a genuine hide→show TRANSITION bumps it.
  const [feedbackShowEpoch, setFeedbackShowEpoch] = useState(() => (pageVisible ? 1 : 0));
  const prevPageVisibleRef = useRef(pageVisible);
  useEffect(() => {
    let wasVisible = pageVisible;
    try { wasVisible = !!prevPageVisibleRef.current; } catch { wasVisible = pageVisible; }
    try { prevPageVisibleRef.current = pageVisible; } catch { /* ref write guarded */ }
    if (pageVisible && !wasVisible) setFeedbackShowEpoch((n) => n + 1);
  }, [pageVisible]);
  useEffect(() => {
    const bumpShowEpoch = (): void => {
      try {
        if (document.hidden) return;
      } catch { /* visibility unreadable: treat the signal as a show */ }
      setFeedbackShowEpoch((n) => n + 1);
    };
    try { window.addEventListener('focus', bumpShowEpoch); } catch { /* no window events */ }
    return () => {
      try { window.removeEventListener('focus', bumpShowEpoch); } catch { /* already gone */ }
    };
  }, []);
  const [dormant, setDormant] = useState(false);
  // Effective dormancy derived at render: the visible commit must render
  // the view immediately instead of flashing blank for the one commit
  // before the visible-effect above clears `dormant`.
  const effectiveDormant = dormant && !pageVisible;
  const refreshLive = useAppStore((s) => {
    try {
      const value: unknown = s.refreshLive;
      return typeof value === 'function' ? value as typeof s.refreshLive : NOOP_ACTION as typeof s.refreshLive;
    } catch { return NOOP_ACTION as typeof s.refreshLive; }
  });
  // Displays can change while Studio sits hidden: reload them when it is shown or focused.
  useEffect(() => {
    // Normalized: a synchronous throw (or a non-promise return) from
    // `refreshLive` becomes a caught rejection instead of escaping the
    // effect / the focus listener into the root boundary.
    const refresh = (): void => {
      void Promise.resolve().then(() => refreshLive()).catch(() => {});
    };
    // The focus listener registers even while hidden: returning early
    // here left NO listener behind when the effect ran hidden, so a
    // focus that recovered visibility before `pageVisible` caught up
    // never refreshed the displays. The immediate refresh stays gated
    // on visibility; the focus event itself is the recovery signal.
    if (pageVisible) refresh();
    try { window.addEventListener('focus', refresh); } catch { /* no window events */ }
    return () => {
      try { window.removeEventListener('focus', refresh); } catch { /* already gone */ }
    };
  }, [pageVisible, refreshLive]);
  useEffect(() => {
    if (pageVisible) { setDormant(false); return; }
    let timer: number | undefined;
    try {
      timer = window.setTimeout(() => setDormant(true), 20_000);
    } catch { return; }
    return () => {
      try { if (timer !== undefined) window.clearTimeout(timer); } catch { /* already gone */ }
    };
  }, [pageVisible]);
  // A primitive key keeps this from re-rendering on unrelated display changes (pause, volume, ...).
  // Length-prefixed encoding (`<idLen>:<id>|<nameLen>:<name>` per display):
  // control characters (or `|`/`:`) inside an id/name can never be mistaken
  // for structure, unlike a separator-join/split encoding.
  const monitorKey = useAppStore((s) => {
    // Guarded element reads: a monitor entry whose `monitorId`/`name`
    // getter throws (or whose value stringifies throwing) degrades that
    // field to '' instead of escaping the selector into render — the
    // length-prefixed encoding stays parseable for the other displays.
    try {
      const list: unknown = s.monitors;
      const monitors = Array.isArray(list) ? list : [];
      return monitors.map((m) => {
        let id = '';
        let name = '';
        try {
          const value: unknown = m?.monitorId;
          id = value === null || value === undefined ? '' : String(value);
        } catch { id = ''; }
        try {
          const value: unknown = m?.name;
          name = value === null || value === undefined ? '' : String(value);
        } catch { name = ''; }
        return `${id.length}:${id}|${name.length}:${name}`;
      }).join('');
    } catch { return ''; }
  });
  const monitors = useMemo((): Array<[string, string]> => {
    const out: Array<[string, string]> = [];
    let pos = 0;
    while (pos < monitorKey.length) {
      const idColon = monitorKey.indexOf(':', pos);
      if (idColon < 0) break;
      const idLength = Number(monitorKey.slice(pos, idColon));
      if (!Number.isFinite(idLength) || idLength < 0) break;
      const idStart = idColon + 1;
      const id = monitorKey.slice(idStart, idStart + idLength);
      let cursor = idStart + idLength;
      if (monitorKey[cursor] !== '|') break;
      cursor += 1;
      const nameColon = monitorKey.indexOf(':', cursor);
      if (nameColon < 0) break;
      const nameLength = Number(monitorKey.slice(cursor, nameColon));
      if (!Number.isFinite(nameLength) || nameLength < 0) break;
      const nameStart = nameColon + 1;
      const name = monitorKey.slice(nameStart, nameStart + nameLength);
      out.push([id, name]);
      pos = nameStart + nameLength;
    }
    return out;
  }, [monitorKey]);
  // Guarded selectors: a throwing state/action getter (or a foreign
  // non-string/non-function replacement) degrades to null/no-op instead
  // of escaping the selector into render.
  const selectedMonitorId = useAppStore((s) => {
    try {
      const value: unknown = s.selectedMonitorId;
      return typeof value === 'string' ? value : null;
    } catch { return null; }
  });
  const selectMonitor = useAppStore((s) => {
    try {
      const value: unknown = s.selectMonitor;
      return typeof value === 'function' ? value as typeof s.selectMonitor : NOOP_ACTION;
    } catch { return NOOP_ACTION; }
  });
  // Guarded Dropdown `onChange` wrapper: a throwing `selectMonitor`
  // (foreign store action / throwing subscriber) must neither escape the
  // Dropdown's choose path nor strand its menu open with focus lost —
  // swallowing here lets `choose` run its close + trigger-focus restore
  // in its normal finally-like tail, leaving the shell usable.
  const handleSelectMonitor = useCallback((monitorId: string) => {
    try {
      selectMonitor(monitorId);
    } catch { /* selection failed; the dropdown still closes/restores */ }
  }, [selectMonitor]);
  const writeError = useAppStore((s) => {
    try {
      const value: unknown = s.writeError;
      return typeof value === 'string' ? value : null;
    } catch { return null; }
  });
  const dismissWriteError = useAppStore((s) => {
    try {
      const value: unknown = s.dismissWriteError;
      return typeof value === 'function' ? value as typeof s.dismissWriteError : NOOP_ACTION;
    } catch { return NOOP_ACTION; }
  });
  const photoSourceSelected = useAppStore((s) => {
    try { return !!s.selectedPhotoSource; } catch { return false; }
  });
  // Guarded selectors: a throwing element getter (or a throwing state
  // read) degrades to the false/0 default for that element/read instead
  // of escaping the selector into render.
  const wallpaperSelected = useAppStore((s) => {
    try {
      const list: unknown = s.wallpapers;
      const selectedId: unknown = s.selectedWallpaperId;
      // Require a STRING id match on both sides: an undefined selected id
      // must never "match" a null/primitive/id-less entry (both read
      // `undefined` through `?.`), which would pose a phantom selection.
      if (typeof selectedId !== 'string' || !selectedId) return false;
      return (Array.isArray(list) ? list : []).some((w) => {
        try {
          const entryId: unknown = w?.wallpaperId;
          return trimmedIdEquals(entryId, selectedId);
        } catch { return false; }
      });
    } catch { return false; }
  });
  const playlistSelected = useAppStore((s) => {
    try {
      const list: unknown = s.playlists;
      const selectedId: unknown = s.selectedPlaylistId;
      if (typeof selectedId !== 'string' || !selectedId) return false;
      return (Array.isArray(list) ? list : []).some((p) => {
        try {
          const entryId: unknown = p?.playlistId;
          return trimmedIdEquals(entryId, selectedId);
        } catch { return false; }
      });
    } catch { return false; }
  });
  const cachedBytes = useAppStore((s) => {
    try {
      const value: unknown = s.photoStatus?.cachedBytes;
      return typeof value === 'number' ? value : 0;
    } catch { return 0; }
  });
  const authOpen = useEverTrue(useAppStore((s) => {
    try { return !!s.authModalOpen; } catch { return false; }
  }));
  const previewOpen = useEverTrue(useAppStore((s) => {
    try { return !!s.inspectedWorkshop; } catch { return false; }
  }));
  const [activeTab, setActiveTab] = useState<StudioTab>('all');
  // Failed-only lazy-retry nonces, per view: a nonce rotates ONLY after
  // that view's boundary actually caught an error (see
  // `handleViewBoundaryError`), never on a healthy tab switch — rotating
  // on every switch recreated every lazy component, discarding its
  // payload/state and flashing Loading even though the chunk was loaded.
  // Healthy switches keep the cached component identity. The failed nonce
  // is APPLIED (during render, so the returning switch commits with it)
  // only when the user returns to the failed tab, so returning re-creates
  // its lazy component and re-invokes the import instead of re-throwing
  // the cached rejection forever (see `retryableLazyView`); applying it
  // immediately at catch time would remount the still-latched boundary
  // and retry-loop a persistently broken chunk. The view boundary's key
  // includes the active nonce, so the latched error resets together with
  // the component on that return.
  const [prevActiveTabForLazy, setPrevActiveTabForLazy] = useState(activeTab);
  const [viewActiveNonces, setViewActiveNonces] = useState<Partial<Record<StudioTab, number>>>({});
  const [viewFailedNonces, setViewFailedNonces] = useState<Partial<Record<StudioTab, number>>>({});
  const activeViewNonce = viewActiveNonces[activeTab] ?? 0;
  if (activeTab !== prevActiveTabForLazy) {
    setPrevActiveTabForLazy(activeTab);
    const failedNonce = viewFailedNonces[activeTab] ?? 0;
    if (failedNonce > activeViewNonce) {
      setViewActiveNonces((prev) => (prev[activeTab] === failedNonce ? prev : { ...prev, [activeTab]: failedNonce }));
    }
  }
  const handleViewBoundaryError = useCallback((tab: StudioTab, nonceAtError: number) => {
    setViewFailedNonces((prev) => {
      const current = prev[tab] ?? 0;
      return current > nonceAtError ? prev : { ...prev, [tab]: nonceAtError + 1 };
    });
  }, []);
  // A dirty playlist draft survives leaving the Playlists tab (the view unmounts, App does not).
  const [playlistDraftState, setPlaylistDraftState] = useState<{ draft: Playlist | null; original: Playlist | null; stash?: PlaylistModeStash | null; existed?: boolean } | null>(null);
  const [detailsOpen, setDetailsOpen] = useState(false);
  const [loadError, setLoadError] = useState<string | null>(null);
  const [loadAttempt, setLoadAttempt] = useState(0);
  // Retry focus recovery: activating Retry clears loadError at attempt
  // START (effect below), unmounting the focused button and dropping
  // focus to <body> for the whole flight. Park focus on the view heading
  // at attempt start (mirroring the other heading parks); on settle,
  // refocus the heading (success) or the replacement Retry (failure) —
  // only when focus is still on <body> or the heading we parked on.
  const loadRetryBtnRef = useRef<HTMLButtonElement>(null);
  const loadRetryHadFocusRef = useRef(false);
  const loadParkedHeadingRef = useRef<HTMLElement | null>(null);
  const viewContentRef = useRef<HTMLDivElement>(null);
  const focusViewHeadingEarly = useCallback((): HTMLElement | null => {
    // Guarded: a throwing ref/querySelector/focus (hostile ref proxy,
    // detached heading) degrades to no-target instead of escaping the
    // retry-settle paths that call this.
    let target: HTMLElement | null = null;
    try {
      target = viewContentRef.current?.querySelector<HTMLElement>('h2[tabindex="-1"], [tabindex="-1"]') ?? null;
    } catch { return null; }
    try { target?.focus(); } catch { /* the parked target is still reported */ }
    return target;
  }, []);
  const loadFocusStranded = (): boolean => {
    // Guarded reads: an unreadable `activeElement` reads as NOT stranded
    // (never steal focus on a guess); an unreadable `document.body` or
    // parked-heading ref simply narrows the comparison to the reads that
    // did succeed.
    let active: Element | null;
    try { active = document.activeElement; } catch { return false; }
    try {
      let body: HTMLElement | null = null;
      try { body = document.body; } catch { body = null; }
      if (body !== null && active === body) return true;
    } catch { return false; }
    let parked: HTMLElement | null = null;
    try { parked = loadParkedHeadingRef.current; } catch { return false; }
    return !!parked && active === parked;
  };
  // Failure settle: the replacement Retry button mounts with the new
  // loadError — land focus on it when the parked focus is still stranded.
  useEffect(() => {
    // Guarded ref read: a throwing ref proxy reads as no-focus instead of
    // escaping the retry-settle effect into the boundary.
    let hadFocus = false;
    try { hadFocus = !!loadRetryHadFocusRef.current; } catch { hadFocus = false; }
    if (!loadError || !hadFocus) return;
    if (!loadFocusStranded()) {
      try { loadRetryHadFocusRef.current = false; } catch { /* ref write guarded */ }
      try { loadParkedHeadingRef.current = null; } catch { /* ref write guarded */ }
      return;
    }
    // Guarded focus; the retry refs clear ONLY when focus actually
    // landed on the replacement Retry (verified via activeElement): a
    // throwing ref read, a missing/detached button, or a focus() that
    // no-ops keeps the refs for a successor settle to retry against.
    let retryBtn: HTMLButtonElement | null = null;
    try { retryBtn = loadRetryBtnRef.current; } catch { retryBtn = null; }
    let landed = false;
    try { retryBtn?.focus(); } catch { /* focus is best-effort here */ }
    try { landed = !!retryBtn && document.activeElement === retryBtn; } catch { landed = false; }
    if (landed) {
      try { loadRetryHadFocusRef.current = false; } catch { /* ref write guarded */ }
      try { loadParkedHeadingRef.current = null; } catch { /* ref write guarded */ }
    }
    // Deps include the dormant/view-mount transition: a failure settle whose
    // Retry focus could not land (refs kept) re-attempts when the view
    // remounts on becoming visible again.
  }, [loadError, effectiveDormant]);

  // Boot-Retry SUCCESS landing on view remount: the init effect's success
  // settle (.then below) keeps the retry refs when its heading focus could
  // not land (view dormant/unmounted, heading not yet mounted), but nothing
  // re-attempted the landing afterwards — focus stayed stranded on <body>
  // after the view remounted. This effect re-attempts the landing ONLY on
  // the dormant→visible transition (the view-mount transition; the prev
  // ref gates every other rerun, so a mid-flight attempt-start render can
  // never consume the refs early) and consumes the refs on that landing
  // (landed, or focus no longer stranded), mirroring the init settle.
  const prevEffectiveDormantRef = useRef(effectiveDormant);
  useEffect(() => {
    let wasDormant = false;
    try { wasDormant = !!prevEffectiveDormantRef.current; } catch { wasDormant = effectiveDormant; }
    try { prevEffectiveDormantRef.current = effectiveDormant; } catch { /* ref write guarded */ }
    if (!wasDormant || effectiveDormant) return;
    if (loadError) return;
    let hadFocus = false;
    try { hadFocus = !!loadRetryHadFocusRef.current; } catch { hadFocus = false; }
    if (!hadFocus) {
      try { loadParkedHeadingRef.current = null; } catch { /* ref write guarded */ }
      return;
    }
    let wasStranded = false;
    let landed = false;
    try {
      wasStranded = loadFocusStranded();
      if (wasStranded) {
        const target = focusViewHeadingEarly();
        let connected = false;
        try { connected = !!target && !!target.isConnected; } catch { connected = false; }
        let isActive = false;
        try { isActive = !!target && document.activeElement === target; } catch { isActive = false; }
        landed = connected && isActive;
      }
    } catch { /* heading focus is best-effort */ }
    if (!wasStranded || landed) {
      try { loadRetryHadFocusRef.current = false; } catch { /* ref write guarded */ }
      try { loadParkedHeadingRef.current = null; } catch { /* ref write guarded */ }
    }
  }, [effectiveDormant, loadError, focusViewHeadingEarly]);

  useEffect(() => {
    let cancelled = false;
    let cleanup: (() => void) | undefined;
    setLoadError(null);
    // Guarded init call: a SYNCHRONOUS throw from `initAppListeners` (or a
    // non-promise return whose `.then` access throws) must land on the
    // loadError path below, never escape the effect into the root boundary.
    let initPromise: Promise<unknown>;
    try {
      initPromise = Promise.resolve(initAppListeners());
    } catch (err) {
      initPromise = Promise.reject(err);
    }
    initPromise
      .then((fn) => {
        if (cancelled) {
          // Guarded: a cleanup that throws (or is not a function) on the
          // already-unmounted path must never escape either.
          try { if (typeof fn === 'function') (fn as () => void)(); } catch { /* already gone */ }
          return;
        }
        cleanup = fn as (() => void) | undefined;
        // Success settle: Retry replacement does not exist — refocus heading.
        // Guarded ref read/writes: a throwing ref must neither escape this
        // `.then` (it would land on the loadError catch as a bogus failure)
        // nor leave the retry flags latched — the writes run regardless.
        let hadFocus = false;
        try { hadFocus = !!loadRetryHadFocusRef.current; } catch { hadFocus = false; }
        // Clear the retry refs ONLY when focus actually landed on the
        // heading (verified via activeElement + the heading still being
        // mounted): a settle whose heading has not mounted yet (or whose
        // focus() no-ops) keeps the refs so a successor settle can land
        // the focus instead of stranding it on <body>. No prior retry
        // focus, or focus that never stranded (the user moved it), has
        // nothing to land and clears as before.
        let wasStranded = false;
        let landed = false;
        try {
          wasStranded = hadFocus && loadFocusStranded();
          if (wasStranded) {
            const target = focusViewHeadingEarly();
            let connected = false;
            try { connected = !!target && !!target.isConnected; } catch { connected = false; }
            let isActive = false;
            try { isActive = !!target && document.activeElement === target; } catch { isActive = false; }
            landed = connected && isActive;
          }
        } catch { /* heading focus is best-effort */ }
        if (!hadFocus || !wasStranded || landed) {
          try { loadRetryHadFocusRef.current = false; } catch { /* ref write guarded */ }
          try { loadParkedHeadingRef.current = null; } catch { /* ref write guarded */ }
        }
      })
      // Guarded text (same-file `safeErrorText`): `errorMessage` can throw
      // (revoked proxy, throwing message/toString) and an empty/falsy
      // throw would set `loadError('')`, failing the truthiness-gated
      // banner — `safeErrorText` always yields a non-empty fallback.
      .catch((err) => { if (!cancelled) setLoadError(safeErrorText(err)); });
    return () => {
      cancelled = true;
      try { if (typeof cleanup === 'function') cleanup(); } catch { /* already gone */ }
    };
  }, [initAppListeners, loadAttempt, focusViewHeadingEarly]);

  // Warm the other views once the first screen is up, so switching tabs is instant.
  useEffect(() => {
    let timer: number | undefined;
    try {
      timer = window.setTimeout(() => {
        try {
          Object.values(loaders).forEach((load) => {
            try { void Promise.resolve().then((): unknown => load()).catch(() => {}); } catch { /* one loader must not block the rest */ }
          });
        } catch { /* preload is best-effort */ }
      }, 1500);
    } catch { return; }
    return () => {
      try { if (timer !== undefined) window.clearTimeout(timer); } catch { /* already gone */ }
    };
  }, []);

  // A failed debounced write is reported once, as a message.
  useEffect(() => {
    if (!writeError) return;
    toast.error(writeError);
    // Guarded: a throwing dismiss (foreign store action / throwing
    // subscriber) must never escape the effect into the root boundary —
    // the toast above already reported the failure.
    try { dismissWriteError(); } catch { /* the toast already surfaced */ }
  }, [writeError, dismissWriteError]);

  // The control that opened the drawer gets focus back when it closes.
  const openerRef = useRef<HTMLElement | null>(null);
  const closeButtonRef = useRef<HTMLButtonElement>(null);
  const inspectorSlotRef = useRef<HTMLDivElement>(null);
  // Shared opener-restore for closeDetails and the drawer-hide effect: only a
  // connected, enabled, visible opener counts, and the focus must VERIFY as
  // landed (activeElement is the opener) — a hidden opener's focus() can
  // no-op silently, and checkVisibility may be absent in embedded webviews,
  // in which case only a definitive false blocks the try. Returns whether
  // focus actually landed on the opener; callers fall back to the heading.
  const restoreOpenerFocus = useCallback((): boolean => {
    // Every read (`disabled`/`checkVisibility`/`isConnected`/`focus`/
    // `activeElement`) is individually guarded: a throwing getter or a
    // revoked proxy on the opener (or an unreadable `activeElement`)
    // degrades to `false` (caller falls back to the heading) instead of
    // escaping closeDetails / the drawer-hide effect.
    try {
      const opener = openerRef.current;
      if (!opener) return false;
      let openerDisabled = false;
      try {
        openerDisabled = 'disabled' in opener && !!(opener as HTMLButtonElement).disabled;
      } catch { return false; }
      let openerVisible = false;
      try {
        openerVisible = typeof opener.checkVisibility !== 'function'
          || opener.checkVisibility({ checkOpacity: false, checkVisibilityCSS: true });
      } catch { return false; }
      let connected = false;
      try { connected = !!opener.isConnected; } catch { return false; }
      if (!connected || openerDisabled || !openerVisible) return false;
      try { opener.focus(); } catch { return false; }
      try { return document.activeElement === opener; } catch { return false; }
    } catch { return false; }
  }, []);
  const focusViewHeading = useCallback(() => {
    // Guarded: a throwing ref/querySelector/focus must never escape the
    // close/restore paths that fall back to the heading.
    try {
      viewContentRef.current?.querySelector<HTMLElement>('h2[tabindex="-1"], [tabindex="-1"]')?.focus();
    } catch { /* heading focus is best-effort */ }
  }, []);
  const closeDetails = useCallback(() => {
    setDetailsOpen(false);
    if (!restoreOpenerFocus()) focusViewHeading();
  }, [restoreOpenerFocus, focusViewHeading]);
  const openDetails = useCallback(() => setDetailsOpen(true), []);
  // The top-right button always shows the wallpaper on screen for the chosen display.
  const showingCurrent = useAppStore((s) => {
    // Guarded reads (see the selectors above): a throwing monitor/source
    // getter degrades to "not current" instead of escaping render.
    try {
      const list: unknown = s.monitors;
      const monitors = Array.isArray(list) ? list : [];
      const selectedMonitorId: unknown = s.selectedMonitorId;
      let m: unknown;
      // Outer guard around the ITERATION itself: the per-entry reads are
      // guarded individually, but a hostile iterator step between entries
      // throws outside any per-entry try — that must fall through to the
      // first-usable fallback below, not abort the selector to `false`.
      try {
        for (const x of monitors) {
          try {
            const entryId: unknown = x?.monitorId;
            // String-id guard: only a non-empty STRING entry id equal to the
            // captured selection matches — a missing/foreign (null/undefined/
            // number) id on both sides must never pair up as "selected".
            if (typeof entryId === 'string' && entryId.length > 0 && entryId === selectedMonitorId) { m = x; break; }
          } catch { /* keep scanning: a hostile entry is simply not the match */ }
        }
      } catch { /* iteration failure: fall through to the first-valid fallback */ }
      if (m === undefined) {
        // First usable entry (non-empty string id) is the fallback: a
        // null/primitive/id-less head entry is missing, not the display.
        m = firstUsableMonitorEntry(monitors);
      }
      if (!m) return false;
      let source: unknown;
      try { source = (m as { activeSource?: unknown }).activeSource; } catch { return false; }
      if (!source) return false;
      let kind: unknown;
      try { kind = (source as { kind?: unknown }).kind; } catch { return false; }
      if (kind === 'playlist') {
        // Non-string id guards: a missing/foreign source id (or a foreign
        // non-string selection) must never read as "current" by matching
        // undefined/null/number against itself — only a non-empty string
        // id captured once and equal to the captured selection counts.
        try {
          const sourceId: unknown = (source as { playlistId?: unknown }).playlistId;
          const selectedId: unknown = s.selectedPlaylistId;
          return trimmedIdEquals(sourceId, selectedId);
        } catch { return false; }
      }
      if (kind === 'workshop') {
        try {
          const sourceId: unknown = (source as { wallpaperId?: unknown }).wallpaperId;
          const selectedId: unknown = s.selectedWallpaperId;
          return trimmedIdEquals(sourceId, selectedId);
        } catch { return false; }
      }
      // 'none' shows the system wallpaper: neither the photo source nor any selection is current.
      if (kind === 'photo_api') {
        try { return !!s.selectedPhotoSource; } catch { return false; }
      }
      return false;
    } catch { return false; }
  });
  const steamModalOpen = useAppStore((s) => {
    try { return !!s.authModalOpen; } catch { return false; }
  });
  // Steam-modal lazy-retry nonce, failed-only like the views: the boundary
  // records a failed nonce when it catches, and the active nonce rotates
  // to it ONLY at the next false→true open (the boundary-reset moment), so
  // reopening after a failed chunk re-creates the lazy component and
  // retries the import (see `retryableLazyView`) while healthy
  // open/close cycles keep the component identity (no discarded payload,
  // no Loading flash). Applying at catch time would retry-loop a broken
  // chunk against the still-mounted closed boundary.
  const [prevSteamModalOpenForLazy, setPrevSteamModalOpenForLazy] = useState(steamModalOpen);
  const [steamLazyNonce, setSteamLazyNonce] = useState(0);
  const [steamFailedNonce, setSteamFailedNonce] = useState(0);
  if (steamModalOpen !== prevSteamModalOpenForLazy) {
    setPrevSteamModalOpenForLazy(steamModalOpen);
    if (steamModalOpen && steamFailedNonce > steamLazyNonce) setSteamLazyNonce(steamFailedNonce);
  }
  const handleSteamBoundaryError = useCallback((nonceAtError: number) => {
    setSteamFailedNonce((prev) => (prev > nonceAtError ? prev : nonceAtError + 1));
  }, []);
  const previewWorkshopId = useAppStore((s) => {
    try {
      const inspected: unknown = s.inspectedWorkshop;
      const value: unknown = (inspected as { workshopId?: unknown } | null | undefined)?.workshopId;
      return typeof value === 'string' && value.length > 0 ? value : null;
    } catch { return null; }
  });
  // The preview boundary key must stay stable while the modal's exit
  // animation is pending: `previewOpen` (useEverTrue) keeps
  // WorkshopPreviewModal mounted after close precisely so its internal
  // AnimatePresence can play the exit, and a key change to 'closed' at
  // close remounted the whole subtree, killing that exit before it ran.
  // The key is also the preview's lazy nonce, so it rotates FAILED-ONLY
  // (a latched boundary error being reset, at exit completion or by a
  // fresh open): a healthy exit keeps it, preserving the loaded lazy
  // component instead of discarding its payload and flashing Loading on
  // the next open.
  const [previewBoundaryKey, setPreviewBoundaryKey] = useState('preview:episode-0');
  const previewBoundarySeqRef = useRef(0);
  const previewExitPendingRef = useRef(false);
  const previewBoundaryDirtyRef = useRef(false);
  const previewErroredCloseRef = useRef(false);
  const prevPreviewWorkshopIdRef = useRef<string | null>(previewWorkshopId);
  const previewWorkshopIdRef = useRef(previewWorkshopId);
  // Guarded render write: a throwing ref write must never escape render
  // into the shell boundary (the exit handler reads it guarded too).
  try { previewWorkshopIdRef.current = previewWorkshopId; } catch { /* ref write guarded */ }
  const rotatePreviewBoundaryKey = useCallback(() => {
    let seq = 0;
    try { seq = previewBoundarySeqRef.current || 0; } catch { seq = 0; }
    try { previewBoundarySeqRef.current = seq + 1; } catch { /* ref write guarded */ }
    setPreviewBoundaryKey(`preview:episode-${seq + 1}`);
  }, []);
  useEffect(() => {
    // Every preview-boundary ref read/write is guarded: a throwing ref
    // degrades to its false/null default instead of escaping the effect
    // into the root boundary.
    let prevId: string | null = null;
    try { prevId = prevPreviewWorkshopIdRef.current; } catch { prevId = null; }
    try { prevPreviewWorkshopIdRef.current = previewWorkshopId; } catch { /* ref write guarded */ }
    const readPreviewRef = (ref: { current: unknown }): boolean => {
      try { return !!ref.current; } catch { return false; }
    };
    const writePreviewRef = (ref: { current: unknown }, value: unknown): void => {
      try { ref.current = value; } catch { /* ref write guarded */ }
    };
    if (prevId && !previewWorkshopId) {
      if (readPreviewRef(previewErroredCloseRef)) {
        // The boundary latched an error and its cleanup closed the
        // preview: no AnimatePresence exit will ever complete (children
        // already unmounted), so the exit is not pending — the next
        // open rotates the key to reset the latch.
        writePreviewRef(previewErroredCloseRef, false);
        writePreviewRef(previewExitPendingRef, false);
        writePreviewRef(previewBoundaryDirtyRef, true);
      } else {
        writePreviewRef(previewExitPendingRef, true);
      }
    } else if (!prevId && previewWorkshopId && (readPreviewRef(previewBoundaryDirtyRef) || readPreviewRef(previewErroredCloseRef))) {
      // Also consume a latch set by an error AFTER the close transition
      // already passed (boundary threw while the exit was pending): no
      // later id->null transition will ever set the dirty flag for it, so
      // the next open must rotate here directly or the latched Reload
      // fallback never remounts.
      writePreviewRef(previewBoundaryDirtyRef, false);
      if (readPreviewRef(previewErroredCloseRef)) {
        writePreviewRef(previewErroredCloseRef, false);
        writePreviewRef(previewExitPendingRef, false);
      }
      rotatePreviewBoundaryKey();
    }
    // A->B while open and null->open while an exit is pending keep the
    // same key: no remount mid-open, no remount away from a live exit.
  }, [previewWorkshopId, rotatePreviewBoundaryKey]);
  const handlePreviewExitComplete = useCallback(() => {
    // Guarded ref reads/writes (see the effect above): a throwing ref
    // degrades to its false/null default instead of escaping the exit
    // handler into the boundary that hosted the modal.
    try { previewExitPendingRef.current = false; } catch { /* ref write guarded */ }
    // A preview opened during the exit re-entered the same AnimatePresence
    // child; only a genuinely closed modal may rotate the boundary key,
    // and a HEALTHY exit does not rotate it at all (failed-only rotation:
    // the dirty/error latch is what a failure sets, consumed here exactly
    // when the failed episode's exit completes).
    let currentPreviewId: string | null = null;
    try { currentPreviewId = previewWorkshopIdRef.current; } catch { currentPreviewId = null; }
    if (currentPreviewId) return;
    let dirty = false;
    let errored = false;
    try { dirty = !!previewBoundaryDirtyRef.current; } catch { dirty = false; }
    try { errored = !!previewErroredCloseRef.current; } catch { errored = false; }
    if (dirty || errored) {
      try { previewBoundaryDirtyRef.current = false; } catch { /* ref write guarded */ }
      try { previewErroredCloseRef.current = false; } catch { /* ref write guarded */ }
      rotatePreviewBoundaryKey();
    }
  }, [rotatePreviewBoundaryKey]);
  const closeSteamAuthModal = useAppStore((s) => {
    try {
      const value: unknown = s.closeSteamAuthModal;
      return typeof value === 'function' ? value as typeof s.closeSteamAuthModal : NOOP_ACTION;
    } catch { return NOOP_ACTION; }
  });
  const closeWorkshopPreview = useAppStore((s) => {
    try {
      const value: unknown = s.closeWorkshopPreview;
      return typeof value === 'function' ? value as typeof s.closeWorkshopPreview : NOOP_ACTION;
    } catch { return NOOP_ACTION; }
  });
  // One error toast per modal failure episode: a failed lazy chunk also throws
  // again when the cleanup above flips the open flag and remounts the boundary
  // (the rejection is cached), so the same failure must not toast twice. The
  // episode must NOT end in a passive effect reacting to that same flag flip —
  // it would clear the just-added key between the first catch-to-toast and the
  // remount re-throw. It ends only when a modal renders successfully
  // (ModalLoadSuccess inside its Suspense) — or never, for a chunk that stays
  // broken, whose boundary fallback keeps the Reload affordance on screen.
  const reportedModalErrorsRef = useRef<ReadonlySet<string>>(new Set());
  const clearModalErrorEpisode = useCallback((kind: 'steam' | 'preview') => {
    // Guarded ref: a throwing ref read, a non-iterable/foreign current set,
    // a hostile iterator step, or a non-string entry must degrade to a
    // fresh empty episode set instead of escaping the success callback.
    try {
      const current: unknown = reportedModalErrorsRef.current;
      const kept = [...(current as Iterable<unknown>)].filter(
        (k): k is string => typeof k === 'string' && !k.startsWith(`${kind}:`),
      );
      reportedModalErrorsRef.current = new Set(kept);
    } catch {
      try { reportedModalErrorsRef.current = new Set(); } catch { /* ref write guarded */ }
    }
  }, []);
  const clearSteamModalErrorEpisode = useCallback(() => clearModalErrorEpisode('steam'), [clearModalErrorEpisode]);
  const clearPreviewModalErrorEpisode = useCallback(() => clearModalErrorEpisode('preview'), [clearModalErrorEpisode]);
  const reportModalError = useCallback((kind: 'steam' | 'preview', err: unknown, cleanup: () => void) => {
    // The close attempt is guarded INDIVIDUALLY, before the toast: a
    // throwing cleanup (a store close that throws) must not escape this
    // report path or skip the error toast below.
    try { cleanup(); } catch { /* the toast still surfaces below */ }
    // Guarded extraction (shared with the boundaries): a null/non-Error
    // throw, a revoked proxy, or a throwing getter/toString degrades to a
    // fallback instead of throwing out of the report path.
    const message = safeErrorText(err);
    const key = `${kind}:${message || 'Unknown error'}`;
    // Guarded episode set (mirroring `clearModalErrorEpisode`): a throwing
    // ref read, a foreign/non-iterable current value, a hostile iterator
    // step, or a throwing ref write degrades to a fresh episode holding
    // only this key (or to no dedupe record if even that write refuses)
    // instead of escaping the report path and skipping the toast below.
    let alreadyReported = false;
    try {
      const current: unknown = reportedModalErrorsRef.current;
      let existing: string[] = [];
      try {
        existing = [...(current as Iterable<unknown>)].filter(
          (k): k is string => typeof k === 'string',
        );
      } catch { existing = []; }
      alreadyReported = existing.includes(key);
      if (!alreadyReported) {
        try {
          reportedModalErrorsRef.current = new Set([...existing, key]);
        } catch {
          try { reportedModalErrorsRef.current = new Set([key]); } catch { /* ref write guarded */ }
        }
      }
    } catch {
      try { reportedModalErrorsRef.current = new Set([key]); } catch { /* ref write guarded */ }
    }
    if (alreadyReported) return;
    toast.error(err, kind === 'steam' ? 'Steam sign-in could not be loaded' : 'Workshop preview could not be loaded');
  }, []);
  const openCurrentDetails = useCallback(() => {
    // Guarded getState + reads: a throwing `getState()` (foreign store) or
    // a throwing monitor/source/element getter degrades to "nothing
    // inspectable" (drawer latch cleared) instead of escaping the click.
    let s: ReturnType<typeof useAppStore.getState> | null = null;
    try { s = useAppStore.getState(); } catch { s = null; }
    if (!s) { setDetailsOpen(false); return; }
    let monitorList: unknown[] = [];
    try {
      const list: unknown = s.monitors;
      monitorList = Array.isArray(list) ? list : [];
    } catch { monitorList = []; }
    const selectedMonitorId: unknown = (() => {
      try { return s.selectedMonitorId; } catch { return null; }
    })();
    let m: unknown;
    // OUTER guard around the whole scan: the per-entry reads are guarded
    // individually, but the ITERATION itself (a hostile `Symbol.iterator`
    // step between entries) throws OUTSIDE any per-entry try — that must
    // degrade to the fallback below instead of escaping the click handler.
    try {
      for (const x of monitorList) {
        try {
          const entryId: unknown = (x as { monitorId?: unknown } | null | undefined)?.monitorId;
          // String-id guard (mirroring `showingCurrent`): a missing/foreign
          // entry id must never match a missing/foreign selection.
          if (typeof entryId === 'string' && entryId.length > 0 && entryId === selectedMonitorId) { m = x; break; }
        } catch { /* keep scanning */ }
      }
    } catch { /* iteration failure: fall through to the first-valid fallback */ }
    if (m === undefined) {
      m = firstUsableMonitorEntry(monitorList);
    }
    let source: { kind?: unknown; wallpaperId?: unknown; playlistId?: unknown } | null = null;
    try {
      const activeSource: unknown = (m as { activeSource?: unknown } | undefined)?.activeSource;
      source = activeSource && typeof activeSource === 'object'
        ? activeSource as { kind?: unknown; wallpaperId?: unknown; playlistId?: unknown }
        : null;
    } catch { source = null; }
    // No monitor at all: clear any latched drawer instead of leaving it open.
    if (!source) { setDetailsOpen(false); return; }
    // Capture the kind ONCE (guarded): a per-read-varying or throwing
    // `kind` getter must not pair one read's verdict with another's reads.
    let kind: unknown;
    try { kind = source.kind; } catch { setDetailsOpen(false); return; }
    // 'none' has no selection of its own: don't latch the drawer open onto
    // whatever stale selection happens to exist — and clear any latch a
    // previous selection left open.
    if (kind === 'none') { setDetailsOpen(false); return; }
    // Only select (and latch open) when the target is actually inspectable
    // (loaded): selecting first would destroy the prior selection for an
    // unloaded id that selects nothing showable. Checking first keeps it.
    let inspectable = false;
    // SINGLE-READ captured ids: the id checked for inspectability is the
    // very id selected below, captured ONCE into a local — a
    // per-read-varying `wallpaperId`/`playlistId` getter must never pair
    // one read's inspectable verdict with a different second read's id
    // (selecting a wallpaper that was never checked inspectable).
    let capturedWallpaperId: unknown;
    let capturedPlaylistId: unknown;
    try {
      if (kind === 'photo_api') {
        inspectable = true;
      } else if (kind === 'workshop') {
        capturedWallpaperId = source.wallpaperId;
        const wallpapers: unknown = s.wallpapers;
        // String-id guard: a non-string/empty captured id is never
        // inspectable, even if a foreign entry carries that same
        // non-string id — the drawer must not latch open (below) for an
        // id the guarded select could never select.
        inspectable = (Array.isArray(wallpapers) ? wallpapers : []).some((w) => {
          try {
            const entryId: unknown = w?.wallpaperId;
            return trimmedIdEquals(entryId, capturedWallpaperId);
          } catch { return false; }
        });
      } else if (kind === 'playlist') {
        capturedPlaylistId = source.playlistId;
        const playlists: unknown = s.playlists;
        inspectable = (Array.isArray(playlists) ? playlists : []).some((p) => {
          try {
            const entryId: unknown = p?.playlistId;
            return trimmedIdEquals(entryId, capturedPlaylistId);
          } catch { return false; }
        });
      }
    } catch { inspectable = false; }
    if (!inspectable) { setDetailsOpen(false); return; }
    // Post-attempt inspectability (used only on the throw path below): a
    // fresh guarded read of the live state — the photo source, or a
    // wallpaper/playlist selection that still resolves to a loaded entry
    // (mirroring the `photoSourceSelected`/`wallpaperSelected`/
    // `playlistSelected` selectors). Any throwing read degrades that leg
    // to not-inspectable instead of escaping the click handler.
    const selectionInspectableAfterAttempt = (): boolean => {
      let current: ReturnType<typeof useAppStore.getState> | null = null;
      try { current = useAppStore.getState(); } catch { current = null; }
      if (!current) {
        try { current = s; } catch { current = null; }
      }
      if (!current) return false;
      try {
        const photoSelected: unknown = current.selectedPhotoSource;
        if (photoSelected) return true;
      } catch { /* leg degrades to not-inspectable */ }
      try {
        const selectedId: unknown = current.selectedWallpaperId;
        const list: unknown = current.wallpapers;
        if (typeof selectedId === 'string' && selectedId && (Array.isArray(list) ? list : []).some((w) => {
          try {
            const entryId: unknown = (w as { wallpaperId?: unknown } | null | undefined)?.wallpaperId;
            return trimmedIdEquals(entryId, selectedId);
          } catch { return false; }
        })) return true;
      } catch { /* leg degrades to not-inspectable */ }
      try {
        const selectedId: unknown = current.selectedPlaylistId;
        const list: unknown = current.playlists;
        if (typeof selectedId === 'string' && selectedId && (Array.isArray(list) ? list : []).some((p) => {
          try {
            const entryId: unknown = (p as { playlistId?: unknown } | null | undefined)?.playlistId;
            return trimmedIdEquals(entryId, selectedId);
          } catch { return false; }
        })) return true;
      } catch { /* leg degrades to not-inspectable */ }
      return false;
    };
    // Guarded store actions: a throwing select (foreign store action or a
    // throwing subscriber) must neither escape the click handler nor
    // latch the drawer open for a selection that is not inspectable. On
    // the throw path the drawer opens ONLY when a selection is still
    // inspectable after the attempt (the prior selection simply stays
    // whatever it was); otherwise the latch is left cleared. The selects
    // use ONLY the captured locals above, never a re-read of the source
    // getters.
    let selectFailed = false;
    try {
      if (kind === 'workshop' && typeof capturedWallpaperId === 'string') s.selectWallpaper(capturedWallpaperId);
      else if (kind === 'playlist' && typeof capturedPlaylistId === 'string') s.selectPlaylist(capturedPlaylistId);
      else if (kind === 'photo_api') s.selectPhotoSource();
    } catch { selectFailed = true; }
    if (!selectFailed) setDetailsOpen(true);
    else if (selectionInspectableAfterAttempt()) setDetailsOpen(true);
    else setDetailsOpen(false);
  }, []);

  const canInspect = photoSourceSelected || wallpaperSelected || playlistSelected;
  const showInspector = detailsOpen && canInspect;
  // Clear the detailsOpen latch the moment nothing is inspectable: leaving
  // it set let the NEXT selection resurrect the drawer (and steal focus to
  // its Close button) long after the selection it was opened for was gone.
  useEffect(() => {
    if (!canInspect && detailsOpen) setDetailsOpen(false);
  }, [canInspect, detailsOpen]);
  const wasInspectorOpen = useRef(false);
  const pendingNavFocusRef = useRef(false);
  // A drawer-hide restore that could not land yet (the view was dormant /
  // unmounted, or its heading had not mounted): retained until it lands on
  // remount, mirroring the boot-retry refs above — the hide transition
  // itself passes only once, so discarding the attempt there stranded
  // focus on <body> after the view came back.
  const drawerHideRestorePendingRef = useRef(false);
  const prevDormantForDrawerHideRef = useRef(effectiveDormant);
  const prevShowInspectorForDrawerHideRef = useRef(showInspector);
  // One verified drawer-hide restore attempt: returns true when focus has
  // landed (opener, or the heading fallback verified off <body>/the
  // inspector) or is no longer stranded (nothing left to restore), false
  // while focus is still stranded. Every read is individually guarded: an
  // unreadable activeElement degrades to not-stranded instead of escaping.
  const attemptDrawerHideRestore = useCallback((): boolean => {
    let active: Element | null;
    try { active = document.activeElement; } catch { return true; }
    let inInspector = false;
    try {
      inInspector = !!active && active instanceof Node && !!(inspectorSlotRef.current?.contains(active));
    } catch { inInspector = false; }
    let body: HTMLElement | null = null;
    try { body = document.body; } catch { body = null; }
    if (!((body !== null && active === body) || inInspector)) return true;
    // Shared verified restore (see restoreOpenerFocus): a focus() that
    // no-ops on the hidden opener (or had no opener at all) falls back
    // to the view heading instead of stranding focus on <body>.
    if (restoreOpenerFocus()) return true;
    focusViewHeading();
    // Verify the heading landing: focus must have moved off <body> and out
    // of the (hidden/inert) inspector — a no-op focus() leaves it there.
    let now: Element | null;
    try { now = document.activeElement; } catch { return false; }
    if (!now) return false;
    try { if (body !== null && now === body) return false; } catch { return false; }
    try {
      if (now instanceof Node && inspectorSlotRef.current?.contains(now)) return false;
    } catch { return false; }
    return true;
  }, [restoreOpenerFocus, focusViewHeading]);
  useEffect(() => {
    // Guarded ref reads/writes: a throwing ref proxy degrades to the
    // not-open/no-pending defaults instead of escaping the effect.
    let wasOpen = false;
    try { wasOpen = !!wasInspectorOpen.current; } catch { wasOpen = false; }
    try { wasInspectorOpen.current = showInspector; } catch { /* ref write guarded */ }
    if (showInspector && !wasOpen) {
      // A (re)open owns focus again (Close button below): any retained
      // hide-restore from an earlier hide is spent, never owed twice.
      try { drawerHideRestorePendingRef.current = false; } catch { /* ref write guarded */ }
      // Guarded: a throwing ref read or focus() must never escape the
      // drawer-open effect into the root boundary.
      try { closeButtonRef.current?.focus(); } catch { /* close focus is best-effort */ }
    }
    else if (wasOpen && !showInspector && !(() => { try { return !!pendingNavFocusRef.current; } catch { return false; } })()) {
      // The drawer hid without closeDetails (selection loss, or a direct
      // detailsOpen=false): focus was on the close button or dropped to
      // <body>. Restore it to the opener, falling back to the view heading
      // when the opener unmounted with the selection. A close via
      // closeDetails already focused the opener, so this attempt reads as
      // not-stranded and is spent. Retained (not discarded) while still
      // stranded — the dormant→visible effect below re-attempts it on
      // remount (see drawerHideRestorePendingRef).
      let landed = true;
      try { landed = attemptDrawerHideRestore(); } catch { landed = false; }
      try { drawerHideRestorePendingRef.current = !landed; } catch { /* ref write guarded */ }
    }
  }, [showInspector, attemptDrawerHideRestore]);
  // Drawer-hide restore on remount (mirrors the boot-retry success landing):
  // re-attempt on the dormant→visible transition (the view-mount transition)
  // AND on a drawer open-state change (the effect re-runs on `showInspector`,
  // so a heading that mounted after the first hide attempt is retried when
  // the drawer state next flips) — and consume it once it lands, or when
  // focus is no longer stranded (the user, a reopened drawer, or a pending
  // drawer navigation owns focus by then). While still stranded because the
  // heading has not mounted yet, a mutation observer retries the attempt
  // when the heading actually mounts later, instead of waiting for a
  // dormant→visible remount that may never come.
  useEffect(() => {
    let wasDormant = false;
    try { wasDormant = !!prevDormantForDrawerHideRef.current; } catch { wasDormant = effectiveDormant; }
    try { prevDormantForDrawerHideRef.current = effectiveDormant; } catch { /* ref write guarded */ }
    let wasShowInspector = showInspector;
    try { wasShowInspector = !!prevShowInspectorForDrawerHideRef.current; } catch { wasShowInspector = showInspector; }
    try { prevShowInspectorForDrawerHideRef.current = showInspector; } catch { /* ref write guarded */ }
    if (effectiveDormant) return;
    const dormantBecameVisible = wasDormant && !effectiveDormant;
    const drawerStateChanged = wasShowInspector !== showInspector;
    let pendingHide = false;
    try { pendingHide = !!drawerHideRestorePendingRef.current; } catch { pendingHide = false; }
    if (!pendingHide) return;
    if (showInspector) {
      try { drawerHideRestorePendingRef.current = false; } catch { /* ref write guarded */ }
      return;
    }
    let pendingNavNow = false;
    try { pendingNavNow = !!pendingNavFocusRef.current; } catch { pendingNavNow = false; }
    if (pendingNavNow) {
      try { drawerHideRestorePendingRef.current = false; } catch { /* ref write guarded */ }
      return;
    }
    if (dormantBecameVisible || drawerStateChanged) {
      let landed = false;
      try { landed = attemptDrawerHideRestore(); } catch { landed = false; }
      if (landed) {
        try { drawerHideRestorePendingRef.current = false; } catch { /* ref write guarded */ }
        return;
      }
    }
    // Still stranded (heading not mounted yet): the ref stays set. Retry on
    // the next dormant→visible remount, on the next drawer open-state
    // change (deps above), and when the heading mounts later (observer).
    let cancelled = false;
    let observer: MutationObserver | null = null;
    const retryOnMount = (): void => {
      try {
        if (cancelled) return;
        let stillPending = false;
        try { stillPending = !!drawerHideRestorePendingRef.current; } catch { stillPending = false; }
        if (!stillPending) {
          try { observer?.disconnect(); } catch { /* already gone */ }
          return;
        }
        let navNow = false;
        try { navNow = !!pendingNavFocusRef.current; } catch { navNow = false; }
        if (navNow) {
          try { drawerHideRestorePendingRef.current = false; } catch { /* ref write guarded */ }
          try { observer?.disconnect(); } catch { /* already gone */ }
          return;
        }
        let landedNow = false;
        try { landedNow = attemptDrawerHideRestore(); } catch { landedNow = false; }
        if (landedNow) {
          try { drawerHideRestorePendingRef.current = false; } catch { /* ref write guarded */ }
          try { observer?.disconnect(); } catch { /* already gone */ }
        }
      } catch { /* an observer callback never escapes the effect */ }
    };
    try {
      if (typeof MutationObserver !== 'undefined') {
        let target: Node | null = null;
        try { target = document.body; } catch { target = null; }
        if (!target) {
          try { target = viewContentRef.current; } catch { target = null; }
        }
        if (!target) {
          try { target = document.documentElement; } catch { target = null; }
        }
        if (target) {
          observer = new MutationObserver(() => { retryOnMount(); });
          observer.observe(target, { childList: true, subtree: true });
        }
      }
    } catch { observer = null; }
    return () => {
      cancelled = true;
      try { observer?.disconnect(); } catch { /* already gone */ }
    };
  }, [effectiveDormant, showInspector, attemptDrawerHideRestore]);
  // A drawer navigation (e.g. "All playlists…") switches views: the outgoing
  // opener is in the old view and may unmount, so focus lands on the
  // destination heading instead (waiting out a lazily loaded chunk).
  useEffect(() => {
    // Guarded opening read: a throwing ref read degrades to "no pending
    // navigation" instead of escaping the effect into the root boundary.
    let pendingNav = false;
    try { pendingNav = !!pendingNavFocusRef.current; } catch { pendingNav = false; }
    if (!pendingNav) return;
    let cancelled = false;
    const tryFocus = (): boolean => {
      // Every read/focus below is individually guarded: a throwing
      // `activeElement`/`body`/slot/querySelector/focus degrades to a
      // RETRY (false) instead of escaping the effect, the observer, or
      // the rAF callback. Success is VERIFIED below (activeElement is
      // the target) before the pending flag is cleared.
      try {
        if (cancelled || !pendingNavFocusRef.current) return true;
      } catch { return false; }
      let active: Element | null;
      try { active = document.activeElement; } catch { return false; }
      let inInspector = false;
      try {
        inInspector = active instanceof Node
          && !!(inspectorSlotRef.current?.contains(active));
      } catch { inInspector = false; }
      // Abort if the drawer (re)opened while the heading was loading: focus
      // inside the reopened drawer (its Close button, focused on reopen) is
      // live user focus, not stranded focus — stealing it to the background
      // heading would yank focus out of the drawer.
      let slot: HTMLDivElement | null = null;
      try { slot = inspectorSlotRef.current; } catch { slot = null; }
      let slotHasInert = false;
      try { slotHasInert = !!slot && slot.hasAttribute('inert'); } catch { slotHasInert = false; }
      const drawerOpenNow = showInspector || detailsOpen || (!!slot && !slotHasInert);
      // Drawer open at nav time must NOT permanently discard the pending
      // landing: closing the drawer before a lazy heading mounts would
      // strand focus on <body> (the heading fallback no-ops while the
      // chunk loads, and nothing retries once it mounts). Abort only
      // when focus is actually INSIDE the drawer right now (live user
      // focus in a reopened/live drawer — stealing it to the background
      // heading would yank it out). Otherwise RETAIN the pending flag
      // and retry (observer/rAF below, plus the effect re-running when
      // the drawer closes) until the heading mounts with the drawer
      // closed.
      if (drawerOpenNow && inInspector) {
        try { pendingNavFocusRef.current = false; } catch { /* ref write guarded */ }
        return true;
      }
      if (drawerOpenNow) return false;
      let body: HTMLElement | null = null;
      try { body = document.body; } catch { return false; }
      if (body !== null && active !== body && !inInspector) {
        try { pendingNavFocusRef.current = false; } catch { /* ref write guarded */ }
        return true;
      }
      let target: HTMLElement | null | undefined;
      try {
        target = viewContentRef.current?.querySelector<HTMLElement>('h2[tabindex="-1"], h2, [tabindex="-1"]');
      } catch { return false; }
      if (!target) return false;
      try { target.focus(); } catch { return false; }
      // Verify the landing before clearing/succeeding: a focus() that
      // no-ops (hidden/detached heading) must RETAIN the pending flag so
      // the observer/rAF legs retry once the heading actually takes focus.
      let landed = false;
      try { landed = document.activeElement === target; } catch { landed = false; }
      if (!landed) return false;
      try { pendingNavFocusRef.current = false; } catch { /* ref write guarded */ }
      return true;
    };
    if (tryFocus()) return;
    // Setup legs are guarded INDIVIDUALLY: a throwing MutationObserver
    // constructor/observe, requestAnimationFrame, or setTimeout degrades
    // to "that leg absent" instead of aborting the remaining legs (and
    // the cleanup return below).
    let observer: MutationObserver | null = null;
    try {
      if (typeof MutationObserver !== 'undefined') {
        const observed = viewContentRef.current;
        if (observed) {
          observer = new MutationObserver(() => {
            try {
              if (tryFocus()) {
                try { observer?.disconnect(); } catch { /* already gone */ }
              }
            } catch { /* a leg callback never escapes */ }
          });
          observer.observe(observed, { childList: true, subtree: true });
        }
      }
    } catch { observer = null; }
    let frame: number | undefined;
    try {
      frame = requestAnimationFrame(() => { try { tryFocus(); } catch { /* leg callback guarded */ } });
    } catch { frame = undefined; }
    let timer: number | undefined;
    try {
      timer = window.setTimeout(() => {
        cancelled = true;
        try { observer?.disconnect(); } catch { /* already gone */ }
        try { pendingNavFocusRef.current = false; } catch { /* ref write guarded */ }
      }, 3000);
    } catch { timer = undefined; }
    return () => {
      cancelled = true;
      // Each cleanup leg guarded individually: one throwing leg (already
      // cancelled frame, dead observer, throwing clearTimeout) must not
      // skip the remaining legs.
      try { if (frame !== undefined) cancelAnimationFrame(frame); } catch { /* already gone */ }
      try { observer?.disconnect(); } catch { /* already gone */ }
      try { if (timer !== undefined) window.clearTimeout(timer); } catch { /* already gone */ }
    };
  }, [activeTab, detailsOpen, showInspector]);
  // The drawer is a layer in the shared escape stack (under any modal
  // opened over it): its Escape handler only acts while it is the top
  // layer, so one press never closes both a modal and the drawer beneath.
  const drawerEscapeLayerRef = useRef<symbol | null>(null);
  useLayoutEffect(() => {
    if (!showInspector) return;
    // Guarded refs + cleanup registered in `finally`: a throwing
    // `inspectorSlotRef` read, a throwing `pushEscapeLayer`, or a throwing
    // layer-ref write must neither escape the effect into the root
    // boundary nor skip cleanup registration — the returned cleanup
    // (which pops/guards every ref touch individually) is registered
    // unconditionally so a pushed layer can never leak.
    let layer: symbol | null = null;
    let cleanup: (() => void) | undefined;
    try {
      // Anchor at the inspector slot: a descendant modal queued earlier in
      // this same commit must land ABOVE this ancestor drawer layer (the
      // flush slots the drawer token below it by tree order).
      let anchor: Element | null = null;
      try { anchor = inspectorSlotRef.current; } catch { anchor = null; }
      layer = pushEscapeLayer(anchor);
      try { drawerEscapeLayerRef.current = layer; } catch { /* ref write guarded */ }
    } catch { /* push failed: no layer to pop, cleanup still registers */ } finally {
      const capturedLayer = layer;
      cleanup = () => {
        try { if (capturedLayer) popEscapeLayer(capturedLayer); } catch { /* already gone */ }
        try {
          if (capturedLayer && drawerEscapeLayerRef.current === capturedLayer) {
            drawerEscapeLayerRef.current = null;
          }
        } catch { /* ref read/write guarded */ }
      };
    }
    return cleanup;
  }, [showInspector]);
  useEffect(() => {
    if (!showInspector) return;
    const onKeyDown = (event: KeyboardEvent) => {
      // Guarded event reads: a throwing `key`/`defaultPrevented`/
      // `isComposing`/`keyCode`/`repeat` getter (or a hostile event
      // object) fails CLOSED — no close — instead of escaping the handler
      // or, worse, falling through to close on an unreadable event.
      let key: unknown;
      try { key = event?.key; } catch { return; }
      if (key !== 'Escape') return;
      let defaultPrevented: unknown;
      let isComposing: unknown;
      let keyCode: unknown;
      let repeat: unknown;
      try { defaultPrevented = event.defaultPrevented; } catch { return; }
      if (defaultPrevented) return;
      try { isComposing = event.isComposing; } catch { return; }
      if (isComposing) return;
      try { keyCode = event.keyCode; } catch { return; }
      if (keyCode === 229) return;
      // Held-Escape auto-repeat: the first press already closed whatever
      // was on top; repeats of that same held press must not cascade
      // into closing the drawer underneath a modal it just closed.
      try { repeat = event.repeat; } catch { return; }
      if (repeat) return;
      // Guarded ref read + top-layer probe: a throwing layer-ref getter
      // (or a hostile `isTopEscapeLayer` read) degrades to "no layer
      // recorded" instead of escaping the keydown handler.
      let layer: symbol | null = null;
      try { layer = drawerEscapeLayerRef.current; } catch { layer = null; }
      // Fail closed when no layer is recorded (null/unknown): without a
      // recorded layer this handler cannot prove it is the top escape
      // layer, so it must NOT close the drawer — a modal above it (or no
      // layer at all) owns the press.
      if (!layer) return;
      let isTop = false;
      try { isTop = isTopEscapeLayer(layer); } catch { isTop = false; }
      if (!isTop) return;
      closeDetails();
    };
    try { document.addEventListener('keydown', onKeyDown); } catch { /* no document events */ }
    return () => {
      try { document.removeEventListener('keydown', onKeyDown); } catch { /* already gone */ }
    };
  }, [showInspector, closeDetails]);

  // The selected/first display's source can be inspected only when it is not
  // 'none' and (for workshop/playlist) actually loaded.
  const currentInspectable = useAppStore((s) => {
    // Guarded reads (see `showingCurrent`): hostile getters degrade to
    // "not inspectable" instead of escaping render.
    try {
      const list: unknown = s.monitors;
      const monitors = Array.isArray(list) ? list : [];
      const selectedMonitorId: unknown = s.selectedMonitorId;
      let m: unknown;
      // Outer iteration guard (like `showingCurrent`/`openCurrentDetails`):
      // a hostile iterator step between entries must fall through to the
      // first-usable fallback below instead of aborting the selector.
      try {
        for (const x of monitors) {
          try {
            const entryId: unknown = x?.monitorId;
            // String-id guard (like `showingCurrent` above): only a non-empty
            // STRING entry id equal to the captured selection matches — a
            // missing/foreign id on both sides must never pair up.
            if (typeof entryId === 'string' && entryId.length > 0 && entryId === selectedMonitorId) { m = x; break; }
          } catch { /* keep scanning */ }
        }
      } catch { /* iteration failure: fall through to the first-valid fallback */ }
      if (m === undefined) {
        // First usable entry (non-empty string id) is the fallback: a
        // null/primitive/id-less head entry is missing, not the display.
        m = firstUsableMonitorEntry(monitors);
      }
      let source: unknown;
      try { source = (m as { activeSource?: unknown } | undefined)?.activeSource; } catch { return false; }
      if (!source) return false;
      let kind: unknown;
      try { kind = (source as { kind?: unknown }).kind; } catch { return false; }
      if (kind === 'photo_api') return true;
      if (kind === 'workshop') {
        let wallpaperId: unknown;
        try { wallpaperId = (source as { wallpaperId?: unknown }).wallpaperId; } catch { return false; }
        // String-id match only (see `wallpaperSelected`): an undefined
        // source id must never match a null/id-less entry.
        if (typeof wallpaperId !== 'string' || !wallpaperId) return false;
        let wallpapers: unknown;
        try { wallpapers = s.wallpapers; } catch { return false; }
        return (Array.isArray(wallpapers) ? wallpapers : []).some((w) => {
          try {
            const entryId: unknown = w?.wallpaperId;
            return trimmedIdEquals(entryId, wallpaperId);
          } catch { return false; }
        });
      }
      if (kind === 'playlist') {
        let playlistId: unknown;
        try { playlistId = (source as { playlistId?: unknown }).playlistId; } catch { return false; }
        if (typeof playlistId !== 'string' || !playlistId) return false;
        let playlists: unknown;
        try { playlists = s.playlists; } catch { return false; }
        return (Array.isArray(playlists) ? playlists : []).some((p) => {
          try {
            const entryId: unknown = p?.playlistId;
            return trimmedIdEquals(entryId, playlistId);
          } catch { return false; }
        });
      }
      return false;
    } catch { return false; }
  });
  const activeId = ((): string => {
    // Non-empty STRING id match only (no empty-string pairing when the
    // selection itself is ''/null), falling back to the first entry with a
    // usable id — never blindly `monitors[0]`, whose id may be ''.
    try {
      for (const entry of monitors) {
        try {
          const id: unknown = entry?.[0];
          if (typeof id === 'string' && id.length > 0 && id === selectedMonitorId) return id;
        } catch { /* keep scanning */ }
      }
      for (const entry of monitors) {
        try {
          const id: unknown = entry?.[0];
          if (typeof id === 'string' && id.length > 0) return id;
        } catch { /* keep scanning */ }
      }
    } catch { /* fall through to '' */ }
    return '';
  })();
  // Shared navigation focus landing: switching views moves focus to the
  // destination heading (the pending-nav effect above) instead of dropping
  // it to <body> when the outgoing view unmounts.
  // Guarded arming write: a throwing ref write must never block the tab
  // switch itself — the switch still happens below, only the pending
  // heading landing is skipped.
  const armPendingNavFocus = (): void => {
    try { pendingNavFocusRef.current = true; } catch { /* ref write guarded */ }
  };
  const navigate = (tab: StudioTab) => {
    // Same-tab navigation changes nothing: arming the pending-focus flag
    // would linger and land focus on a heading at some later unrelated
    // drawer/tab effect instead of this switch.
    if (tab === activeTab) return;
    armPendingNavFocus();
    setActiveTab(tab);
  };
  const navigateFromDrawer = (tab: StudioTab) => {
    // Same-tab guard (mirroring `navigate`/`openSettings`): arming the
    // pending-focus flag for a tab that is not changing would linger and
    // land focus on a heading at some later unrelated effect. The drawer
    // still closes; only the heading landing is skipped.
    if (tab !== activeTab) {
      // Not closeDetails: refocusing the opener would strand focus on the
      // outgoing view. The pending flag lands it on the destination heading.
      armPendingNavFocus();
    }
    setDetailsOpen(false);
    setActiveTab(tab);
  };
  // Settings via the context menu: the menu item unmounts on pick, so arm
  // the same heading landing as navigate() instead of dropping focus.
  const openSettings = useCallback(() => {
    if (activeTab === 'settings') return;
    armPendingNavFocus();
    setActiveTab('settings');
  }, [activeTab]);
  // A playlist deleted from the details drawer must not leave the Playlists
  // tab's App-lifted draft open for a playlist that no longer exists.
  const clearPlaylistDraftFor = useCallback((playlistId: string) => {
    setPlaylistDraftState((prev) => {
      if (!prev) return prev;
      // Trim compare with individually guarded draft/original id reads: a
      // padded stored id matches its trimmed counterpart, and a throwing
      // getter on one side degrades that side to no-match instead of
      // escaping the updater.
      const entryMatches = (entry: unknown): boolean => {
        try {
          const id: unknown = (entry as { playlistId?: unknown } | null | undefined)?.playlistId;
          return trimmedIdEquals(id, playlistId);
        } catch { return false; }
      };
      let draft: unknown;
      try { draft = prev.draft; } catch { draft = undefined; }
      let original: unknown;
      try { original = prev.original; } catch { original = undefined; }
      return (entryMatches(draft) || entryMatches(original)) ? null : prev;
    });
  }, []);

  // Retryable lazy components for this render's reset nonces (tab-switch
  // nonce for views, steam-open nonce / preview boundary key for modals):
  // a fresh nonce after a boundary reset yields a fresh lazy component
  // that retries its import, the same nonce yields the cached one.
  const PhotosApiView = retryableLazyView(loaders.photos, 'PhotosApiView', viewActiveNonces.photos ?? 0);
  const SteamWorkshopView = retryableLazyView(loaders.workshop, 'SteamWorkshopView', viewActiveNonces.workshop ?? 0);
  const PlaylistsView = retryableLazyView(loaders.playlists, 'PlaylistsView', viewActiveNonces.playlists ?? 0);
  const MonitorsView = retryableLazyView(loaders.monitors, 'MonitorsView', viewActiveNonces.monitors ?? 0);
  const SettingsView = retryableLazyView(loaders.settings, 'SettingsView', viewActiveNonces.settings ?? 0);
  const SteamAuthModal = retryableLazyView(() => import('./components/SteamAuthModal'), 'SteamAuthModal', steamLazyNonce);
  const WorkshopPreviewModal = retryableLazyView(() => import('./components/WorkshopPreviewModal'), 'WorkshopPreviewModal', previewBoundaryKey);

  const view = (() => {
    switch (activeTab) {
      case 'all': return <AllWallpapersView onOpenDetails={openDetails} onNavigate={navigate} />;
      case 'photos': return <PhotosApiView />;
      case 'workshop': return <SteamWorkshopView onOpenDetails={openDetails} />;
      case 'playlists': return <PlaylistsView draftState={playlistDraftState} onDraftStateChange={setPlaylistDraftState} />;
      case 'monitors': return <MonitorsView />;
      case 'settings': return <SettingsView />;
    }
  })();

  const navButton = ([key, label, Icon]: (typeof STUDIO_TABS)[number]) => (
    <button key={key} type="button" aria-current={activeTab === key ? 'page' : undefined} title={label}
      className={`nav-item ${activeTab === key ? 'is-active' : ''}`} onClick={() => navigate(key)}>
      <Icon size={16} strokeWidth={1.6} /><span>{label}</span>
    </button>
  );

  return (
    <div className={`app-window-frame studio-shell${nativeMacTitlebar ? ' native-titlebar' : ''}${windowsCaption ? ' windows-caption' : ''}`}>
      {/* Each lazy modal gets its own boundary, so a failed chunk loses only that modal. */}
      {/* Steam is keyed by its open state (no exit animation to preserve).
          The preview boundary key stays stable while its exit animation is
          pending and rotates failed-only (see the previewBoundaryKey state
          above), resetting a latched error for the next episode without
          remounting away a live exit or a healthy loaded chunk. */}
      <ModalErrorBoundary key={`steam:${steamModalOpen ? 'open' : 'closed'}`}
        onError={(err) => { handleSteamBoundaryError(steamLazyNonce); reportModalError('steam', err, closeSteamAuthModal); }}>
        <Suspense fallback={null}>
          {authOpen && <><SteamAuthModal /><ModalLoadSuccess onSuccess={clearSteamModalErrorEpisode} /></>}
        </Suspense>
      </ModalErrorBoundary>
      <ModalErrorBoundary key={previewBoundaryKey}
        onError={(err) => { try { previewErroredCloseRef.current = true; } catch { /* ref write guarded */ } reportModalError('preview', err, closeWorkshopPreview); }}>
        <Suspense fallback={null}>
          {previewOpen && <><WorkshopPreviewModal onExitComplete={handlePreviewExitComplete} /><ModalLoadSuccess onSuccess={clearPreviewModalErrorEpisode} /></>}
        </Suspense>
      </ModalErrorBoundary>
      <ShellFeedbackErrorBoundary resetKey={feedbackShowEpoch} toasts={feedbackToasts}
        confirm={feedbackConfirm} confirmQueue={feedbackConfirmQueue} trust={feedbackTrust}>
        <FeedbackHost floatingToasts={false} />
      </ShellFeedbackErrorBoundary>
      <ContextMenu onOpenSettings={openSettings} />
      <aside className="app-sidebar">
        {/* Windows keeps its window buttons top-right, so the sidebar needs no title bar row. */}
        {!windowsCaption && <div className="sidebar-titlebar" data-tauri-drag-region>{!nativeMacTitlebar && <WindowControls />}</div>}
        <div className="app-brand" data-tauri-drag-region><img src="/app-icon.png" width={23} height={23} alt="" /><span>TruongPaper</span></div>
        <nav aria-label="Studio views" className="sidebar-nav">
          {STUDIO_TABS.filter(([key]) => key !== 'settings').map(navButton)}
          <div className="sidebar-spacer" />
          <ShellFeedbackErrorBoundary resetKey={feedbackShowEpoch} toasts={feedbackToasts}>
            <StatusBanner />
          </ShellFeedbackErrorBoundary>
          <ResourceUsage cachedBytes={cachedBytes} />
          {navButton(STUDIO_TABS[STUDIO_TABS.length - 1])}
        </nav>
      </aside>

      <div className="workspace">
        <header className="workspace-titlebar" data-tauri-drag-region>
          <div className="workspace-controls">
            <Monitor size={14} aria-hidden="true" />
            <span className="workspace-label">Display:</span>
            <Dropdown className="display-select" label="Active display" value={activeId} options={monitors}
              onChange={handleSelectMonitor} placeholder="No displays connected" />
          </div>
          {(() => {
            // Closing via this button only applies when it represents the
            // current selection legitimately open; a 'none'/unloaded/no-monitor
            // source has nothing current to show, so the button stays disabled
            // even if a stale-selection drawer happens to be open.
            const hide = showInspector && showingCurrent;
            return (
              <button type="button" className={`button details-toggle ${hide ? 'is-active' : ''}`} aria-pressed={hide}
                disabled={!currentInspectable && !hide}
                onClick={(event) => {
                  // Guarded opener write: a throwing `currentTarget` read
                  // or ref write must never escape the click or skip the
                  // hide/open toggle below.
                  try { openerRef.current = event.currentTarget; } catch { /* opener tracking is best-effort */ }
                  if (hide) closeDetails(); else openCurrentDetails();
                }}>
                {hide ? 'Hide details' : 'Current wallpaper'}
              </button>
            );
          })()}
          {windowsCaption && <WindowsCaptionButtons />}
        </header>
        <div className={`workspace-body ${showInspector ? 'with-inspector' : ''}`}>
          <main className="content-viewport" onClickCapture={(event) => {
            // Guarded: a non-Element target, a missing/throwing `closest`,
            // or a hostile target must never escape the capture handler.
            try {
              const opener = (event.target as Element)?.closest?.('.wallpaper-details-button, .wallpaper-select');
              if (opener instanceof HTMLElement) openerRef.current = opener;
            } catch { /* opener tracking is best-effort */ }
          }}>
            {loadError && (
              <div role="alert" className="error-banner error-banner-dismissible">
                <span>{loadError}</span>
                <button type="button" ref={loadRetryBtnRef} className="button" onClick={() => {
                  // Park focus on the view heading BEFORE the attempt-start
                  // error clear unmounts this focused button. Guarded reads:
                  // a throwing `activeElement`/ref read degrades to no-focus
                  // (attempt still starts) instead of escaping the click.
                  let hadFocus = false;
                  try {
                    hadFocus = document.activeElement === loadRetryBtnRef.current || document.activeElement === document.body;
                  } catch { hadFocus = false; }
                  try { loadRetryHadFocusRef.current = hadFocus; } catch { /* ref write guarded */ }
                  try {
                    loadParkedHeadingRef.current = hadFocus ? focusViewHeadingEarly() : null;
                  } catch { try { loadParkedHeadingRef.current = null; } catch { /* ref write guarded */ } }
                  setLoadAttempt((n) => n + 1);
                }}>Retry</button>
              </div>
            )}
            <div key={activeTab} ref={viewContentRef} className={`view-content${activeTab === 'settings' ? ' settings-enter' : ''}`}>
              <ErrorBoundary key={`${activeTab}:${activeViewNonce}`}
                onError={() => handleViewBoundaryError(activeTab, activeViewNonce)}>
                <Suspense fallback={<div className="view-loading" role="status">Loading…</div>}>{effectiveDormant ? null : view}</Suspense>
              </ErrorBoundary>
            </div>
          </main>
          {showInspector && <div className="inspector-scrim" aria-hidden="true" onClick={closeDetails} />}
          <div className="inspector-slot" ref={inspectorSlotRef} inert={!showInspector} aria-hidden={!showInspector}>
            <DetailsDrawer active={showInspector} closeRef={closeButtonRef} onClose={closeDetails} onNavigate={navigateFromDrawer} onPlaylistDeleted={clearPlaylistDraftFor} />
          </div>
        </div>
        <PlaybackBar />
      </div>
    </div>
  );
};
export default App;
