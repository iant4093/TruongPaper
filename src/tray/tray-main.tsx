// src/tray/tray-main.tsx
import React, { useEffect, useState } from 'react';
import ReactDOM from 'react-dom/client';
import { TrayApp } from './TrayApp';
import { StatusBanner } from '../components/Feedback';
import { useFeedback } from '../store/feedback';
import '../styles/theme.css';

// The popover has no use for the web view's Reload / Inspect menu.
// Guarded: a missing/throwing `document` at module evaluation must not
// abort the tray bundle import.
try {
  document.addEventListener('contextmenu', (event) => event.preventDefault());
} catch { /* no document events */ }

/**
 * Guarded error-text extraction (mirrors `safeErrorText` in `src/App.tsx`,
 * kept local so the tray bundle does not pull in the Studio shell): each
 * read (`instanceof`, the `message` getter, `String(...)`) is isolated, so
 * a revoked proxy, a throwing getter/`toString`, a null-prototype throw, or
 * a falsy throw degrades to a fallback instead of throwing while the
 * fallback UI is being derived. The tray boundary caches the derived string
 * in `getDerivedStateFromError` — render never re-derives it.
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
 *  `componentDidCatch` into the popover root. */
export function safeConsoleError(...args: unknown[]): void {
  try { console.error(...args); } catch { /* logging never breaks the boundary */ }
}

/** Last-resort boot UI (plain DOM) when even mounting React fails — never a blank popover.
 *  Every DOM touch is guarded (mirrors `showBootError` in `src/main.tsx`): a
 *  throwing root/body lookup, a `replaceChildren` that throws, or an
 *  `append` that throws must never escape this last resort — fall back to
 *  appending to `<body>` (then `<html>`) under its own guard. */
function showBootError(error: unknown): void {
  let message = 'Unknown error';
  try { message = safeErrorText(error) || 'Unknown error'; } catch { message = 'Unknown error'; }
  let root: Element | null = null;
  try { root = document.getElementById('tray-root'); } catch { root = null; }
  if (!root) {
    try { root = document.body; } catch { root = null; }
  }
  try { root?.replaceChildren(); } catch { /* append below is still attempted */ }
  // Every remaining DOM touch is its OWN guarded leg (mirrors `showBootError`
  // in `src/main.tsx`): a throwing createElement/setAttribute/style/
  // textContent/addEventListener degrades only that leg — the rest of the
  // box still builds and appends instead of aborting the last resort.
  const createLeg = (tag: string): HTMLElement | null => {
    try { return document.createElement(tag); } catch { return null; }
  };
  const box = createLeg('div');
  if (!box) return;
  try { box.setAttribute('role', 'alert'); } catch { /* attribute leg only */ }
  try {
    box.style.cssText =
      'max-width:480px;margin:12vh auto;padding:24px;font-family:system-ui,sans-serif;text-align:center;background-color:#111827;color:#f9fafb;border-radius:8px';
  } catch { /* style leg only */ }
  const title = createLeg('h1');
  if (title) {
    try { title.style.fontSize = '20px'; } catch { /* style leg only */ }
    try { title.style.color = '#f9fafb'; } catch { /* style leg only */ }
    try { title.textContent = 'TruongPaper tray could not start'; } catch { /* text leg only */ }
  }
  const body = createLeg('p');
  if (body) {
    try { body.style.color = '#f9fafb'; } catch { /* style leg only */ }
    try { body.textContent = `Something went wrong while starting: ${message}`; } catch { /* text leg only */ }
  }
  const button = createLeg('button') as HTMLButtonElement | null;
  if (button) {
    try { button.type = 'button'; } catch { /* type leg only */ }
    try {
      button.style.cssText =
        'background-color:#f9fafb;color:#111827;border:0;border-radius:4px;padding:8px 16px;font-family:system-ui,sans-serif;cursor:pointer';
    } catch { /* style leg only */ }
    try { button.textContent = 'Reload TruongPaper'; } catch { /* text leg only */ }
    try {
      button.addEventListener('click', () => {
        try { window.location.reload(); } catch { /* reload is best-effort */ }
      });
    } catch { /* listener leg only */ }
  }
  try {
    const parts = [title, body, button].filter((part): part is HTMLElement => part !== null);
    if (parts.length > 0) box.append(...parts);
  } catch { /* the box still appends below */ }
  let appended = false;
  try {
    if (root) { root.append(box); appended = true; }
  } catch { appended = false; }
  if (!appended) {
    // Only mark appended when the append ACTUALLY happened: a null body
    // (no document body yet) must fall through to the `<html>` fallback
    // below instead of claiming success with nothing painted.
    let bodyEl: Element | null = null;
    try { bodyEl = document.body; } catch { bodyEl = null; }
    if (bodyEl) {
      try {
        bodyEl.append(box);
        appended = true;
      } catch { appended = false; }
    }
  }
  if (!appended) {
    try { document.documentElement?.append(box); } catch { /* nothing left to paint on */ }
  }
}

/** Render-error boundary (mirrors the main window's `ErrorBoundary` in
 *  src/main.tsx): the boot catch below only covers failures BEFORE the first
 *  render, so a post-boot throw in TrayApp would otherwise
 *  unmount the whole root and leave a blank popover. The fallback reuses the
 *  boot-error presentation instead. */
export class TrayErrorBoundary extends React.Component<{ children: React.ReactNode }, { message: string; hasError: boolean }> {
  state: { message: string; hasError: boolean } = { message: '', hasError: false };

  static getDerivedStateFromError(error: unknown): { message: string; hasError: boolean } {
    try {
      return { message: safeErrorText(error), hasError: true };
    } catch {
      return { message: 'Unknown error', hasError: true };
    }
  }

  // Reset signals (mirroring `StatusBannerErrorBoundary` below): a latched
  // tray failure must not hide TrayApp for the popover's whole lifetime —
  // a NEW toasts array (a toast arrived/left) or a genuine popover show
  // (window focus / becoming visible again) clears the latch exactly once
  // per catch. The catch-time toasts identity is recorded so the very
  // store change that produced the throwing commit is suppressed (a
  // persistently throwing child cannot retry-loop on its own signal),
  // and a reset in flight drops duplicate signals for the same catch.
  lastCatchError: unknown = undefined;
  private lastCatchToasts: unknown = undefined;
  private hasCatchRecord = false;
  private latchResetPending = false;
  private unsubscribeToasts: (() => void) | null = null;

  private clearCatchRecord(): void {
    this.hasCatchRecord = false;
    this.lastCatchError = undefined;
    this.lastCatchToasts = undefined;
  }

  private resetLatchOnce = (force: boolean, nextToasts?: unknown, isStoreSignal = false): void => {
    try {
      if (!this.state.hasError) {
        this.latchResetPending = false;
        return;
      }
      if (this.latchResetPending) return;
      if (!force && isStoreSignal && this.hasCatchRecord
        && nextToasts !== undefined && nextToasts === this.lastCatchToasts) return;
      this.latchResetPending = true;
      const savedCatchError = this.lastCatchError;
      const savedToasts = this.lastCatchToasts;
      const savedHasRecord = this.hasCatchRecord;
      this.clearCatchRecord();
      let setStateFailed = false;
      try {
        this.setState({ hasError: false });
      } catch {
        setStateFailed = true;
        this.lastCatchError = savedCatchError;
        this.lastCatchToasts = savedToasts;
        this.hasCatchRecord = savedHasRecord;
      } finally {
        if (setStateFailed) this.latchResetPending = false;
      }
    } catch { /* a hostile state read never escapes a signal path */ }
  };

  private onShowSignal = (): void => {
    try {
      if (document.hidden) return;
    } catch { /* visibility unreadable: treat the signal as a show */ }
    this.resetLatchOnce(true);
  };

  componentDidMount(): void {
    try {
      this.unsubscribeToasts = useFeedback.subscribe((state, prevState) => {
        try {
          if (!this.state.hasError) return;
          const next: unknown = state?.toasts;
          const prev: unknown = prevState?.toasts;
          if (next === prev) return;
          this.resetLatchOnce(false, next, true);
        } catch { /* a hostile store shape never escapes the subscription */ }
      });
    } catch { /* subscription unavailable: the show reset still applies */ }
    try { document.addEventListener('visibilitychange', this.onShowSignal); } catch { /* no document events */ }
    try { window.addEventListener('focus', this.onShowSignal); } catch { /* no window events */ }
  }

  componentDidUpdate(): void {
    try {
      if (!this.state.hasError) this.latchResetPending = false;
    } catch { /* a hostile state read never escapes the update */ }
  }

  componentWillUnmount(): void {
    try { this.unsubscribeToasts?.(); } catch { /* already gone */ }
    this.unsubscribeToasts = null;
    try { document.removeEventListener('visibilitychange', this.onShowSignal); } catch { /* already gone */ }
    try { window.removeEventListener('focus', this.onShowSignal); } catch { /* already gone */ }
  }

  componentDidCatch(error: unknown): void {
    this.lastCatchError = error;
    try { this.lastCatchToasts = useFeedback.getState()?.toasts; } catch { this.lastCatchToasts = undefined; }
    this.hasCatchRecord = true;
    this.latchResetPending = false;
    safeConsoleError('TruongPaper tray hit a render error', error);
  }

  private reload = (): void => {
    // Guarded reload: a throwing `window.location` read/accessor (hostile
    // test double, revoked proxy) must never escape the click into the
    // popover root — the fallback stays usable without the reload.
    try { window.location.reload(); } catch { /* reload is best-effort */ }
  };

  render(): React.ReactNode {
    // `hasError` is tracked SEPARATELY from the caught value: a falsy
    // thrown value (`throw ''` / `throw 0` / `throw null`) stored with the
    // message alone could read as "no error", re-rendering the throwing
    // children into an unmount. The boolean records that a catch happened
    // regardless of what was thrown. The message is the guarded string
    // cached in `getDerivedStateFromError` — render reads only that.
    if (!this.state.hasError) return this.props.children;
    const message = this.state.message;
    return (
      <div role="alert" style={{ maxWidth: 480, margin: '12vh auto', padding: 24, fontFamily: 'system-ui, sans-serif', textAlign: 'center', backgroundColor: '#111827', color: '#f9fafb', borderRadius: 8 }}>
        <h1 style={{ fontSize: 20, color: '#f9fafb' }}>TruongPaper tray ran into a problem</h1>
        <p style={{ color: '#f9fafb' }}>Something went wrong while showing the tray: {message || 'Unknown error'}</p>
        <button type="button" onClick={this.reload} style={{ backgroundColor: '#f9fafb', color: '#111827', border: 0, borderRadius: 4, padding: '8px 16px', fontFamily: 'system-ui, sans-serif', cursor: 'pointer' }}>Reload TruongPaper</button>
      </div>
    );
  }
}

/** Boundary for the status banner ALONE: it sits outside `TrayErrorBoundary`
 *  (so tray toasts/Undo survive a TrayApp crash), but that left IT with no
 *  catcher at all — a banner throw would unmount the whole popover root.
 *  This boundary catches banner throws (including falsy ones, via the
 *  separate `hasError` boolean) and renders null: the tray itself stays up,
 *  only the banner disappears.
 *
 *  Reset (a transient throw must not latch the banner off forever): ALL
 *  reset signals — a NEW toasts array (a toast arrived or left), a caller
 *  `resetKey` rotation (popover reopen/focus), a `toasts` prop change, a
 *  feedback-store change, and a popover show — funnel through the single
 *  record-checked `resetLatchOnce` below. It resets only on a signal that
 *  differs from the catch-time record (or a genuine show, which is itself
 *  a post-catch event), and only once per catch: a signal that lands IN
 *  the throwing commit equals the record and is suppressed, so a
 *  persistently throwing banner cannot retry-loop, and duplicate signals
 *  for one catch (props + subscription + show firing together) collapse
 *  into one reset. */
export class StatusBannerErrorBoundary extends React.Component<
  { children: React.ReactNode; resetKey?: unknown; toasts?: unknown },
  { hasError: boolean }
> {
  state: { hasError: boolean } = { hasError: false };

  static getDerivedStateFromError(): { hasError: boolean } {
    return { hasError: true };
  }

  // Catch-time record (mirrors the shell boundary): the error identity
  // plus the `resetKey`/`toasts` prop identities AS OF the throwing
  // commit. `resetLatchOnce` compares against THIS record, never
  // `prevProps` — a same-commit prop change appears as a prevProps
  // difference in the post-catch update (and can be read there BEFORE
  // this record is written), so a prevProps reset would immediately
  // re-render the throwing children.
  lastCatchError: unknown = undefined;
  private lastCatchResetKey: unknown = undefined;
  private lastCatchToasts: unknown = undefined;
  private hasCatchRecord = false;
  /** True between a funnelled reset and the rerender it produces: every
   *  further signal for the SAME catch is a duplicate and is dropped. */
  private latchResetPending = false;

  private clearCatchRecord(): void {
    this.hasCatchRecord = false;
    this.lastCatchError = undefined;
    this.lastCatchResetKey = undefined;
    this.lastCatchToasts = undefined;
  }

  /** The single reset funnel for every signal path. `force` is reserved
   *  for a genuine post-catch show (focus/visible): that event IS the
   *  change, so it needs no identity diff — but it still resets only
   *  once per catch (the pending guard). Prop signals are record-checked
   *  (a same-commit change equals the record and is suppressed); a store
   *  signal is checked against the record's toasts when a record exists,
   *  and passes without one (the caller already verified the store
   *  identity actually changed). */
  private resetLatchOnce = (force: boolean, nextResetKey?: unknown, nextToasts?: unknown, isStoreSignal = false): void => {
    try {
      if (!this.state.hasError) {
        this.latchResetPending = false;
        return;
      }
      if (this.latchResetPending) return;
      if (!force) {
        if (isStoreSignal) {
          // Undefined-sentinel guard (mirroring the shell boundary in
          // App.tsx): an unreadable/absent store toasts value (`undefined`)
          // must never compare EQUAL to the catch record's absent `toasts`
          // prop and suppress this reset as a same-commit signal — the
          // subscription already verified the store identity changed.
          if (this.hasCatchRecord
            && nextToasts !== undefined
            && nextResetKey === this.lastCatchResetKey
            && nextToasts === this.lastCatchToasts) return;
        } else {
          if (!this.hasCatchRecord) return;
          if (nextResetKey === this.lastCatchResetKey && nextToasts === this.lastCatchToasts) return;
        }
      }
      this.latchResetPending = true;
      // Snapshot the catch record before clearing it: if setState throws,
      // the record is RESTORED (a later signal must still reset against
      // it) and the pending flag is cleared in the finally — otherwise
      // the pending guard stays latched forever and every later reset
      // signal for this catch is silently dropped.
      const savedCatchError = this.lastCatchError;
      const savedResetKey = this.lastCatchResetKey;
      const savedToasts = this.lastCatchToasts;
      const savedHasRecord = this.hasCatchRecord;
      this.clearCatchRecord();
      let setStateFailed = false;
      try {
        this.setState({ hasError: false });
      } catch {
        setStateFailed = true;
        this.lastCatchError = savedCatchError;
        this.lastCatchResetKey = savedResetKey;
        this.lastCatchToasts = savedToasts;
        this.hasCatchRecord = savedHasRecord;
      } finally {
        if (setStateFailed) this.latchResetPending = false;
      }
    } catch { /* a hostile state/props read never escapes a signal path */ }
  };

  componentDidCatch(error: unknown): void {
    this.lastCatchError = error;
    try { this.lastCatchResetKey = this.props.resetKey; } catch { this.lastCatchResetKey = undefined; }
    try { this.lastCatchToasts = this.props.toasts; } catch { this.lastCatchToasts = undefined; }
    this.hasCatchRecord = true;
    this.latchResetPending = false;
    safeConsoleError('TruongPaper tray status banner failed', error);
  }

  componentDidUpdate(): void {
    try {
      if (!this.state.hasError) {
        this.latchResetPending = false;
        return;
      }
    } catch { return; }
    let currentResetKey: unknown;
    let currentToasts: unknown;
    try { currentResetKey = this.props.resetKey; } catch { currentResetKey = undefined; }
    try { currentToasts = this.props.toasts; } catch { currentToasts = undefined; }
    this.resetLatchOnce(false, currentResetKey, currentToasts);
  }

  // Direct-usage reset path (the boot wiring passes `toasts`/`resetKey`
  // explicitly): also watch the feedback store itself, so a boundary
  // mounted around `<StatusBanner/>` without those props still clears its
  // latch when the toasts list identity changes (a new toast id arrived).
  // The store's next toasts ride as the funnel's `toasts` signal, so the
  // record check suppresses the very change that threw.
  private unsubscribeToasts: (() => void) | null = null;

  // Show-signal reset: when this boundary is the OUTERMOST catcher (its
  // children — including the hook-bearing wrapper — unmount while latched),
  // no child hook survives to bump a reset epoch, so the boundary listens
  // for popover shows itself (window focus / becoming visible again).
  private onShowSignal = (): void => {
    try {
      if (document.hidden) return;
    } catch { /* visibility unreadable: treat the signal as a show */ }
    this.resetLatchOnce(true);
  };

  componentDidMount(): void {
    try {
      this.unsubscribeToasts = useFeedback.subscribe((state, prevState) => {
        try {
          if (!this.state.hasError) return;
          const next: unknown = state?.toasts;
          const prev: unknown = prevState?.toasts;
          if (next === prev) return;
          let currentResetKey: unknown;
          try { currentResetKey = this.props.resetKey; } catch { currentResetKey = undefined; }
          this.resetLatchOnce(false, currentResetKey, next, true);
        } catch { /* a hostile store shape never escapes the subscription */ }
      });
    } catch { /* subscription unavailable: the prop/show resets still apply */ }
    try { document.addEventListener('visibilitychange', this.onShowSignal); } catch { /* no document events */ }
    try { window.addEventListener('focus', this.onShowSignal); } catch { /* no window events */ }
  }

  componentWillUnmount(): void {
    try { this.unsubscribeToasts?.(); } catch { /* already gone */ }
    this.unsubscribeToasts = null;
    try { document.removeEventListener('visibilitychange', this.onShowSignal); } catch { /* already gone */ }
    try { window.removeEventListener('focus', this.onShowSignal); } catch { /* already gone */ }
  }

  render(): React.ReactNode {
    if (!this.state.hasError) return this.props.children;
    return null;
  }
}

const EMPTY_TRAY_TOASTS: never[] = [];

/** The tray status banner with its reset wiring: subscribes to the feedback
 *  toasts (guarded read — a foreign store must not throw here either) and
 *  to popover show signals (window focus / becoming visible again), and
 *  feeds both into `StatusBannerErrorBoundary` as reset signals, so a
 *  latched banner failure clears when a new toast arrives or the popover
 *  is reopened, instead of hiding the banner for the popover's lifetime.
 *  The hooks live HERE (the wrapper), and the exported `TrayStatusBanner`
 *  below wraps this component in an outer `StatusBannerErrorBoundary`:
 *  a throw from these hooks themselves is then caught by that boundary
 *  (rendering null) instead of escaping to the popover root, which has no
 *  other catcher for the banner subtree. */
const TrayStatusBannerInner: React.FC = () => {
  const toasts = useFeedback((s) => {
    try {
      const value: unknown = s.toasts;
      return Array.isArray(value) ? value : EMPTY_TRAY_TOASTS;
    } catch { return EMPTY_TRAY_TOASTS; }
  });
  const [showEpoch, setShowEpoch] = useState(0);
  useEffect(() => {
    const bumpShowEpoch = (): void => {
      try {
        if (document.hidden) return;
      } catch { /* visibility unreadable: treat the signal as a show */ }
      setShowEpoch((n) => n + 1);
    };
    const onVisible = (): void => bumpShowEpoch();
    try { document.addEventListener('visibilitychange', onVisible); } catch { /* no document events */ }
    try { window.addEventListener('focus', onVisible); } catch { /* no window events */ }
    return () => {
      try { document.removeEventListener('visibilitychange', onVisible); } catch { /* already gone */ }
      try { window.removeEventListener('focus', onVisible); } catch { /* already gone */ }
    };
  }, []);
  return (
    <StatusBannerErrorBoundary resetKey={showEpoch} toasts={toasts}>
      <StatusBanner />
    </StatusBannerErrorBoundary>
  );
};

/** Hook-free outer wrapper: the boundary wraps the hook-bearing inner
 *  component, so a throw from those hooks renders null here instead of
 *  unmounting the whole popover root. (`TrayApp` stays separate, under
 *  its own `TrayErrorBoundary` in the boot tree.) */
export const TrayStatusBanner: React.FC = () => (
  <StatusBannerErrorBoundary>
    <TrayStatusBannerInner />
  </StatusBannerErrorBoundary>
);

async function boot() {
  // The browser-preview mock is dev-only; production builds do not carry it.
  // Guarded: a preview-import/install rejection (or sync throw) must never
  // abort boot when the real Tauri IPC is present — the tray below mounts
  // against it either way.
  if (import.meta.env.DEV) {
    try {
      await (await import('../dev/mockTauri')).installBrowserPreviewMocksIfNeeded('tray-popover');
    } catch { /* preview unavailable: boot continues on the real IPC */ }
  }
  const root = document.getElementById('tray-root');
  if (!root) throw new Error('The tray root element is missing.');
  ReactDOM.createRoot(root).render(
    <React.StrictMode>
      {/* The boundary wraps `TrayApp` ALONE: a TrayApp render throw shows
          the boundary fallback in its place, while the status banner
          (tray toasts and Undo) stays mounted and usable outside it
          instead of unmounting with the thing that threw. */}
      <TrayErrorBoundary>
        <TrayApp />
      </TrayErrorBoundary>
      {/* The tray mounts no floating toast stack; the status banner is how tray
          toasts (and Undo) surface here. Its own boundary keeps a banner
          throw from unmounting the whole popover (renders null), and resets
          on a new toast / popover reopen so a transient throw recovers. */}
      <TrayStatusBanner />
    </React.StrictMode>
  );
}

void boot().catch((error) => {
  try {
    showBootError(error);
  } catch {
    // Nothing sensible left to paint on.
  }
});
