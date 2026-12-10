import React, { useEffect, useRef, useSyncExternalStore } from 'react';
import { AudioLines, Check, Info, Star } from 'lucide-react';
import { Thumb } from './ui';

/**
 * Workshop-download retries in flight, keyed by workshop id — one shared
 * registry for every surface that renders a retry (the Library download
 * cards and the Workshop view's Downloads list), held as an external store
 * (immutable snapshots swapped on every write, subscribers notified) so a
 * view remounting mid-retry (tab switch) reflects the still-running retry
 * instead of snapshotting a local set at mount and stranding its
 * "Retrying…" mark (or re-enabling its button) after the retry settles.
 */
let retryingDownloadsSnapshot: ReadonlySet<string> = new Set();
const retryingDownloadsListeners = new Set<() => void>();
const notifyRetryingDownloads = () => { retryingDownloadsListeners.forEach((l) => l()); };
export const subscribeRetryingDownloads = (listener: () => void): (() => void) => {
  retryingDownloadsListeners.add(listener);
  return () => { retryingDownloadsListeners.delete(listener); };
};
export const getRetryingDownloadsSnapshot = (): ReadonlySet<string> => retryingDownloadsSnapshot;
export const useRetryingDownloads = (): ReadonlySet<string> =>
  useSyncExternalStore(subscribeRetryingDownloads, getRetryingDownloadsSnapshot, getRetryingDownloadsSnapshot);
export const isDownloadRetrying = (workshopId: string): boolean => retryingDownloadsSnapshot.has(workshopId);
export const markDownloadRetrying = (workshopId: string): void => {
  if (retryingDownloadsSnapshot.has(workshopId)) return;
  retryingDownloadsSnapshot = new Set(retryingDownloadsSnapshot).add(workshopId);
  notifyRetryingDownloads();
};
export const clearDownloadRetrying = (workshopId: string): void => {
  if (!retryingDownloadsSnapshot.has(workshopId)) return;
  const next = new Set(retryingDownloadsSnapshot);
  next.delete(workshopId);
  retryingDownloadsSnapshot = next;
  notifyRetryingDownloads();
};

export interface WallpaperCardProps {
  /** Passed back to every handler, so parents can use one stable callback for all cards. */
  id: string;
  title: string;
  preview: string | null | undefined;
  kind: string;
  /** Short badge on the thumbnail, e.g. "Windows only". */
  badge?: string;
  /** The wallpaper on screen for the chosen display. It is the highlighted tile. */
  active?: boolean;
  audioReactive?: boolean;
  canApply: boolean;
  applying?: boolean;
  /** Undefined hides the star (the Photography tile cannot be starred). */
  favorite?: boolean;
  tabIndex?: 0 | -1;
  onApply: (id: string) => void;
  onDetails?: (id: string) => void;
  onFavorite?: (id: string, next: boolean) => void;
}

const WallpaperCardBase: React.FC<WallpaperCardProps> = ({
  id, title, preview, kind, badge, active, audioReactive, canApply, applying, favorite, tabIndex = 0,
  onApply, onDetails, onFavorite,
}) => {
  const thumb = <Thumb src={preview} alt={title} height="auto" lazy />;
  const chips = <>
    {active && <span className="wallpaper-active"><Check size={11} />Current</span>}
    {badge && <span className="wallpaper-badge">{badge}</span>}
  </>;
  const tileRef = useRef<HTMLDivElement>(null);
  const applyRef = useRef<HTMLButtonElement>(null);
  const applyHadFocusRef = useRef(false);
  const wasApplyDisabledRef = useRef(false);
  // Disabling Apply (applying, or becoming the current wallpaper) drops focus
  // to <body>: when the action settles, give focus back to the tile instead of
  // stranding it — but only if focus was actually lost, never stealing it.
  useEffect(() => {
    const applyDisabled = !canApply || !!active || !!applying;
    const wasDisabled = wasApplyDisabledRef.current;
    wasApplyDisabledRef.current = applyDisabled;
    if (!applyHadFocusRef.current) return;
    const activeEl = document.activeElement;
    // Focus that is on a real control now (anything that is neither lost to
    // <body> nor still on this Apply button) ends recovery rights in EVERY
    // branch: a stale had-focus must not later reclaim focus the user has
    // deliberately put elsewhere just because it happens to hit <body> first.
    if (activeEl !== document.body && activeEl !== applyRef.current) {
      applyHadFocusRef.current = false;
      return;
    }
    if (wasDisabled && !applying && activeEl === document.body) {
      applyHadFocusRef.current = false;
      tileRef.current?.focus();
    }
  }, [canApply, active, applying]);
  return (
    <article className={`wallpaper-card${active ? ' is-current' : ''}`}>
      <div className="wallpaper-media">
        {/* Clicking a tile does nothing: the highlight always marks what is on screen. It stays
            focusable for arrow-key moves, and Enter/Space set it as the wallpaper. */}
        <div ref={tileRef} className="wallpaper-select" data-grid-select="" tabIndex={tabIndex} role="button"
          aria-disabled={!canApply || active || !!applying} aria-keyshortcuts="Enter Space"
          aria-label={`${title}${badge ? `, ${badge}` : ''}${active ? ', current wallpaper' : ''}`}
          onKeyDown={(event) => {
            const isSpace = event.key === ' ';
            const isEnter = event.key === 'Enter';
            if (!isSpace && !isEnter) return;
            // Space on the tile never scrolls the page, even while disabled
            // (a disabled tile's Space is then simply a no-op).
            if (isSpace) event.preventDefault();
            // Modified activations (Ctrl/Cmd/Alt+Enter/Space) are the user's
            // other commands, not this tile's apply.
            if (event.ctrlKey || event.metaKey || event.altKey) return;
            if (canApply && !active && !applying) onApply(id);
          }}>
          {thumb}{chips}
        </div>
        {favorite !== undefined && onFavorite && (
          <button type="button" className={`wallpaper-star${favorite ? ' is-on' : ''}`} aria-pressed={favorite}
            aria-label={favorite ? `Remove ${title} from favorites` : `Add ${title} to favorites`}
            onClick={() => onFavorite(id, !favorite)}>
            <Star size={14} fill={favorite ? 'currentColor' : 'none'} />
          </button>
        )}
      </div>
      <div className="wallpaper-info">
        <div className="wallpaper-title" title={title}>{title}</div>
        <div className="wallpaper-meta">{kind}{audioReactive && <AudioLines size={12} aria-label="Reacts to sound" />}</div>
        <div className="wallpaper-actions">
          <button ref={applyRef} type="button" className="button wallpaper-apply" disabled={!canApply || active || applying}
            aria-label={`${active ? 'Currently using' : applying ? 'Applying' : 'Set as wallpaper:'} ${title}`}
            onFocus={() => { applyHadFocusRef.current = true; }}
            onBlur={(event) => {
              // Moving focus to a real control outside this card ends recovery
              // rights; losing it to <body> (our own disable) keeps them.
              const next = event.relatedTarget as Node | null;
              if (next && !event.currentTarget.closest('.wallpaper-card')?.contains(next)) applyHadFocusRef.current = false;
            }}
            onClick={() => onApply(id)}>
            {active ? <><Check size={13} />Current</> : applying ? 'Applying…' : 'Set as wallpaper'}
          </button>
          {onDetails && (
            <button type="button" className="icon-button wallpaper-details-button" aria-label={`Details for ${title}`}
              title="Details" onClick={() => onDetails(id)}>
              <Info size={15} />
            </button>
          )}
        </div>
      </div>
    </article>
  );
};

/** Memoized: with stable callbacks a store update only re-renders the cards whose data changed. */
export const WallpaperCard = React.memo(WallpaperCardBase);

export interface DownloadCardProps {
  workshopId: string;
  title: string;
  preview: string | null | undefined;
  /** 0..100 */
  percent: number;
  failed?: boolean;
  error?: string | null;
  cancelling?: boolean;
  /** A retry is already running: its button is inert until it settles. */
  retrying?: boolean;
  tabIndex?: 0 | -1;
  onCancel: (workshopId: string) => void;
  onRetry: (workshopId: string) => void;
  onDismiss: (workshopId: string) => void;
}

/** A Workshop download in the library grid: grayed out, with a progress bar until it is installed. */
const DownloadCardBase: React.FC<DownloadCardProps> = ({
  workshopId, title, preview, percent, failed, error, cancelling, retrying, tabIndex = 0, onCancel, onRetry, onDismiss,
}) => {
  const pct = Math.max(0, Math.min(100, Math.round(percent)));
  return (
    <article className={`wallpaper-card is-downloading${failed ? ' is-failed' : ''}`} aria-busy={!failed}>
      <div className="wallpaper-media">
        {/* Focusable for arrow-key moves through the grid; there is nothing to apply yet. */}
        <div className="wallpaper-select" data-grid-select="" tabIndex={tabIndex} role="img"
          aria-label={failed ? `${title}, download failed` : `${title}, downloading ${pct}%`}>
          <Thumb src={preview} alt="" height="auto" lazy />
        </div>
        <div className="wallpaper-progress" aria-hidden={failed ? 'true' : undefined}>
          <span className="wallpaper-progress-label">{failed ? 'Download failed' : `Downloading ${pct}%`}</span>
          {!failed && (
            <div className="progress" role="progressbar" aria-label={`Downloading ${title}`}
              aria-valuemin={0} aria-valuemax={100} aria-valuenow={pct}>
              <div style={{ width: `${pct}%` }} />
            </div>
          )}
        </div>
      </div>
      <div className="wallpaper-info">
        <div className="wallpaper-title" title={title}>{title}</div>
        <div className="wallpaper-meta" title={failed ? error ?? undefined : undefined}>
          {failed ? (error || 'Download failed') : 'Workshop download'}
        </div>
        <div className="wallpaper-actions">
          {failed ? (
            <>
              <button type="button" className="button wallpaper-apply" disabled={retrying} aria-busy={retrying} onClick={() => onRetry(workshopId)}>{retrying ? 'Retrying…' : 'Retry'}</button>
              <button type="button" className="button" disabled={retrying} aria-busy={retrying} onClick={() => onDismiss(workshopId)}>Dismiss</button>
            </>
          ) : (
            <button type="button" className="button wallpaper-apply" disabled={cancelling}
              aria-label={`Cancel download: ${title}`} onClick={() => onCancel(workshopId)}>
              {cancelling ? 'Cancelling…' : 'Cancel download'}
            </button>
          )}
        </div>
      </div>
    </article>
  );
};

export const DownloadCard = React.memo(DownloadCardBase);
