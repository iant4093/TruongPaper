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

async function boot() {
  // The browser-preview mock is dev-only; production builds do not carry it.
  if (import.meta.env.DEV) (await import('../dev/mockTauri')).installBrowserPreviewMocksIfNeeded();
  const root = document.getElementById('tray-root');
  if (!root) throw new Error('The tray root element is missing.');
  ReactDOM.createRoot(root).render(
    <React.StrictMode>
      <TrayApp />
      {/* The tray mounts no floating toast stack; the status banner is how tray
          toasts (and Undo) surface here. */}
      <StatusBanner />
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
