// src/tray/tray-main.tsx
import React from 'react';
import ReactDOM from 'react-dom/client';
import { TrayApp } from './TrayApp';
import { StatusBanner } from '../components/Feedback';
import '../styles/theme.css';

// The popover has no use for the web view's Reload / Inspect menu.
document.addEventListener('contextmenu', (event) => event.preventDefault());

async function boot() {
  // The browser-preview mock is dev-only; production builds do not carry it.
  if (import.meta.env.DEV) (await import('../dev/mockTauri')).installBrowserPreviewMocksIfNeeded();
  ReactDOM.createRoot(document.getElementById('tray-root') as HTMLElement).render(
    <React.StrictMode>
      <TrayApp />
      {/* The tray mounts no floating toast stack; the status banner is how tray
          toasts (and Undo) surface here. */}
      <StatusBanner />
    </React.StrictMode>
  );
}

void boot();
