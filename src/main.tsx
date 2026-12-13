// src/main.tsx
import React from 'react';
import ReactDOM from 'react-dom/client';
import App, { ErrorBoundary, safeErrorText } from './App';
import './styles/theme.css';

/** Last-resort boot UI (plain DOM) when even mounting React fails — never a white screen. */
function showBootError(error: unknown): void {
  const message = safeErrorText(error) || 'Unknown error';
  const root = document.getElementById('root') ?? document.body;
  root.replaceChildren();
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
  box.append(title, body, button);
  root.append(box);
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
