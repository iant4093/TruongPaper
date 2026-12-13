// src/tray/tray-main.tsx
import React from 'react';
import ReactDOM from 'react-dom/client';
import { TrayApp } from './TrayApp';
import { StatusBanner } from '../components/Feedback';
import '../styles/theme.css';

// The popover has no use for the web view's Reload / Inspect menu.
document.addEventListener('contextmenu', (event) => event.preventDefault());

/** Last-resort boot UI (plain DOM) when even mounting React fails — never a blank popover. */
function showBootError(error: unknown): void {
  const message = (error instanceof Error ? error.message : String(error)) || 'Unknown error';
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
export class TrayErrorBoundary extends React.Component<{ children: React.ReactNode }, { error: unknown; hasError: boolean }> {
  state: { error: unknown; hasError: boolean } = { error: null, hasError: false };

  static getDerivedStateFromError(error: unknown): { error: unknown; hasError: boolean } {
    return { error, hasError: true };
  }

  componentDidCatch(error: unknown): void {
    console.error('TruongPaper tray hit a render error', error);
  }

  private reload = (): void => {
    window.location.reload();
  };

  render(): React.ReactNode {
    // `hasError` is tracked SEPARATELY from the caught value: a falsy
    // thrown value (`throw ''` / `throw 0` / `throw null`) stored as
    // `error` alone reads as "no error", re-rendering the throwing
    // children into an unmount. The boolean records that a catch
    // happened regardless of what was thrown.
    if (!this.state.hasError) return this.props.children;
    // Message fallback via `String(error)`: a truthy non-Error throw has
    // no `.message` to read, and an `Error` with an empty message still
    // stringifies to its name — never render a blank reason.
    const caught = this.state.error;
    const message = caught instanceof Error
      ? caught.message || String(caught)
      : String(caught);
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
 *  only the banner disappears. */
export class StatusBannerErrorBoundary extends React.Component<{ children: React.ReactNode }, { hasError: boolean }> {
  state: { hasError: boolean } = { hasError: false };

  static getDerivedStateFromError(): { hasError: boolean } {
    return { hasError: true };
  }

  componentDidCatch(error: unknown): void {
    console.error('TruongPaper tray status banner failed', error);
  }

  render(): React.ReactNode {
    if (!this.state.hasError) return this.props.children;
    return null;
  }
}

async function boot() {
  // The browser-preview mock is dev-only; production builds do not carry it.
  if (import.meta.env.DEV) (await import('../dev/mockTauri')).installBrowserPreviewMocksIfNeeded();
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
          throw from unmounting the whole popover (renders null). */}
      <StatusBannerErrorBoundary>
        <StatusBanner />
      </StatusBannerErrorBoundary>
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
