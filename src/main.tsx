import './theme/themes';
// src/main.tsx
import React from 'react';
import ReactDOM from 'react-dom/client';
import App from './App';
import { ErrorBoundary } from './components/ErrorBoundary';
import './styles/theme.css';
import './styles/motion.css';
import { installMotion } from './lib/motion';
import './blockPrint';

installMotion();

async function boot() {
  // The browser-preview mock is dev-only; production builds do not carry it.
  if (import.meta.env.DEV) (await import('./dev/mockTauri')).installBrowserPreviewMocksIfNeeded();
  ReactDOM.createRoot(document.getElementById('root') as HTMLElement).render(
    <React.StrictMode>
      <ErrorBoundary>
        <App />
      </ErrorBoundary>
    </React.StrictMode>
  );
}

void boot();
