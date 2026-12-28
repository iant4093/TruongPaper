import React from 'react';
import { MonitorOff, Pause, Play, SkipForward } from 'lucide-react';
import { useShallow } from 'zustand/react/shallow';
import { currentWallpaperForMonitor, useAppStore } from '../store/useAppStore';
import { toast } from '../store/feedback';
import { photoAlbumTitle, photoPreviewSrc, wallpaperPreviewSrc } from '../lib/paperFormat';
import type { WallpaperSource } from '../types/ipc';
import { LoadErrorCard } from './LoadErrorCard';
import { Thumb } from './Thumb';

/** Everything the bar shows, derived to primitives so unrelated store updates do not re-render it. */
function usePlaybackInfo() {
  return useAppStore(
    useShallow((s) => {
      const monitor = s.monitors.find((m) => m.monitorId === s.selectedMonitorId) ?? s.monitors[0];
      const { wallpaper, photo } = currentWallpaperForMonitor(monitor, s.wallpapers, s.photoStatus);
      const policy = monitor ? s.policyStateByMonitor[monitor.monitorId] : undefined;
      const autoPaused =
        s.systemPowerReasons.length > 0 || (!!monitor && !!policy && policy !== 'playing');
      return {
        monitorId: monitor?.monitorId,
        monitorName: monitor?.name,
        paused: monitor?.userPaused ?? false,
        autoPaused,
        failed:
          !!monitor &&
          s.wallpaperErrors[monitor.monitorId]?.wallpaperId === monitor.activeWallpaperId,
        kind: monitor?.activeSource.kind,
        waiting:
          (monitor?.activeSource.kind === 'photo_api' ||
            monitor?.activeSource.kind === 'playlist') &&
          !monitor.activeWallpaperId &&
          !photo,
        noAlbums: monitor?.activeSource.kind === 'photo_api' && s.photoStatus?.noAlbumsSelected,
        canRotate:
          monitor?.activeSource.kind === 'photo_api' || monitor?.activeSource.kind === 'playlist',
        playlistName:
          monitor?.activeSource.kind === 'playlist'
            ? s.playlists.find(
                (p) =>
                  monitor.activeSource.kind === 'playlist' &&
                  p.playlistId === monitor.activeSource.playlistId,
              )?.name
            : undefined,
        title:
          monitor?.activeSource.kind === 'none'
            ? 'No wallpaper'
            : (wallpaper?.title ??
              (photo
                ? photoAlbumTitle(photo, s.photoStatus?.albumTitles)
                : 'No wallpaper selected')),
        preview: wallpaperPreviewSrc(wallpaper) ?? photoPreviewSrc(photo),
      };
    }),
  );
}

const LoadErrors: React.FC = () => {
  const wallpaperErrors = useAppStore((s) => s.wallpaperErrors);
  const monitors = useAppStore((s) => s.monitors);
  const wallpapers = useAppStore((s) => s.wallpapers);
  const dismiss = useAppStore((s) => s.dismissWallpaperError);
  const apply = useAppStore((s) => s.applyMonitorSource);
  const approveApplication = useAppStore((s) => s.approveApplication);
  const retry = (monitorId: string, wallpaperId: string | null) => {
    const monitor = monitors.find((m) => m.monitorId === monitorId);
    // Retry the failed entry without switching away from its playlist.
    const source: WallpaperSource | undefined =
      monitor?.activeSource ?? (wallpaperId ? { kind: 'workshop', wallpaperId } : undefined);
    if (!source) return;
    // A playlist's program wallpaper that was refused asks here (a single wallpaper asks in apply).
    const allowed =
      wallpaperId && source.kind === 'playlist'
        ? approveApplication(wallpaperId)
        : Promise.resolve(true);
    allowed
      .then((ok) => (ok ? apply(monitorId, source, wallpaperId) : undefined))
      .catch((err) => toast.error(err, 'Could not set wallpaper'));
  };
  return (
    <>
      {Object.entries(wallpaperErrors).map(([monitorId, failure]) => (
        <LoadErrorCard
          key={monitorId}
          title={
            wallpapers.find((w) => w.wallpaperId === failure.wallpaperId)?.title ?? 'Wallpaper'
          }
          message={failure.message}
          monitorName={
            monitors.length > 1 ? monitors.find((m) => m.monitorId === monitorId)?.name : undefined
          }
          onRetry={() => retry(monitorId, failure.wallpaperId)}
          onDismiss={() => dismiss(monitorId)}
        />
      ))}
    </>
  );
};

export const PlaybackBar: React.FC = () => {
  const info = usePlaybackInfo();
  const setPlaybackPaused = useAppStore((s) => s.setPlaybackPaused);
  const playbackNext = useAppStore((s) => s.playbackNext);
  const applyMonitorSource = useAppStore((s) => s.applyMonitorSource);
  const none = info.kind === 'none';
  const state = none
    ? 'System wallpaper'
    : info.failed
      ? 'Load failed'
      : info.noAlbums
        ? 'Choose a saved album'
        : info.waiting
          ? 'Waiting for photos'
          : info.paused
            ? 'Paused'
            : info.autoPaused
              ? 'Auto-paused'
              : 'Playing';
  const removeWallpaper = () => {
    if (!info.monitorId) return;
    applyMonitorSource(info.monitorId, { kind: 'none' }).then(
      () => toast.success(`${info.monitorName ?? 'This display'} now shows the system wallpaper`),
      (err) => toast.error(err, 'Could not remove the wallpaper'),
    );
  };
  const nextLabel = info.kind === 'playlist' ? 'Next in playlist' : 'Next photo';
  return (
    <>
      <LoadErrors />
      <footer className="playback-bar">
        <div className="now-playing-image">
          <Thumb src={info.preview} alt={info.title} height={36} />
        </div>
        <div className="now-playing-copy">
          <div className="now-playing-title">{info.waiting ? 'System wallpaper' : info.title}</div>
          <div className="now-playing-meta">
            {state}
            {info.monitorName ? ` on ${info.monitorName}` : ''}
            {info.playlistName ? ` · Playlist: ${info.playlistName}` : ''}
          </div>
        </div>
        {!info.canRotate && (
          <span className="playback-hint" id="next-photo-hint">
            Next is for photos and playlists.
          </span>
        )}
        <button
          type="button"
          className="button playback-control"
          disabled={!info.monitorId || none}
          title="Stop TruongPaper on this display and show the system wallpaper"
          onClick={removeWallpaper}
        >
          <MonitorOff size={14} />
          No wallpaper
        </button>
        <button
          type="button"
          className="button playback-control"
          disabled={!info.monitorId || none}
          title={info.paused ? 'Resume playback on this display' : 'Pause playback on this display'}
          onClick={() =>
            setPlaybackPaused(!info.paused, info.monitorId).catch((err) =>
              toast.error(err, 'Could not change playback'),
            )
          }
        >
          {info.paused ? <Play size={14} /> : <Pause size={14} />}
          {info.paused ? 'Resume' : 'Pause'}
        </button>
        <button
          type="button"
          className="button playback-control"
          disabled={!info.canRotate || !info.monitorId || info.noAlbums}
          aria-describedby={info.canRotate ? undefined : 'next-photo-hint'}
          onClick={() => {
            if (info.monitorId)
              playbackNext(info.monitorId).catch((err) =>
                toast.error(err, 'Could not go to the next one'),
              );
          }}
        >
          {nextLabel}
          <SkipForward size={14} />
        </button>
      </footer>
    </>
  );
};
