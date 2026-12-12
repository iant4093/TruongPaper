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
  const message = error instanceof Error ? error.message : String(error);
  const root = document.getElementById('tray-root') ?? document.body;
  root.replaceChildren();
  const box = document.createElement('div');
  box.setAttribute('role', 'alert');
  box.style.cssText =
    'max-width:480px;margin:12vh auto;padding:24px;font-family:system-ui,sans-serif;text-align:center';
  const title = document.createElement('h1');
  title.style.fontSize = '20px';
  title.textContent = 'TruongPaper tray could not start';
  const body = document.createElement('p');
  body.textContent = `Something went wrong while starting: ${message}`;
  const button = document.createElement('button');
  button.type = 'button';
  button.textContent = 'Reload TruongPaper';
  button.addEventListener('click', () => window.location.reload());
  box.append(title, body, button);
  root.append(box);
}

/** Render-error boundary (mirrors the main window's `ErrorBoundary` in
 *  src/main.tsx): the boot catch below only covers failures BEFORE the first
 *  render, so a post-boot throw in TrayApp/StatusBanner would otherwise
 *  unmount the whole root and leave a blank popover. The fallback reuses the
 *  boot-error presentation instead. */
export class TrayErrorBoundary extends React.Component<{ children: React.ReactNode }, { error: Error | null }> {
  state: { error: Error | null } = { error: null };

  static getDerivedStateFromError(error: Error): { error: Error } {
    return { error };
  }

  componentDidCatch(error: Error): void {
    console.error('TruongPaper tray hit a render error', error);
  }

  private reload = (): void => {
    window.location.reload();
  };

  render(): React.ReactNode {
    if (!this.state.error) return this.props.children;
    return (
      <div role="alert" style={{ maxWidth: 480, margin: '12vh auto', padding: 24, fontFamily: 'system-ui, sans-serif', textAlign: 'center' }}>
        <h1 style={{ fontSize: 20 }}>TruongPaper tray ran into a problem</h1>
        <p>Something went wrong while showing the tray: {this.state.error.message}</p>
        <button type="button" onClick={this.reload}>Reload TruongPaper</button>
      </div>
    );
  }
}

async function boot() {
  // The browser-preview mock is dev-only; production builds do not carry it.
  if (import.meta.env.DEV) (await import('../dev/mockTauri')).installBrowserPreviewMocksIfNeeded();
  const root = document.getElementById('tray-root');
  if (!root) throw new Error('The tray root element is missing.');
  ReactDOM.createRoot(root).render(
    <React.StrictMode>
      <TrayErrorBoundary>
        <TrayApp />
        {/* The tray mounts no floating toast stack; the status banner is how tray
            toasts (and Undo) surface here. */}
        <StatusBanner />
      </TrayErrorBoundary>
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
