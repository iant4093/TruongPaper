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
  let message = 'Unknown error';
  try { message = safeErrorText(error) || 'Unknown error'; } catch { message = 'Unknown error'; }
  let root: Element | null = null;
  try { root = document.getElementById('root'); } catch { root = null; }
  if (!root) {
    try { root = document.body; } catch { root = null; }
  }
  try { root?.replaceChildren(); } catch { /* append below is still attempted */ }
  // Every remaining DOM touch is its OWN guarded leg: a throwing
  // createElement/setAttribute/style/textContent/addEventListener (or a
  // hostile element proxy) degrades only that leg — the rest of the box
  // still builds and appends, instead of aborting the whole last resort.
  const createLeg = (tag: string): HTMLElement | null => {
    try { return document.createElement(tag); } catch { return null; }
  };
  const box = createLeg('div');
  if (!box) {
    // No box can be built (createElement('div') itself failed): paint the
    // message as bare text on the root/body/html host instead of returning
    // to a white screen. Each host read/write is its own guarded leg.
    const text = `TruongPaper could not start: ${message}`;
    const hosts: Array<() => Element | null> = [
      () => root,
      () => { try { return document.body; } catch { return null; } },
      () => { try { return document.documentElement; } catch { return null; } },
    ];
    for (const readHost of hosts) {
      try {
        const host = readHost();
        if (!host) continue;
        try { host.textContent = text; return; } catch { /* try the next host */ }
      } catch { /* try the next host */ }
    }
    return;
  }
  try { box.setAttribute('role', 'alert'); } catch { /* attribute leg only */ }
  try {
    box.style.cssText =
      'max-width:480px;margin:12vh auto;padding:24px;font-family:system-ui,sans-serif;text-align:center;background-color:#111827;color:#f9fafb;border-radius:8px';
  } catch { /* style leg only */ }
  const title = createLeg('h1');
  if (title) {
    try { title.style.fontSize = '20px'; } catch { /* style leg only */ }
    try { title.style.color = '#f9fafb'; } catch { /* style leg only */ }
    try { title.textContent = 'TruongPaper could not start'; } catch { /* text leg only */ }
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

async function boot() {
  // The browser-preview mock is dev-only; production builds do not carry it.
  // Guarded: a preview-import/install rejection (or sync throw) must never
  // abort boot when the real Tauri IPC is present — the app below mounts
  // against it either way.
  if (import.meta.env.DEV) {
    try {
      await (await import('./dev/mockTauri')).installBrowserPreviewMocksIfNeeded();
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
