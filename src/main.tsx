// src/main.tsx
import React from 'react';
import ReactDOM from 'react-dom/client';
import App, { ErrorBoundary, safeErrorText } from './App';
import './styles/theme.css';

/** Last-resort boot UI (plain DOM) when even mounting React fails — never a white screen.
 *  Every DOM touch is guarded: a throwing `getElementById`/`document.body`
 *  lookup, a `replaceChildren` that throws, or an `append` that throws must
 *  never escape this last resort (which would leave a white screen AND
 *  swallow the original boot error) — fall back to appending to `<body>`
 *  (then `<html>`) under its own guard. */
function showBootError(error: unknown): void {
  const message = safeErrorText(error) || 'Unknown error';
  let root: Element | null = null;
  try { root = document.getElementById('root'); } catch { root = null; }
  if (!root) {
    try { root = document.body; } catch { root = null; }
  }
  try { root?.replaceChildren(); } catch { /* append below is still attempted */ }
  const box = document.createElement('div');
  box.setAttribute('role', 'alert');
  box.style.cssText =
    'max-width:480px;margin:12vh auto;padding:24px;font-family:system-ui,sans-serif;text-align:center;background-color:#111827;color:#f9fafb;border-radius:8px';
  const title = document.createElement('h1');
  title.style.fontSize = '20px';
  title.style.color = '#f9fafb';
  title.textContent = 'TruongPaper could not start';
  const body = document.createElement('p');
  body.style.color = '#f9fafb';
  body.textContent = `Something went wrong while starting: ${message}`;
  const button = document.createElement('button');
  button.type = 'button';
  button.style.cssText =
    'background-color:#f9fafb;color:#111827;border:0;border-radius:4px;padding:8px 16px;font-family:system-ui,sans-serif;cursor:pointer';
  button.textContent = 'Reload TruongPaper';
  button.addEventListener('click', () => window.location.reload());
  try { box.append(title, body, button); } catch { /* the box still appends below */ }
  let appended = false;
  try {
    if (root) { root.append(box); appended = true; }
  } catch { appended = false; }
  if (!appended) {
    try {
      document.body?.append(box);
      appended = true;
    } catch { appended = false; }
  }
  if (!appended) {
    try { document.documentElement?.append(box); } catch { /* nothing left to paint on */ }
  }
}

async function boot() {
  // The browser-preview mock is dev-only; production builds do not carry it.
  // Guarded: a preview-import/install rejection (or sync throw) must never
  // abort boot when the real Tauri IPC is present — the app below mounts
  // against it either way.
  if (import.meta.env.DEV) {
    try {
      (await import('./dev/mockTauri')).installBrowserPreviewMocksIfNeeded();
    } catch { /* preview unavailable: boot continues on the real IPC */ }
  }
  const root = document.getElementById('root');
  if (!root) throw new Error('The app root element is missing.');
  ReactDOM.createRoot(root).render(
    <React.StrictMode>
      <ErrorBoundary>
        <App />
      </ErrorBoundary>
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
