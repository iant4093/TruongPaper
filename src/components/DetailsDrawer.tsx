import React, { useEffect, useRef, useState } from 'react';
import { Check, Star, Trash2, X } from 'lucide-react';
import { useShallow } from 'zustand/react/shallow';
import { PresetBar } from './PresetBar';
import { PropertyInspector } from './PropertyInspector';
import { SceneReport } from './SceneReport';
import { Thumb } from './ui';
import { currentWallpaperForMonitor, useAppStore } from '../store/useAppStore';
import { confirmAction, toast } from '../store/feedback';
import { WALLPAPER_TYPE_LABEL, formatBytes, photoPreviewSrc, plural, wallpaperPreviewSrc } from '../lib/format';
import { PhotoSourceSettings, PlaylistDetails } from './SourceDetails';
import { ensureApplicationTrusted } from './applicationTrust';
import { beginWallpaperFavorite, endWallpaperFavorite, useWallpaperFavoritePending } from './WallpaperCard';
import type { WallpaperSource } from '../types/ipc';
import type { StudioTab } from '../App';

/** The details drawer content for the selected wallpaper or the Photography source. */
export const DetailsDrawer: React.FC<{
  closeRef: React.RefObject<HTMLButtonElement | null>;
  onClose: () => void;
  onNavigate: (tab: StudioTab) => void;
  /** False while the drawer is closed (inert but still mounted): document-level
   *  captures inside (usershortcut key capture) must disarm while closed. */
  active?: boolean;
}> = ({ closeRef, onClose, onNavigate, active = true }) => {
  const photoSource = useAppStore((s) => s.selectedPhotoSource);
  const selected = useAppStore((s) => s.wallpapers.find((w) => w.wallpaperId === s.selectedWallpaperId));
  const playlist = useAppStore((s) => s.playlists.find((p) => p.playlistId === s.selectedPlaylistId));
  const monitor = useAppStore(useShallow((s) => {
    const m = s.monitors.find((x) => x.monitorId === s.selectedMonitorId) ?? s.monitors[0];
    return {
      id: m?.monitorId, sourceKind: m?.activeSource.kind,
      sourceWallpaperId: m?.activeSource.kind === 'workshop' ? m.activeSource.wallpaperId : undefined,
      sourcePlaylistId: m?.activeSource.kind === 'playlist' ? m.activeSource.playlistId : undefined,
    };
  }));
  const photoPreview = useAppStore((s) => {
    const m = s.monitors.find((x) => x.monitorId === s.selectedMonitorId) ?? s.monitors[0];
    const { photo } = currentWallpaperForMonitor(m, s.wallpapers, s.photoStatus);
    return photoPreviewSrc(photo ?? s.photoStatus?.unusedQueue[0]);
  });
  const diagnostics = useAppStore((s) => (selected ? s.diagnosticsByWallpaper[selected.wallpaperId] : undefined));
  const applyMonitorSource = useAppStore((s) => s.applyMonitorSource);
  const deleteWallpaper = useAppStore((s) => s.deleteWallpaper);
  const setWallpaperFavorite = useAppStore((s) => s.setWallpaperFavorite);
  const recoverFromWriteError = useAppStore((s) => s.recoverFromWriteError);
  const setLocalWallpaperProperty = useAppStore((s) => s.setLocalWallpaperProperty);
  const setLocalWallpaperAdjustments = useAppStore((s) => s.setLocalWallpaperAdjustments);
  const [applying, setApplying] = useState(false);
  const [removing, setRemoving] = useState(false);
  const removingRef = useRef(false);
  // Set-as-wallpaper focus recovery: applying disables (then, on success,
  // unmounts, swapping in the "Current" span) the focused button, dropping
  // focus to <body>. When the flight settles, hand focus to the same button
  // (failure), the favorite button, or the drawer close button (success swap).
  const applyBtnRef = useRef<HTMLButtonElement>(null);
  const favoriteBtnRef = useRef<HTMLButtonElement>(null);
  const applyHadFocusRef = useRef(false);
  const applyingRenderRef = useRef(false);
  applyingRenderRef.current = applying;
  const prevApplyingRef = useRef(false);
  useEffect(() => {
    const wasApplying = prevApplyingRef.current;
    prevApplyingRef.current = applying;
    if (!wasApplying || applying || !applyHadFocusRef.current) return;
    applyHadFocusRef.current = false;
    if (document.activeElement !== document.body) return;
    const btn = applyBtnRef.current;
    (btn && !btn.disabled ? btn : favoriteBtnRef.current ?? closeRef.current)?.focus();
  }, [applying, closeRef]);
  // Favorite toggle: guarded by the shared pending registry (a card star
  // write in flight disables this toggle and vice versa).
  const favPending = useWallpaperFavoritePending(selected?.wallpaperId ?? '');
  const favPendingRenderRef = useRef(false);
  favPendingRenderRef.current = favPending;
  const favHadFocusRef = useRef(false);
  const prevFavPendingRef = useRef(false);
  useEffect(() => {
    const wasPending = prevFavPendingRef.current;
    prevFavPendingRef.current = favPending;
    if (!wasPending || favPending || !favHadFocusRef.current) return;
    favHadFocusRef.current = false;
    if (document.activeElement !== document.body) return;
    const btn = favoriteBtnRef.current;
    if (btn && !btn.disabled) btn.focus();
  }, [favPending]);
  // Remove settle refocus: cancel/failure → the Remove button; success →
  // the drawer close button (or view heading when the drawer is gone).
  const removeBtnRef = useRef<HTMLButtonElement>(null);
  const removeHadFocusRef = useRef(false);
  const removingRenderRef = useRef(false);
  removingRenderRef.current = removing;
  const removeOutcomeRef = useRef<'cancel' | 'failure' | 'success' | null>(null);
  const prevRemovingRef = useRef(false);
  useEffect(() => {
    const wasRemoving = prevRemovingRef.current;
    prevRemovingRef.current = removing;
    if (!wasRemoving || removing) return;
    const outcome = removeOutcomeRef.current;
    removeOutcomeRef.current = null;
    if (document.activeElement !== document.body) { removeHadFocusRef.current = false; return; }
    if (outcome === 'success') {
      removeHadFocusRef.current = false;
      (closeRef.current ?? document.querySelector<HTMLElement>('.view-content h2[tabindex="-1"]'))?.focus();
      return;
    }
    if (!removeHadFocusRef.current) return;
    removeHadFocusRef.current = false;
    removeBtnRef.current?.focus();
  }, [removing, closeRef]);

  if (!photoSource && !selected && !playlist) return null;
  const title = photoSource ? 'Ian Truong Photography' : playlist ? playlist.name : selected!.title;
  const source: WallpaperSource = photoSource ? { kind: 'photo_api' }
    : playlist ? { kind: 'playlist', playlistId: playlist.playlistId } : { kind: 'workshop', wallpaperId: selected!.wallpaperId };
  const current = photoSource ? monitor.sourceKind === 'photo_api'
    : playlist ? monitor.sourcePlaylistId === playlist.playlistId
      : monitor.sourceKind === 'workshop' && monitor.sourceWallpaperId === selected!.wallpaperId;

  const apply = async () => {
    if (!monitor.id || current || applying) return;
    setApplying(true);
    try {
      if (selected?.type === 'application' && !await ensureApplicationTrusted(selected)) {
        toast.info(`“${selected.title}” was not run — it needs your trust first.`);
        return;
      }
      await applyMonitorSource(monitor.id, source);
      toast.success(`Now showing ${title}`);
    } catch (err) { toast.error(err, `Could not set ${title}`); }
    finally { setApplying(false); }
  };
  const remove = async () => {
    if (!selected || removingRef.current) return;
    removingRef.current = true;
    setRemoving(true);
    removeOutcomeRef.current = 'cancel';
    try {
      const ok = await confirmAction(`Remove “${selected.title}” from your library?`, 'Remove', 'This deletes its files from this computer.');
      if (!ok) return;
      removeOutcomeRef.current = 'failure';
      await deleteWallpaper(selected.wallpaperId);
      removeOutcomeRef.current = 'success';
      toast.success(`Removed ${selected.title}`);
      onClose();
    } catch (err) { toast.error(err, 'Could not remove'); }
    finally {
      removingRef.current = false;
      setRemoving(false);
    }
  };

  return (
    <aside className="inspector-drawer" aria-label="Wallpaper details">
      <div className="inspector-heading">
        <span>Wallpaper details</span>
        <button type="button" ref={closeRef} className="icon-button" aria-label="Close wallpaper details" onClick={onClose}><X size={16} /></button>
      </div>
      <div className="inspector-selection">
        <h3>{title}</h3>
        {playlist && <div className="inspector-facts">Playlist · {plural(playlist.items.length, 'item')}</div>}
        {selected && (
          <div className="inspector-facts">
            {WALLPAPER_TYPE_LABEL[selected.type]} · {formatBytes(selected.bytes)}{selected.windowsOnly ? ' · Windows only' : ''}
          </div>
        )}
        <div className="inspector-buttons">
          {current ? (
            <span className="inspector-current"><Check size={14} /> Current on this display</span>
          ) : (
            <button type="button" ref={applyBtnRef} className="button button-primary" disabled={!monitor.id || applying}
              onFocus={() => { applyHadFocusRef.current = true; }}
              onBlur={(event) => {
                if (applyingRenderRef.current) return;
                if (!(event.relatedTarget instanceof Node && event.currentTarget.contains(event.relatedTarget))) applyHadFocusRef.current = false;
              }}
              onClick={() => void apply()}>
              {applying ? 'Applying…' : 'Set as wallpaper'}
            </button>
          )}
          {selected && (
            <button type="button" ref={favoriteBtnRef} className="button" aria-pressed={!!selected.isFavorite} disabled={favPending} aria-busy={favPending || undefined}
              onFocus={() => { favHadFocusRef.current = true; }}
              onBlur={(event) => {
                if (favPendingRenderRef.current) return;
                if (!(event.relatedTarget instanceof Node && event.currentTarget.contains(event.relatedTarget))) favHadFocusRef.current = false;
              }}
              onClick={async () => {
                const wallpaperId = selected.wallpaperId;
                if (!beginWallpaperFavorite(wallpaperId)) return;
                try { await setWallpaperFavorite(wallpaperId, !selected.isFavorite); }
                catch (e) { toast.error(e, 'Could not update favorites'); }
                finally { endWallpaperFavorite(wallpaperId); }
              }}>
              <Star size={14} fill={selected.isFavorite ? 'currentColor' : 'none'} />{selected.isFavorite ? 'Favorited' : 'Add to favorites'}
            </button>
          )}
        </div>
      </div>
      {photoSource ? (
        <div className="photo-source-inspector">
          {photoPreview && <Thumb src={photoPreview} alt="Current photo" height={144} contain />}
          <PhotoSourceSettings onMore={() => onNavigate('photos')} />
        </div>
      ) : playlist ? (
        <PlaylistDetails playlist={playlist} onClose={onClose} onMore={() => onNavigate('playlists')} />
      ) : selected && (
        <>
          <div className="inspector-preview"><Thumb src={wallpaperPreviewSrc(selected)} alt={selected.title} height={150} /></div>
          <SceneReport messages={diagnostics} />
          <PresetBar key={`presets:${selected.wallpaperId}`} wallpaperId={selected.wallpaperId} />
          <PropertyInspector key={`properties:${selected.wallpaperId}`} active={active} wallpaperId={selected.wallpaperId}
            project={selected.projectJson} installDir={selected.installDir} values={selected.userProperties} adjustments={selected.adjustments}
            onWriteError={(error) => void recoverFromWriteError(error, selected.wallpaperId)}
            onPropertyChange={(k, v) => setLocalWallpaperProperty(selected.wallpaperId, k, v)}
            onAdjustmentChange={(next) => setLocalWallpaperAdjustments(selected.wallpaperId, next)} />
          <div className="inspector-danger">
            <button type="button" ref={removeBtnRef} className="button button-danger-quiet" disabled={removing} aria-busy={removing}
              onFocus={() => { removeHadFocusRef.current = true; }}
              onBlur={(event) => {
                if (removingRenderRef.current) return;
                if (!(event.relatedTarget instanceof Node && event.currentTarget.contains(event.relatedTarget))) removeHadFocusRef.current = false;
              }}
              onClick={() => void remove()}>
              <Trash2 size={14} /> {removing ? 'Removing…' : 'Remove from library…'}
            </button>
          </div>
        </>
      )}
    </aside>
  );
};
