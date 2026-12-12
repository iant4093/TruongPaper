import React, { useEffect, useRef } from 'react';

/** A wallpaper that failed to load: a plain sentence first, the raw backend message behind "Show details". */
export const LoadErrorCard: React.FC<{
  title: string;
  message: string;
  monitorName?: string;
  className?: string;
  /** A retry is in flight: both actions stay inert until it settles. */
  retrying?: boolean;
  /** Shared busy elsewhere (e.g. the playback footer): actions stay inert too. */
  actionsDisabled?: boolean;
  onRetry: () => void;
  onDismiss: () => void;
}> = ({ title, message, monitorName, className = 'load-error-card', retrying = false, actionsDisabled = false, onRetry, onDismiss }) => {
  const rootRef = useRef<HTMLDivElement>(null);
  const retryingRef = useRef(retrying);
  retryingRef.current = retrying;
  // Unmounting must not leave retryingRef frozen at its last (in-flight)
  // value for a still-running rescue loop in an act() closure: reset it so
  // the disconnected card rescues immediately instead of deferring ~3s.
  useEffect(() => () => { retryingRef.current = false; }, []);
  // Either action can unmount this card (a successful retry, or a dismiss): focus must
  // not fall to <body>. Rescue runs once the action has settled — for a retry that
  // means waiting out the in-flight retry (its button is disabled, so focus is
  // already on <body>) instead of firing mid-flight. The rescue is skipped
  // entirely while the retry is in flight; on settle-failure (card still here)
  // focus lands on this card's heading, and when the card is gone it lands on
  // the NEXT card after it (captured index), not the first card on the page.
  const act = (fn: () => void, isRetry = false) => () => {
    const root = rootRef.current;
    const headingSel = '.load-error-card [data-load-error-title], .tray-load-error [data-load-error-title]';
    const indexBefore = root
      ? [...document.querySelectorAll<HTMLElement>(headingSel)].findIndex((h) => root.contains(h))
      : -1;
    fn();
    let sawRetrying = false;
    let frames = 0;
    const check = () => {
      const connected = !!root?.isConnected;
      if (isRetry) {
        if (retryingRef.current) sawRetrying = true;
        // In flight (or the retrying render has not landed yet): skip rescue and
        // defer — but only while this card is still mounted (retrying &&
        // mounted). Once disconnected, retryingRef is frozen at its last
        // value and deferring on it would strand focus on <body> for
        // seconds after a successful retry unmounted the card; rescue to
        // the successor heading immediately instead.
        const inFlight = retryingRef.current || (!sawRetrying && frames < 30);
        if (connected && inFlight) {
          frames += 1;
          requestAnimationFrame(check);
          return;
        }
      }
      if (document.activeElement !== document.body) return;
      if (connected && root) {
        // Retry settled with the card still here (it failed): land on its heading.
        root.querySelector<HTMLElement>('[data-load-error-title]')?.focus();
        return;
      }
      const headings = [...document.querySelectorAll<HTMLElement>(headingSel)];
      const target = headings[Math.max(0, Math.min(indexBefore < 0 ? 0 : indexBefore, headings.length - 1))];
      if (target) { target.focus(); return; }
      // The only card is gone (dismissed, or its retry succeeded): fall back
      // to the view heading / search box instead of stranding focus on <body>.
      const fallback = document.querySelector<HTMLElement>('h2[tabindex="-1"]')
        ?? document.querySelector<HTMLElement>('input[aria-label="Search library"], input[aria-label="Search Workshop library"]')
        ?? document.querySelector<HTMLElement>('main button:not(:disabled), .tray-shell button:not(:disabled)');
      fallback?.focus();
    };
    requestAnimationFrame(check);
  };
  const context = `${title}${monitorName ? ` on ${monitorName}` : ''}`;
  return (
    <div ref={rootRef} role="alert" className={className}>
      <div className="load-error-text">
        <div data-load-error-title tabIndex={-1}>{title} couldn’t be set as wallpaper.{monitorName ? ` (${monitorName})` : ''}</div>
        <details className="load-error-details">
          <summary>Show details for {context}</summary>
          <div>{message}</div>
        </details>
      </div>
      <div className="load-error-actions">
        <button type="button" className="button" disabled={retrying || actionsDisabled} aria-busy={retrying} aria-label={`Try again: ${context}`} onClick={act(onRetry, true)}>{retrying ? 'Trying…' : 'Try again'}</button>
        <button type="button" className="button" disabled={retrying || actionsDisabled} aria-label={`Dismiss: ${context}`} onClick={act(onDismiss)}>Dismiss</button>
      </div>
    </div>
  );
};
