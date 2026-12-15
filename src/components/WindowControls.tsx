// src/components/WindowControls.tsx
// Window controls for the frameless (decorations: false) studio window: Windows-style caption
// buttons (minimize, maximize/restore, close) on Windows, "traffic lights" elsewhere. macOS uses
// its native overlay title bar and shows neither.
import React, { useEffect, useLayoutEffect, useState } from 'react';
import { getCurrentWindow } from '@tauri-apps/api/window';
import { invoke } from '@tauri-apps/api/core';

export const isWindowsPlatform = () => /Win/.test(navigator.platform);

type AppWindow = ReturnType<typeof getCurrentWindow>;
const run = (fn: (w: AppWindow) => Promise<unknown>) => () => {
  // Async-wrapped: a synchronously-throwing window method/getter must not
  // escape the click handler (round-22 slice 96).
  void Promise.resolve().then(() => fn(getCurrentWindow())).catch(() => {});
};

/** Close = hide only when the tray can bring Studio back; otherwise quit for real
    (a tray-less Linux setup would strand a windowless process after hide()).
    A failed query also closes: hide is only sound when reopenability is confirmed. */
const closeStudio = async (w: AppWindow) => {
  // Async-wrapped so a synchronously-throwing invoke also fails closed (close).
  const reopenable = await Promise.resolve()
    .then(() => invoke<boolean>('tray_is_reopenable'))
    .catch(() => false);
  if (reopenable === true) await w.hide();
  else await w.close();
};

/** Whether closing here hides to a tray that can reopen Studio (fail-closed
 *  false on error, matching closeStudio): drives the close button's label,
 *  so it never promises "Hide" when the click would actually quit. */
const useTrayReopenable = (): boolean => {
  const [reopenable, setReopenable] = useState(false);
  useEffect(() => {
    let alive = true;
    let retryTimer: number | undefined;
    let attempt = 0;
    let querySeq = 0;
    let inFlightSeq = 0;
    const MAX_RETRIES = 5;
    const clearRetryTimer = () => {
      if (retryTimer !== undefined) { window.clearTimeout(retryTimer); retryTimer = undefined; }
    };
    const query = () => {
      // Single-flight: a focus (or retry) arriving while a query is already
      // in flight must not start a concurrent one whose slower, older
      // result could land after — and overwrite — the fresh one.
      if (inFlightSeq !== 0) return;
      const seq = ++querySeq;
      inFlightSeq = seq;
      // Async-wrapped so a synchronously-throwing invoke also fails closed.
      void Promise.resolve()
        .then(() => invoke<boolean>('tray_is_reopenable'))
        .then((v) => {
          if (inFlightSeq === seq) inFlightSeq = 0;
          if (!alive || seq !== querySeq) return;
          clearRetryTimer();
          attempt = 0;
          setReopenable(v === true);
        })
        .catch(() => {
          if (inFlightSeq === seq) inFlightSeq = 0;
          if (!alive || seq !== querySeq) return;
          setReopenable(false);
          // Bounded backoff: a transiently failing query must not stick the
          // label at "Close" forever when the click would actually hide.
          if (attempt < MAX_RETRIES) {
            const delay = Math.min(8000, 500 * 2 ** attempt);
            attempt += 1;
            clearRetryTimer();
            retryTimer = window.setTimeout(() => { retryTimer = undefined; query(); }, delay);
          }
        });
    };
    query();
    // Re-query on window focus: the tray may have become (un)available
    // while this window was unfocused, and the label must track it.
    const onFocus = () => {
      attempt = 0;
      clearRetryTimer();
      query();
    };
    window.addEventListener('focus', onFocus);
    return () => {
      alive = false;
      querySeq += 1;
      inFlightSeq = 0;
      clearRetryTimer();
      window.removeEventListener('focus', onFocus);
    };
  }, []);
  return reopenable;
};

const dot = (color: string): React.CSSProperties => ({
  // 24px hit area with a 12px visible dot painted at its centre.
  width: 24,
  height: 24,
  borderRadius: '50%',
  border: 'none',
  padding: 0,
  background: `radial-gradient(circle, ${color} 6px, transparent 6.5px)`,
  cursor: 'pointer',
});

export const WindowControls: React.FC = () => {
  const reopenable = useTrayReopenable();
  // Unknown until the first sync lands; the sync runs in a layout effect so the correct
  // label/glyph is in place before the first paint wherever possible.
  const [maximized, setMaximized] = useState<boolean | null>(null);
  useLayoutEffect(() => {
    let alive = true;
    let unlisten: (() => void) | undefined;
    // Async-wrapped getter calls: a synchronously-throwing getCurrentWindow()
    // (real getter dereferences __TAURI_INTERNALS__) must fail closed to the
    // unknown state instead of escaping the layout effect to the boundary.
    const sync = () => {
      void Promise.resolve().then(() => getCurrentWindow().isMaximized())
        .then((m) => { if (alive) setMaximized(m); }).catch(() => {});
    };
    sync();
    try {
      void getCurrentWindow().onResized(sync).then((fn) => { if (alive) unlisten = fn; else fn(); }).catch(() => {});
    } catch { /* sync-throwing getter: stay in the unknown state, no resize sync */ }
    return () => { alive = false; try { unlisten?.(); } catch { /* a throwing/non-function unlisten must not escape effect cleanup */ } };
  }, []);
  return (
    <div style={{ display: 'flex', gap: 8, alignItems: 'center' }}>
      {/* Closing the studio only hides it; TruongPaper keeps running in the menu bar / system tray. */}
      <button type="button" aria-label={reopenable ? 'Hide window' : 'Close window'} title={reopenable ? 'Close (hide to tray)' : 'Close window'} style={dot('#ff5f57')} onClick={run(closeStudio)} />
      <button type="button" aria-label="Minimize window" title="Minimize" style={dot('#febc2e')} onClick={run((w) => w.minimize())} />
      <button type="button" aria-label={maximized === null ? 'Toggle window size' : maximized ? 'Restore window' : 'Maximize window'} title={maximized === null ? 'Window size' : maximized ? 'Restore Down' : 'Maximize'}
        style={dot('#28c840')} onClick={run(async (w) => { await w.toggleMaximize(); setMaximized(await w.isMaximized()); })} />
    </div>
  );
};

/** 10x10 glyphs drawn like Windows 11's Segoe Fluent caption icons. */
const Glyph: React.FC<{ kind: 'minimize' | 'maximize' | 'restore' | 'close' | 'unknown' }> = ({ kind }) => (
  <svg width="10" height="10" viewBox="0 0 10 10" aria-hidden="true" fill="none" stroke="currentColor" strokeWidth="1"
    shapeRendering="crispEdges">
    {kind === 'unknown' && <rect x="0.5" y="0.5" width="9" height="9" rx="1" strokeDasharray="2 2" />}
    {kind === 'minimize' && <path d="M0 5.5h10" />}
    {kind === 'maximize' && <rect x="0.5" y="0.5" width="9" height="9" rx="1" />}
    {kind === 'restore' && <><rect x="0.5" y="2.5" width="7" height="7" rx="1" /><path d="M2.5 2.5V1.5a1 1 0 0 1 1-1h5a1 1 0 0 1 1 1v5a1 1 0 0 1-1 1h-1" /></>}
    {kind === 'close' && <path d="M0.5 0.5l9 9M9.5 0.5l-9 9" shapeRendering="geometricPrecision" />}
  </svg>
);

/** Windows 11 caption buttons for the top-right corner of the studio window. */
export const WindowsCaptionButtons: React.FC = () => {
  const reopenable = useTrayReopenable();
  const [maximized, setMaximized] = useState<boolean | null>(null);
  useLayoutEffect(() => {
    let alive = true;
    let unlisten: (() => void) | undefined;
    // Async-wrapped getter calls: a synchronously-throwing getCurrentWindow()
    // (real getter dereferences __TAURI_INTERNALS__) must fail closed to the
    // unknown state instead of escaping the layout effect to the boundary.
    const sync = () => {
      void Promise.resolve().then(() => getCurrentWindow().isMaximized())
        .then((m) => { if (alive) setMaximized(m); }).catch(() => {});
    };
    sync();
    try {
      void getCurrentWindow().onResized(sync).then((fn) => { if (alive) unlisten = fn; else fn(); }).catch(() => {});
    } catch { /* sync-throwing getter: stay in the unknown state, no resize sync */ }
    return () => { alive = false; try { unlisten?.(); } catch { /* a throwing/non-function unlisten must not escape effect cleanup */ } };
  }, []);
  return (
    <div className="caption-buttons">
      <button type="button" className="caption-button" aria-label="Minimize window" title="Minimize"
        onClick={run((w) => w.minimize())}><Glyph kind="minimize" /></button>
      <button type="button" className="caption-button" aria-label={maximized === null ? 'Toggle window size' : maximized ? 'Restore window' : 'Maximize window'}
        title={maximized === null ? 'Window size' : maximized ? 'Restore Down' : 'Maximize'}
        onClick={run(async (w) => { await w.toggleMaximize(); setMaximized(await w.isMaximized()); })}>
        <Glyph kind={maximized === null ? 'unknown' : maximized ? 'restore' : 'maximize'} />
      </button>
      {/* Closing the studio only hides it when a tray can reopen it; otherwise it quits. */}
      <button type="button" className="caption-button caption-close" aria-label={reopenable ? 'Hide window' : 'Close window'} title={reopenable ? 'Close (hide to tray)' : 'Close window'}
        onClick={run(closeStudio)}><Glyph kind="close" /></button>
    </div>
  );
};
