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

/** Last-resort boot UI (plain DOM) when even mounting React fails — never a blank popover. */
function showBootError(error: unknown): void {
  const message = safeErrorText(error) || 'Unknown error';
  const root = document.getElementById('tray-root') ?? document.body;
  root.replaceChildren();
  const box = document.createElement('div');
  box.setAttribute('role', 'alert');
  box.style.cssText =
    'max-width:480px;margin:12vh auto;padding:24px;font-family:system-ui,sans-serif;text-align:center;background-color:#111827;color:#f9fafb;border-radius:8px';
  const title = document.createElement('h1');
  title.style.fontSize = '20px';
  title.style.color = '#f9fafb';
  title.textContent = 'TruongPaper tray could not start';
  const body = document.createElement('p');
  body.style.color = '#f9fafb';
  body.textContent = `Something went wrong while starting: ${message}`;
  const button = document.createElement('button');
  button.type = 'button';
  button.style.cssText =
    'background-color:#f9fafb;color:#111827;border:0;border-radius:4px;padding:8px 16px;font-family:system-ui,sans-serif;cursor:pointer';
  button.textContent = 'Reload TruongPaper';
  button.addEventListener('click', () => window.location.reload());
  box.append(title, body, button);
  root.append(box);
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

  componentDidCatch(error: unknown): void {
    safeConsoleError('TruongPaper tray hit a render error', error);
  }

  private reload = (): void => {
    window.location.reload();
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
 *  Reset (a transient throw must not latch the banner off forever): when
 *  the reset signal changes identity — a NEW toasts array (a toast arrived
 *  or left, i.e. the banner's content moved to a new toast id), a caller
 *  `resetKey` rotation (popover reopen/focus), or a `toasts` prop change —
 *  `componentDidUpdate` clears the latch so the banner remounts and retries
 *  against the new content. The latch clears ONLY on such a change, never
 *  merely because the parent re-rendered, so a persistently throwing
 *  banner cannot retry-loop. */
export class StatusBannerErrorBoundary extends React.Component<
  { children: React.ReactNode; resetKey?: unknown; toasts?: unknown },
  { hasError: boolean }
> {
  state: { hasError: boolean } = { hasError: false };

  static getDerivedStateFromError(): { hasError: boolean } {
    return { hasError: true };
  }

  componentDidCatch(error: unknown): void {
    safeConsoleError('TruongPaper tray status banner failed', error);
  }

  componentDidUpdate(prevProps: { resetKey?: unknown; toasts?: unknown }): void {
    if (!this.state.hasError) return;
    if (prevProps.resetKey !== this.props.resetKey || prevProps.toasts !== this.props.toasts) {
      this.setState({ hasError: false });
    }
  }

  // Direct-usage reset path (the boot wiring passes `toasts`/`resetKey`
  // explicitly): also watch the feedback store itself, so a boundary
  // mounted around `<StatusBanner/>` without those props still clears its
  // latch when the toasts list identity changes (a new toast id arrived).
  private unsubscribeToasts: (() => void) | null = null;

  // Show-signal reset: when this boundary is the OUTERMOST catcher (its
  // children — including the hook-bearing wrapper — unmount while latched),
  // no child hook survives to bump a reset epoch, so the boundary listens
  // for popover shows itself (window focus / becoming visible again).
  private onShowSignal = (): void => {
    try {
      if (document.hidden) return;
    } catch { /* visibility unreadable: treat the signal as a show */ }
    try {
      if (this.state.hasError) this.setState({ hasError: false });
    } catch { /* a hostile state read never escapes the listener */ }
  };

  componentDidMount(): void {
    try {
      this.unsubscribeToasts = useFeedback.subscribe((state, prevState) => {
        try {
          if (!this.state.hasError) return;
          const next: unknown = state?.toasts;
          const prev: unknown = prevState?.toasts;
          if (next !== prev) this.setState({ hasError: false });
        } catch { /* a hostile store shape never escapes the subscription */ }
      });
    } catch { /* subscription unavailable: the prop-driven reset still applies */ }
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
  if (import.meta.env.DEV) (await import('../dev/mockTauri')).installBrowserPreviewMocksIfNeeded('tray-popover');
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
