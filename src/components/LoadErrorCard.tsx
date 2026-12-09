import React, { useRef } from 'react';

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
  // Either action can unmount this card (a successful retry, or a dismiss): focus must
  // not fall to <body>. Rescue runs once the action has settled — for a retry that
  // means waiting out the in-flight retry (its button is disabled, so focus is
  // already on <body>) instead of firing mid-flight. When this card is gone, focus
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
      if (isRetry && connected) {
        if (retryingRef.current) sawRetrying = true;
        // Still in flight (or the retrying render has not landed yet): defer.
        if (retryingRef.current || (!sawRetrying && frames < 30)) {
          frames += 1;
          requestAnimationFrame(check);
          return;
        }
      }
      if (document.activeElement !== document.body) return;
      if (connected && root) {
        // Retry settled with the card still here (it failed): back to its own button.
        root.querySelector<HTMLButtonElement>('button:not(:disabled)')?.focus();
        return;
      }
      const headings = [...document.querySelectorAll<HTMLElement>(headingSel)];
      const target = headings[Math.max(0, Math.min(indexBefore < 0 ? 0 : indexBefore, headings.length - 1))];
      target?.focus();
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
