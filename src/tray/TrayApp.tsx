import { Dropdown } from '../components/Dropdown';
// src/tray/TrayApp.tsx
import React, { useEffect, useRef, useState } from 'react';
import { WebviewWindow, getCurrentWebviewWindow } from '@tauri-apps/api/webviewWindow';
import { open } from '@tauri-apps/plugin-shell';
import { Thumb } from '../components/ui';
import { OFFLINE_NOTICE, formatBytes, photoAlbumTitle, photoPreviewSrc, safeAlbumUrl, WALLPAPER_TYPE_LABEL, wallpaperPreviewSrc } from '../lib/format';
import { currentWallpaperForMonitor, useAppStore } from '../store/useAppStore';
import type { WallpaperSource } from '../types/ipc';
import { LoadErrorCard } from '../components/LoadErrorCard';
import { FeedbackHost } from '../components/Feedback';
import { CancelledError } from '../store/feedback';

export const TrayApp: React.FC = () => {
  const initAppListeners = useAppStore((s) => s.initAppListeners);
  const photoStatus = useAppStore((s) => s.photoStatus);
  const monitors = useAppStore((s) => s.monitors);
  const wallpapers = useAppStore((s) => s.wallpapers);
  const selectedMonitorId = useAppStore((s) => s.selectedMonitorId);
  const playbackNext = useAppStore((s) => s.playbackNext);
  const applyMonitorSource = useAppStore((s) => s.applyMonitorSource);
  const setPhotoFavorite = useAppStore((s) => s.setPhotoFavorite);
  const blacklistAndSkipPhoto = useAppStore((s) => s.blacklistAndSkipPhoto);
  const setPlaybackPaused = useAppStore((s) => s.setPlaybackPaused);
  const retryPhotoNow = useAppStore((s) => s.retryPhotoNow);
  const selectMonitor = useAppStore((s) => s.selectMonitor);
  const wallpaperErrors = useAppStore((s) => s.wallpaperErrors);
  const dismissWallpaperError = useAppStore((s) => s.dismissWallpaperError);
  const refreshLive = useAppStore((s) => s.refreshLive);
  const nextRef = useRef<HTMLButtonElement>(null);
  // Per-monitor in-flight marks: switching displays mid-action must not show
  // (or clear) another display's busy state.
  const [switchingMonitorId, setSwitchingMonitorId] = useState<string | null>(null);
  const [pausingMonitorIds, setPausingMonitorIds] = useState<ReadonlySet<string>>(new Set());
  const [actionError, setActionError] = useState<string | null>(null);
  // Focus-refresh sequence: a refresh started on focus may only clear/set the
  // action error while it is still the latest word — a newer action (or a
  // newer focus) supersedes it.
  const refreshSeqRef = useRef(0);
  const run = (action: () => Promise<unknown>) => {
    const seq = ++refreshSeqRef.current;
    setActionError(null);
    action().catch((error) => {
      // A parked untrusted-Application prompt (rendered below) owns that outcome;
      // showing "CancelledError" here would be noise next to the dialog.
      // Seq-guarded: a stale action settling after a newer one spoke must not
      // overwrite the current error state.
      if (seq === refreshSeqRef.current && !(error instanceof CancelledError)) setActionError(String(error));
    });
  };

  useEffect(() => {
    let cancelled = false;
    let cleanup: (() => void) | undefined;
    const seq = ++refreshSeqRef.current;
    void initAppListeners({ light: true })
      .then((fn) => {
        if (cancelled) fn();
        else cleanup = fn;
      })
      .catch((error) => {
        if (!cancelled && seq === refreshSeqRef.current) setActionError(`Could not load TruongPaper status: ${String(error)}`);
      });
    return () => {
      cancelled = true;
      cleanup?.();
    };
  }, [initAppListeners]);

  // The popover keeps its own store, so reload edits made in Studio each time it opens.
  useEffect(() => {
    let unlisten: (() => void) | undefined;
    let cancelled = false;
    void getCurrentWebviewWindow()
      .onFocusChanged(({ payload: focused }) => {
        if (focused) {
          // Only what changes while the popover is closed; library and settings arrive by event.
          // Seq-guarded: a stale refresh must not clear a newer action's error
          // (or overwrite it with its own) when it finally settles.
          const seq = ++refreshSeqRef.current;
          refreshLive()
            .then(() => { if (seq === refreshSeqRef.current) setActionError(null); })
            .catch((error) => { if (seq === refreshSeqRef.current) setActionError(String(error)); });
          // Never move focus behind a pending trust prompt: it owns focus while open.
          // The store slot alone isn't enough — the wrapper-held prompt stays mounted
          // (with its backdrop) while a confirm is in flight after the slot cleared.
          const promptOpen = !!useAppStore.getState().pendingUntrustedApplication
            || !!document.querySelector('.tray-shell .modal-backdrop');
          if (!promptOpen) nextRef.current?.focus();
        }
      })
      .then((fn) => {
        if (cancelled) fn();
        else unlisten = fn;
      })
      .catch(() => {});
    return () => {
      cancelled = true;
      unlisten?.();
    };
  }, [refreshLive]);

  // Escape closes the popover.
  useEffect(() => {
    const onKey = (event: KeyboardEvent) => {
      if (event.key === 'Escape') void getCurrentWebviewWindow().hide().catch(() => {});
    };
    document.addEventListener('keydown', onKey);
    return () => document.removeEventListener('keydown', onKey);
  }, []);

  const activeMonitor = monitors.find((monitor) => monitor.monitorId === selectedMonitorId) ?? monitors[0];
  const activeMonitorId = activeMonitor?.monitorId;
  const isPaused = activeMonitor?.userPaused ?? false;
  const { wallpaper: currentWallpaper, photo: currentPhoto } =
    currentWallpaperForMonitor(activeMonitor, wallpapers, photoStatus);
  const isPlaylist = activeMonitor?.activeSource.kind === 'playlist';
  const canRotate = isPlaylist || activeMonitor?.activeSource.kind === 'photo_api';
  const albumTitles = useAppStore((s) => s.photoStatus?.albumTitles);
  const currentTitle = currentWallpaper?.title ?? (currentPhoto ? photoAlbumTitle(currentPhoto, albumTitles) : 'No wallpaper selected');
  const currentPreview = wallpaperPreviewSrc(currentWallpaper) || photoPreviewSrc(currentPhoto);
  const currentDetails = currentWallpaper
    ? `${WALLPAPER_TYPE_LABEL[currentWallpaper.type]} · ${formatBytes(currentWallpaper.bytes)}`
    : currentPhoto?.width && currentPhoto?.height
      ? `${currentPhoto.width} × ${currentPhoto.height} · ${formatBytes(currentPhoto.bytes)}`
      : null;

  const loadFailure = activeMonitorId ? wallpaperErrors[activeMonitorId] : undefined;
  const failedTitle = loadFailure
    ? wallpapers.find((w) => w.wallpaperId === loadFailure.wallpaperId)?.title ?? 'Wallpaper'
    : '';
  // Scoped per monitor (a set, not a single id): two displays' retries can
  // overlap after a mid-retry switch, and neither may clear or inherit the
  // other's "Trying…" mark.
  const [retryingMonitorIds, setRetryingMonitorIds] = useState<ReadonlySet<string>>(new Set());
  const retryingLoad = !!activeMonitorId && retryingMonitorIds.has(activeMonitorId);
  const retryLoad = () => {
    if (!activeMonitor || !loadFailure || retryingLoad) return;
    // The display's own source (a playlist stays a playlist), not only the item that failed.
    const source: WallpaperSource = activeMonitor.activeSource;
    const monitorId = activeMonitor.monitorId;
    // Keep the card until the retry settles so a failure doesn't lose it (and its error).
    const failureAtStart = loadFailure;
    const seq = ++refreshSeqRef.current;
    setRetryingMonitorIds((set) => new Set(set).add(monitorId));
    setActionError(null);
    applyMonitorSource(monitorId, source)
      // Dismiss only the error instance captured at retry start: a fresh error
      // landing during the retry must survive this settle.
      .then(() => { if (useAppStore.getState().wallpaperErrors[monitorId] === failureAtStart) dismissWallpaperError(monitorId); })
      .catch((error) => {
        if (seq === refreshSeqRef.current && !(error instanceof CancelledError)) setActionError(String(error));
      })
      .finally(() => setRetryingMonitorIds((set) => { const next = new Set(set); next.delete(monitorId); return next; }));
  };
  const switchDisplay = (monitorId: string) => {
    // The previous display's error/retry state must not follow the switch.
    refreshSeqRef.current += 1;
    setActionError(null);
    selectMonitor(monitorId);
  };

  const switching = switchingMonitorId !== null && switchingMonitorId === activeMonitorId;
  const showPhotos = async () => {
    if (!activeMonitorId || switching) return;
    const monitorId = activeMonitorId;
    const seq = ++refreshSeqRef.current;
    setSwitchingMonitorId(monitorId);
    setActionError(null);
    try {
      if (canRotate) await playbackNext(monitorId);
      else await applyMonitorSource(monitorId, { kind: 'photo_api' });
    } catch (error) {
      if (seq === refreshSeqRef.current) setActionError(String(error));
    } finally {
      setSwitchingMonitorId((cur) => (cur === monitorId ? null : cur));
    }
  };
  const pausing = !!activeMonitorId && pausingMonitorIds.has(activeMonitorId);
  const togglePause = async () => {
    if (!activeMonitorId || pausing) return;
    const monitorId = activeMonitorId;
    const pausedAtStart = isPaused;
    const seq = ++refreshSeqRef.current;
    setActionError(null);
    setPausingMonitorIds((set) => new Set(set).add(monitorId));
    try { await setPlaybackPaused(!pausedAtStart, monitorId); }
    catch (error) { if (seq === refreshSeqRef.current) setActionError(String(error)); }
    finally { setPausingMonitorIds((set) => { const next = new Set(set); next.delete(monitorId); return next; }); }
  };

  return (
    <div className="app-window-frame tray-shell" style={{ width: 360, height: 480, padding: 14, display: 'flex', flexDirection: 'column', gap: 10 }}>

      <div style={{ position: 'relative', zIndex: 1, display: 'flex', justifyContent: 'space-between', alignItems: 'center' }}>
        <strong style={{ fontSize: 15, letterSpacing: '-0.01em' }}>TruongPaper</strong>
        <div style={{ display: 'flex', gap: 6 }}>
          <button
            type="button"
            className="button"
            style={{ padding: '5px 12px', fontSize: 12 }}
            onClick={async () => {
              // Bring the main studio window forward, then dismiss this popover.
              const seq = ++refreshSeqRef.current;
              try {
                const studio = await WebviewWindow.getByLabel('main');
                if (studio) {
                  await studio.unminimize().catch(() => {});
                  await studio.show();
                  await studio.setFocus();
                }
                await getCurrentWebviewWindow().hide();
              } catch (error) { if (seq === refreshSeqRef.current) setActionError(String(error)); }
            }}
          >
            Studio
          </button>
        </div>
      </div>

      {monitors.length > 1 && (
        <Dropdown label="Display" className="tray-display" value={activeMonitorId ?? ''}
          options={monitors.map((m) => [m.monitorId, m.name] as const)} onChange={switchDisplay} />
      )}

      <div className="card tray-wallpaper-card">
        <div className="tray-wallpaper-content">
          <div className="tray-wallpaper-title" title={currentTitle}>
            {currentTitle}
          </div>
          {currentDetails && <div className="tray-wallpaper-meta">{currentDetails}</div>}
          {currentPreview && (
            <div className="tray-wallpaper-preview">
              <Thumb src={currentPreview} alt="" height={160} contain />
            </div>
          )}
        </div>

        <div className="tray-actions">
          <div style={{ display: 'flex', gap: 8 }}>
            <button
              type="button"
              className="button"
              style={{ flex: 1 }}
              disabled={!activeMonitorId || pausing}
              aria-busy={pausing}
              onClick={() => void togglePause()}
            >
              {pausing ? 'Working…' : isPaused ? 'Resume this display' : 'Pause this display'}
            </button>
            <button
              type="button"
              ref={nextRef}
              className="button button-primary"
              style={{ flex: 1 }}
              disabled={!activeMonitorId || switching}
              onClick={() => void showPhotos()}
            >
              {switching ? 'Loading…' : isPlaylist ? 'Next in playlist' : canRotate ? 'Next photo' : 'Use photos'}
            </button>
          </div>

          {currentPhoto && (
            <div style={{ display: 'flex', gap: 6 }}>
              <button
                type="button"
                className="button"
                style={{ flex: 1 }}
                onClick={() => run(() => setPhotoFavorite(currentPhoto.id, !currentPhoto.isFavorite))}
              >
                {currentPhoto.isFavorite ? '★ Favorited' : '☆ Favorite'}
              </button>
              <button
                type="button"
                className="button"
                style={{ flex: 1 }}
                onClick={() => run(() => blacklistAndSkipPhoto(currentPhoto.id))}
              >
                Hide
              </button>
              <button
                type="button"
                className="button"
                style={{ flex: 1 }}
                onClick={() => run(() => open(safeAlbumUrl(currentPhoto)))}
              >
                Open album
              </button>
            </div>
          )}
          {loadFailure && activeMonitorId && (
            <LoadErrorCard className="tray-load-error" title={failedTitle} message={loadFailure.message}
              monitorName={monitors.length > 1 ? activeMonitor?.name : undefined}
              retrying={retryingLoad}
              onRetry={retryLoad} onDismiss={() => dismissWallpaperError(activeMonitorId)} />
          )}
          {actionError && <div className="tray-wallpaper-error" role="alert" title={actionError}>{actionError}</div>}
        </div>
      </div>

      {photoStatus && (
        <div className="tray-cache-status">
          {formatBytes(photoStatus.cachedBytes)} cached
          {photoStatus.offline && (
            <div className="tray-offline" role="status">
              {OFFLINE_NOTICE}{' '}
              <button type="button" className="button button-quiet" onClick={() => run(retryPhotoNow)}>Retry now</button>
            </div>
          )}
        </div>
      )}

      {/* FeedbackHost (floating toasts off — the tray has no room for them) mounts the
          generic confirm dialog and the untrusted-Application prompt: a tray-initiated
          apply of an untrusted Application parks in the store, and without this prompt
          surface it would silently do nothing.
          Residual risk, no credible frontend mitigation: the pending apply lives only in
          this webview's in-memory store. If the tray webview is destroyed while a prompt
          is showing (idle-close timeout in the backend/tray host), the pending apply is
          lost with it — the backend keeps no durable pending state to re-surface on the
          next mount. Extending that timeout is a tray-host (Rust) change, not done here. */}
      <FeedbackHost floatingToasts={false} />
    </div>
  );
};
