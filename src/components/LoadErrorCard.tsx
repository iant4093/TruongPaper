import React, { useRef } from 'react';

/** A wallpaper that failed to load: a plain sentence first, the raw backend message behind "Show details". */
export const LoadErrorCard: React.FC<{
  title: string;
  message: string;
  monitorName?: string;
  className?: string;
  /** A retry is in flight: both actions stay inert until it settles. */
  retrying?: boolean;
  onRetry: () => void;
  onDismiss: () => void;
}> = ({ title, message, monitorName, className = 'load-error-card', retrying = false, onRetry, onDismiss }) => {
  const rootRef = useRef<HTMLDivElement>(null);
  // Either action can unmount this card (a successful retry, or a dismiss): focus must
  // not fall to <body>. After the action, if focus was lost with the card, move it to
  // the next error card's heading when there is one.
  const act = (fn: () => void) => () => {
    fn();
    requestAnimationFrame(() => {
      if (document.activeElement !== document.body) return;
      document.querySelector<HTMLElement>('.load-error-card [data-load-error-title], .tray-load-error [data-load-error-title]')?.focus();
    });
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
        <button type="button" className="button" disabled={retrying} aria-busy={retrying} aria-label={`Try again: ${context}`} onClick={act(onRetry)}>{retrying ? 'Trying…' : 'Try again'}</button>
        <button type="button" className="button" disabled={retrying} aria-label={`Dismiss: ${context}`} onClick={act(onDismiss)}>Dismiss</button>
      </div>
    </div>
  );
};
