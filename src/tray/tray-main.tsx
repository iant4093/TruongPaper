import '../theme/themes';
// src/tray/tray-main.tsx
import React from 'react';
import ReactDOM from 'react-dom/client';
import { TrayApp } from './TrayApp';
import '../styles/theme.css';
import '../styles/motion.css';
import { installMotion } from '../lib/motion';
import { installAppShell } from '../lib/appShell';
import '../blockPrint';

installMotion();
installAppShell({ appName: 'TruongPaper' });

// The popover has no use for the web view's Reload / Inspect menu.
document.addEventListener('contextmenu', (event) => event.preventDefault());

async function boot() {
  // The browser-preview mock is dev-only; production builds do not carry it.
  if (import.meta.env.DEV) (await import('../dev/mockTauri')).installBrowserPreviewMocksIfNeeded();
  ReactDOM.createRoot(document.getElementById('tray-root') as HTMLElement).render(
    <React.StrictMode>
      <TrayApp />
    </React.StrictMode>,
  );
}

void boot();
