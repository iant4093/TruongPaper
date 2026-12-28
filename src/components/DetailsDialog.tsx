import React, { useEffect, useRef, useState } from 'react';
import { invoke } from '@tauri-apps/api/core';
import { Check, Star, Trash2, X, PenTool, ListChecks } from 'lucide-react';
import { useShallow } from 'zustand/react/shallow';
import { useModalFocus } from '../lib/useModalFocus';
import { PresetBar } from './PresetBar';
import { PropertyInspector } from './PropertyInspector';
import { SceneReport } from './SceneReport';
import { Thumb } from './Thumb';
import { currentWallpaperForMonitor, useAppStore } from '../store/useAppStore';
import { confirmAction, toast } from '../store/feedback';
import {
  wallpaperTypeLabel,
  formatBytes,
  photoPreviewSrc,
  playlistPreviewSrc,
  plural,
  wallpaperPreviewSrc,
} from '../lib/paperFormat';
import { PhotoSourceSettings, PlaylistDetails } from './SourceDetails';
import type { WallpaperSource } from '../types/ipc';
import type { StudioTab } from '../App';

export const DetailsDialog: React.FC<{
  onClose: () => void;
  onNavigate: (tab: StudioTab) => void;
  onCreator?: (id: string) => void;
}> = ({ onClose, onNavigate, onCreator }) => {
  const dialogRef = useRef<HTMLDivElement>(null);
  const photoSource = useAppStore((s) => s.selectedPhotoSource);
  const selected = useAppStore((s) =>
    s.wallpapers.find((w) => w.wallpaperId === s.selectedWallpaperId),
  );
  const playlist = useAppStore((s) =>
    s.playlists.find((p) => p.playlistId === s.selectedPlaylistId),
  );
  const hasSelection = Boolean(photoSource || selected || playlist);
  useModalFocus(hasSelection, dialogRef, onClose);
  useEffect(() => {
    if (!hasSelection) onClose();
  }, [hasSelection, onClose]);
  const monitor = useAppStore(
    useShallow((s) => {
      const m = s.monitors.find((x) => x.monitorId === s.selectedMonitorId) ?? s.monitors[0];
      return {
        id: m?.monitorId,
        sourceKind: m?.activeSource.kind,
        sourceWallpaperId:
          m?.activeSource.kind === 'workshop' ? m.activeSource.wallpaperId : undefined,
        sourcePlaylistId:
          m?.activeSource.kind === 'playlist' ? m.activeSource.playlistId : undefined,
      };
    }),
  );
  const preview = useAppStore((s) => {
    if (selected) return wallpaperPreviewSrc(selected);
    const m = s.monitors.find((x) => x.monitorId === s.selectedMonitorId) ?? s.monitors[0];
    const { photo } = currentWallpaperForMonitor(m, s.wallpapers, s.photoStatus);
    const fallback = photoPreviewSrc(photo ?? s.photoStatus?.unusedQueue[0]);
    return playlist ? playlistPreviewSrc(playlist, s.wallpapers, fallback) : fallback;
  });
  const diagnostics = useAppStore((s) =>
    selected ? s.diagnosticsByWallpaper[selected.wallpaperId] : undefined,
  );
  const applyMonitorSource = useAppStore((s) => s.applyMonitorSource);
  const deleteWallpaper = useAppStore((s) => s.deleteWallpaper);
  const setWallpaperFavorite = useAppStore((s) => s.setWallpaperFavorite);
  const recoverFromWriteError = useAppStore((s) => s.recoverFromWriteError);
  const setLocalWallpaperProperty = useAppStore((s) => s.setLocalWallpaperProperty);
  const setLocalWallpaperAdjustments = useAppStore((s) => s.setLocalWallpaperAdjustments);
  const [applying, setApplying] = useState(false);
  const removing = useAppStore(
    (s) => !!selected && s.removingWallpaperIds.includes(selected.wallpaperId),
  );
  const unsupported = selected && wallpaperTypeLabel(selected.type) === 'Unsupported';
  const soundNote = useMacSoundCaptureMissing(
    Boolean(
      selected?.audioReactive &&
      monitor.sourceKind === 'workshop' &&
      monitor.sourceWallpaperId === selected.wallpaperId,
    ),
  );

  if (!photoSource && !selected && !playlist) return null;
  const title = photoSource ? 'Ian Truong Photography' : playlist ? playlist.name : selected!.title;
  const source: WallpaperSource = photoSource
    ? { kind: 'photo_api' }
    : playlist
      ? { kind: 'playlist', playlistId: playlist.playlistId }
      : { kind: 'workshop', wallpaperId: selected!.wallpaperId };
  const current = photoSource
    ? monitor.sourceKind === 'photo_api'
    : playlist
      ? monitor.sourcePlaylistId === playlist.playlistId
      : monitor.sourceKind === 'workshop' && monitor.sourceWallpaperId === selected!.wallpaperId;

  const apply = async () => {
    if (!monitor.id || current || applying) return;
    setApplying(true);
    try {
      await applyMonitorSource(monitor.id, source);
      toast.success(`Now showing ${title}`);
    } catch (err) {
      toast.error(err, `Could not set ${title}`);
    } finally {
      setApplying(false);
    }
  };
  const remove = async () => {
    if (!selected) return;
    const ok = await confirmAction(
      `Remove “${selected.title}” from your library?`,
      'Remove',
      'This deletes its files from this computer.',
    );
    if (!ok) return;
    try {
      await deleteWallpaper(selected.wallpaperId);
      toast.success(`Removed ${selected.title}`);
    } catch (err) {
      toast.error(err, 'Could not remove');
    }
  };

  return (
    <div
      className="modal-backdrop inspector-backdrop"
      onClick={(event) => {
        if (event.target === event.currentTarget) onClose();
      }}
    >
      <div
        className="panel inspector-dialog"
        role="dialog"
        aria-modal="true"
        aria-label="Wallpaper details"
        ref={dialogRef}
        onKeyDown={(event) => {
          // Keep the Library's search shortcuts from moving focus behind the dialog.
          if (
            event.key === '/' ||
            ((event.ctrlKey || event.metaKey) && event.key.toLowerCase() === 'f')
          )
            event.stopPropagation();
        }}
      >
        <div className="inspector-heading">
          <span>Wallpaper details</span>
          <button
            type="button"
            className="icon-button"
            aria-label="Close wallpaper details"
            onClick={onClose}
          >
            <X size={16} />
          </button>
        </div>
        <div className="inspector-body">
          <div className="inspector-selection">
            {(preview || selected) && (
              <Thumb
                src={preview}
                alt={photoSource ? 'Current photo' : title}
                height={150}
                contain={photoSource}
              />
            )}
            <h3>{title}</h3>
            {playlist && (
              <div className="inspector-facts">
                Playlist · {plural(playlist.items.length, 'item')}
              </div>
            )}
            {selected && (
              <div className="inspector-facts">
                {wallpaperTypeLabel(selected.type)} · {formatBytes(selected.bytes)}
                {selected.windowsOnly ? ' · Windows only' : ''}
              </div>
            )}
            <div className="inspector-buttons">
              {removing ? (
                <span role="status">Removing wallpaper…</span>
              ) : unsupported ? (
                <span role="note">This project type cannot play in TruongPaper.</span>
              ) : current ? (
                <span className="inspector-current">
                  <Check size={14} /> Current on this display
                </span>
              ) : selected?.windowsOnly ? (
                <button type="button" className="button button-primary" disabled>
                  Windows only
                </button>
              ) : (
                <button
                  type="button"
                  className="button button-primary"
                  disabled={!monitor.id || applying}
                  onClick={() => void apply()}
                >
                  {applying ? 'Applying…' : 'Set as wallpaper'}
                </button>
              )}
              {selected && !unsupported && !removing && onCreator && (
                <button
                  type="button"
                  className="button"
                  onClick={() => onCreator(selected.wallpaperId)}
                >
                  {selected.projectJson.truongpaper ||
                  selected.type === 'scene' ||
                  selected.type === 'video' ? (
                    <>
                      <PenTool size={14} /> Open in Creator
                    </>
                  ) : (
                    <>
                      <ListChecks size={14} /> Compatibility report
                    </>
                  )}
                </button>
              )}
              {selected && !unsupported && !removing && (
                <button
                  type="button"
                  className="button"
                  aria-pressed={!!selected.isFavorite}
                  onClick={() =>
                    setWallpaperFavorite(selected.wallpaperId, !selected.isFavorite).catch((e) =>
                      toast.error(e, 'Could not update favorites'),
                    )
                  }
                >
                  <Star size={14} fill={selected.isFavorite ? 'currentColor' : 'none'} />
                  {selected.isFavorite ? 'Favorited' : 'Add to favorites'}
                </button>
              )}
            </div>
            {soundNote && (
              <div className="inspector-facts" role="note">
                Sound reaction on Mac needs a loopback device such as BlackHole.
              </div>
            )}
            {selected && !removing && (
              <div className="inspector-danger">
                <button
                  type="button"
                  className="button button-danger-quiet"
                  onClick={() => void remove()}
                >
                  <Trash2 size={14} /> Remove from library…
                </button>
              </div>
            )}
          </div>
          <div className="inspector-settings">
            {photoSource ? (
              <div className="photo-source-inspector">
                <PhotoSourceSettings onMore={() => onNavigate('photos')} />
              </div>
            ) : playlist ? (
              <PlaylistDetails
                playlist={playlist}
                onClose={onClose}
                onMore={() => onNavigate('playlists')}
              />
            ) : (
              selected &&
              !unsupported &&
              !removing && (
                <>
                  <SceneReport messages={diagnostics} />
                  <PresetBar
                    key={`presets:${selected.wallpaperId}`}
                    wallpaperId={selected.wallpaperId}
                  />
                  <PropertyInspector
                    key={`properties:${selected.wallpaperId}`}
                    wallpaperId={selected.wallpaperId}
                    project={selected.projectJson}
                    values={selected.userProperties}
                    adjustments={selected.adjustments}
                    onWriteError={(error) => void recoverFromWriteError(error)}
                    onPropertyChange={(k, v) =>
                      setLocalWallpaperProperty(selected.wallpaperId, k, v)
                    }
                    onAdjustmentChange={(next) =>
                      setLocalWallpaperAdjustments(selected.wallpaperId, next)
                    }
                  />
                </>
              )
            )}
          </div>
        </div>
      </div>
    </div>
  );
};

const isMac = /Mac/.test(navigator.platform);

/** True while `playing` (an audio-reactive wallpaper on screen) on a Mac that captures no sound. */
function useMacSoundCaptureMissing(playing: boolean): boolean {
  const [missing, setMissing] = useState(false);
  useEffect(() => {
    setMissing(false);
    if (!isMac || !playing) return;
    let cancelled = false;
    const check = () => {
      invoke<boolean | null>('audio_capture_status')
        .then((capturing) => {
          if (!cancelled) setMissing(capturing === false);
        })
        .catch(() => {});
    };
    check();
    const timer = window.setInterval(check, 5000);
    return () => {
      cancelled = true;
      window.clearInterval(timer);
    };
  }, [playing]);
  return missing;
}
