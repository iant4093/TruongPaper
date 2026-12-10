// Details-drawer panels for the Photography source and for playlists, so their settings can be
// changed right there instead of on another page.
import React, { useEffect, useRef, useState } from 'react';
import { SkipForward, Trash2 } from 'lucide-react';
import { FIT_MODE_HINT, FIT_MODE_LABEL, PHOTO_POOL_OPTIONS, PHOTO_ROTATION_INTERVALS, TRANSITION_LABEL, plural } from '../lib/format';
import { useAppStore } from '../store/useAppStore';
import { confirmAction, toast } from '../store/feedback';
import type { FilterMode, FitMode, Playlist, TransitionType } from '../types/ipc';
import { Dropdown } from './Dropdown';
import { PlaylistEditor, TRANSITION_LENGTHS, playlistIsValid } from './PlaylistEditor';
import { isAnyPlaylistsBusy, setPlaylistsBusy, usePlaylistsBusy } from './playlistsBusy';
import { ToggleRow } from './ui';

const saved = (action: Promise<unknown>) => action.then(() => toast.success('Saved'), (err) => toast.error(err));

/**
 * The persisted albums-mode "featured only" preference, independent of the
 * current filter mode. PhotoStatus.featuredOnly cannot seed it directly:
 * the backend derives that flag per mode (forced false in All, true in
 * Featured), so seeding from it outside albums mode would clobber the
 * remembered preference. Preference order: an independent store/status
 * field if one is exposed, otherwise the albums-mode value remembered here
 * (module state across unmounts, localStorage across restarts — the
 * frontend mirror of the backend-persisted albums preference) whenever an
 * albums-mode status/toggle is observed.
 */
const ALBUMS_FEATURED_ONLY_KEY = 'truongpaper.albumsFeaturedOnly';
let rememberedAlbumsFeaturedOnly: boolean | null = (() => {
  try {
    const raw = localStorage.getItem(ALBUMS_FEATURED_ONLY_KEY);
    return raw === '1' ? true : raw === '0' ? false : null;
  } catch { return null; }
})();
export const rememberAlbumsFeaturedOnly = (value: boolean): void => {
  rememberedAlbumsFeaturedOnly = value;
  try { localStorage.setItem(ALBUMS_FEATURED_ONLY_KEY, value ? '1' : '0'); } catch { /* storage unavailable: module memory still applies */ }
};
/**
 * The backend-persisted albums-mode preference from a photo status, when the
 * status carries it (`featuredOnlyPersisted` camelCase, or its backend
 * snake_case name). This mode-independent field — not the derived
 * `featuredOnly`, which the filter mode forces — is the authority; the
 * localStorage mirror is only a fallback before the first such status.
 */
export const persistedAlbumsFeaturedOnly = (status: unknown): boolean | null => {
  if (!status || typeof status !== 'object') return null;
  const s = status as { featuredOnlyPersisted?: unknown; featured_only_persisted?: unknown; albumsFeaturedOnly?: unknown };
  if (typeof s.featuredOnlyPersisted === 'boolean') return s.featuredOnlyPersisted;
  if (typeof s.featured_only_persisted === 'boolean') return s.featured_only_persisted;
  if (typeof s.albumsFeaturedOnly === 'boolean') return s.albumsFeaturedOnly;
  return null;
};
export const storedAlbumsFeaturedOnly = (): boolean | null => {
  const persisted = persistedAlbumsFeaturedOnly(useAppStore.getState().photoStatus);
  if (persisted !== null) return persisted;
  return rememberedAlbumsFeaturedOnly;
};

/** The Photography transition (playlists can pick their own). */
export const PhotoTransitionControls: React.FC = () => {
  const rawType = useAppStore((s) => s.settings?.transitionType ?? 'liquid_glass');
  const type = (Object.keys(TRANSITION_LABEL) as TransitionType[]).includes(rawType) ? rawType : 'liquid_glass';
  const typeOptions = (Object.keys(TRANSITION_LABEL) as Array<keyof typeof TRANSITION_LABEL>).map((k) => [k, TRANSITION_LABEL[k]] as const);
  const seconds = useAppStore((s) => s.settings?.transitionDurationSeconds ?? 1.2);
  const updateSettings = useAppStore((s) => s.updateSettings);
  // Show the exact current value (as a custom option) instead of snapping the picker
  // to the nearest preset while the stored duration is something else (e.g. 1.2s).
  const lengthOptions: ReadonlyArray<readonly [number, string]> = TRANSITION_LENGTHS.some(([s]) => s === seconds)
    ? TRANSITION_LENGTHS
    : [...TRANSITION_LENGTHS, [seconds, `${seconds} s (custom)`] as const];
  return (
    <div className="playlist-editor-row">
      <div className="settings-field">
        <span>Transition</span>
        <Dropdown<TransitionType> label="Photo transition" value={type}
          options={typeOptions}
          onChange={(transitionType) => void saved(updateSettings({ transitionType }))} />
      </div>
      <div className="settings-field">
        <span>Effect length</span>
        <Dropdown<number> label="Photo effect length" value={seconds} options={lengthOptions}
          onChange={(transitionDurationSeconds) => void saved(updateSettings({ transitionDurationSeconds }))} />
      </div>
    </div>
  );
};

export const PhotoSourceSettings: React.FC<{ onMore: () => void }> = ({ onMore }) => {
  const settings = useAppStore((s) => s.settings);
  const hasPhotoStatus = useAppStore((s) => s.photoStatus !== null && s.photoStatus !== undefined);
  const mode = useAppStore((s) => s.photoStatus?.filterMode ?? 'all');
  const featuredOnly = useAppStore((s) => s.photoStatus?.featuredOnly ?? false);
  const persistedFeaturedOnly = useAppStore((s) => persistedAlbumsFeaturedOnly(s.photoStatus));
  const albumCount = useAppStore((s) => s.savedAlbums.filter((a) => a.isEnabled).length);
  const updateSettings = useAppStore((s) => s.updateSettings);
  const setPhotoFilter = useAppStore((s) => s.setPhotoFilter);
  // The derived status flag is forced in All/Featured modes; remember the albums-mode
  // preference so switching modes does not overwrite it with the derived value. Only
  // sync while already in albums mode: entering albums from All/Featured would
  // otherwise overwrite the remembered preference with that mode's derived flag.
  // Seed from the persisted preference (mode-independent, see
  // storedAlbumsFeaturedOnly above) rather than the mode-derived status flag:
  // outside albums mode the derived flag says nothing about the albums
  // preference, and seeding from it (or from a hardcoded false) loses a
  // preference set in a previous session.
  const [albumsFeaturedOnly, setAlbumsFeaturedOnly] = useState<boolean>(() =>
    storedAlbumsFeaturedOnly() ?? (mode === 'albums' ? featuredOnly : false));
  const prevModeRef = useRef(mode);
  const seenStatusRef = useRef(mode === 'albums');
  useEffect(() => {
    if (persistedFeaturedOnly !== null) {
      // The persisted field wins over the mirror in every mode: seed from
      // it and reconcile the mirror to it on arrival.
      rememberAlbumsFeaturedOnly(persistedFeaturedOnly);
      seenStatusRef.current = true;
      setAlbumsFeaturedOnly(persistedFeaturedOnly);
    } else if (mode === 'albums') {
      // In albums mode the derived flag IS the persisted preference: remember it.
      rememberAlbumsFeaturedOnly(featuredOnly);
      // Status arriving after mount while already in albums mode seeds once.
      if (!seenStatusRef.current) { seenStatusRef.current = true; setAlbumsFeaturedOnly(featuredOnly); }
      if (prevModeRef.current === 'albums') { seenStatusRef.current = true; setAlbumsFeaturedOnly(featuredOnly); }
    } else {
      // Outside albums mode, follow only a mode-independent stored preference.
      const stored = storedAlbumsFeaturedOnly();
      if (stored !== null) setAlbumsFeaturedOnly(stored);
    }
    prevModeRef.current = mode;
  }, [mode, featuredOnly, persistedFeaturedOnly]);
  const fit = settings?.defaultFitMode && FIT_MODE_LABEL[settings.defaultFitMode] ? settings.defaultFitMode : 'fill';
  const rotationSeconds = settings?.rotationIntervalSeconds ?? 1800;
  const rotationOptions = PHOTO_ROTATION_INTERVALS.some((r) => r.seconds === rotationSeconds)
    ? PHOTO_ROTATION_INTERVALS
    : [...PHOTO_ROTATION_INTERVALS, { seconds: rotationSeconds, label: `${rotationSeconds}s` }];
  return (
    <div className="source-settings">
      <div className="settings-field">
        <span>Photos from</span>
        {/* A dropdown: three long labels wrap unevenly as buttons in the narrow drawer. */}
        <Dropdown<FilterMode> label="Photos from" value={mode} options={PHOTO_POOL_OPTIONS} disabled={!hasPhotoStatus}
          onChange={(next) => void saved(setPhotoFilter(next, storedAlbumsFeaturedOnly() ?? albumsFeaturedOnly))} />
        {mode === 'albums' && (
          <span className="view-subtitle">{albumCount ? plural(albumCount, 'album') + ' turned on.' : 'No albums turned on yet.'}</span>
        )}
      </div>
      <div className="settings-field">
        <span>Change photo every</span>
        <Dropdown<number> label="Change photo every" value={rotationSeconds}
          options={rotationOptions.map((r) => [r.seconds, r.label] as const)}
          onChange={(rotationIntervalSeconds) => void saved(updateSettings({ rotationIntervalSeconds }))} />
      </div>
      <div className="settings-field">
        <span>Photo fit</span>
        <Dropdown<FitMode> label="Photo fit" value={fit}
          options={(Object.keys(FIT_MODE_LABEL) as FitMode[]).map((k) => [k, FIT_MODE_LABEL[k]] as const)}
          onChange={(defaultFitMode) => void saved(updateSettings({ defaultFitMode }))} />
        <span className="view-subtitle">{FIT_MODE_HINT[fit]}</span>
      </div>
      <PhotoTransitionControls />
      <ToggleRow label="Match photo orientation to display"
        checked={settings?.skipMismatchedOrientation ?? true}
        onChange={(skipMismatchedOrientation) => void saved(updateSettings({ skipMismatchedOrientation }))} />
      <button type="button" className="button" onClick={onMore}>Albums, storage and history…</button>
    </div>
  );
};

export const PlaylistDetails: React.FC<{ playlist: Playlist; onClose: () => void; onMore: () => void }> = ({ playlist, onClose, onMore }) => {
  const savePlaylist = useAppStore((s) => s.savePlaylist);
  const deletePlaylist = useAppStore((s) => s.deletePlaylist);
  const playbackNext = useAppStore((s) => s.playbackNext);
  const monitorId = useAppStore((s) => (s.monitors.find((m) => m.monitorId === s.selectedMonitorId) ?? s.monitors[0])?.monitorId);
  const playingHere = useAppStore((s) => {
    const m = s.monitors.find((x) => x.monitorId === s.selectedMonitorId) ?? s.monitors[0];
    return m?.activeSource.kind === 'playlist' && m.activeSource.playlistId === playlist.playlistId;
  });
  const [draft, setDraft] = useState<Playlist>(playlist);
  const [saving, setSaving] = useState(false);
  const savingRef = useRef(false);
  const [deleting, setDeleting] = useState(false);
  const deletingRef = useRef(false);
  const [nextPending, setNextPending] = useState(false);
  const nextPendingRef = useRef(false);
  // Shared busy registry (Playlists view save/import/delete): subscribing
  // disables this panel's Delete while any of them is in flight.
  const playlistsBusy = usePlaylistsBusy();
  const sharedBusy = playlistsBusy.savingDraft || playlistsBusy.importingPlaylists || playlistsBusy.deletingPlaylist;
  // Save focus recovery: saving disables the focused Save button (focus →
  // <body>); on settle, return focus to it (failure: still dirty/enabled) or
  // to the editor's name field (success: Save stays disabled, not dirty).
  const rootRef = useRef<HTMLDivElement>(null);
  const saveBtnRef = useRef<HTMLButtonElement>(null);
  const saveHadFocusRef = useRef(false);
  const savingRenderRef = useRef(false);
  savingRenderRef.current = saving;
  const prevSavingRef = useRef(false);
  useEffect(() => {
    const wasSaving = prevSavingRef.current;
    prevSavingRef.current = saving;
    if (!wasSaving || saving || !saveHadFocusRef.current) return;
    saveHadFocusRef.current = false;
    if (document.activeElement !== document.body) return;
    const btn = saveBtnRef.current;
    if (btn && !btn.disabled) btn.focus();
    else rootRef.current?.querySelector<HTMLElement>('input[aria-label="Playlist name"]:not(:disabled)')?.focus();
  }, [saving]);
  const playlistRef = useRef(playlist);
  playlistRef.current = playlist;
  // The playlist id the deferred reset belongs to: a bare boolean would pair
  // a reset captured for one playlist with settling for another.
  const pendingResetRef = useRef<string | null>(null);
  // A different playlist, or a save from elsewhere, resets the form — but never while a
  // save is in flight: the store publishing the saved copy mid-flight would discard
  // edits made after the save started. Suppressing the reset outright would lose that
  // publish entirely, so it is deferred and applied once the save settles.
  useEffect(() => {
    if (savingRef.current) { pendingResetRef.current = playlist.playlistId; return; }
    pendingResetRef.current = null;
    setDraft(playlist);
  }, [playlist]);
  const dirty = JSON.stringify(draft) !== JSON.stringify(playlist);

  const save = async () => {
    // Shared registry, like remove(): a view save/import/delete in flight
    // blocks this save (and this save registers while it runs, so the view's
    // writes wait it out); never save while this panel is deleting.
    if (savingRef.current || deletingRef.current || isAnyPlaylistsBusy()) return;
    savingRef.current = true;
    setSaving(true);
    setPlaylistsBusy({ savingDraft: true });
    const savingFor = draft.playlistId;
    let succeeded = false;
    try { await savePlaylist(draft); succeeded = true; toast.success(`Saved “${draft.name}”`); }
    catch (err) { toast.error(err, 'Could not save the playlist'); }
    finally {
      savingRef.current = false;
      setSaving(false);
      setPlaylistsBusy({ savingDraft: false });
      // Apply the deferred reset on success, and on failure too when the
      // pending reset belongs to a DIFFERENT playlist than the one this save
      // was for (the user switched playlists mid-save: the form must show
      // that playlist, not the failed save's stale draft — clearing its
      // reset without applying it would strand the wrong draft under it).
      // Only a same-playlist failure keeps both the draft and the pending
      // reset: recreated playlist objects from a mid-flight publish must not
      // silently discard the edits they were trying (and failing) to save.
      // The pending reset is cleared only together with applying it.
      const pendingFor = pendingResetRef.current;
      if (pendingFor !== null && pendingFor === playlistRef.current.playlistId
        && (succeeded || pendingFor !== savingFor)) {
        pendingResetRef.current = null;
        setDraft(playlistRef.current);
      }
    }
  };
  const remove = async () => {
    // Shared with the Playlists view's module busy registry: a save/import/
    // delete in flight there blocks this delete (and this delete registers in
    // the same registry while it runs, so the view's writes wait it out).
    if (savingRef.current || deletingRef.current || isAnyPlaylistsBusy()) return;
    if (!(await confirmAction(`Delete the playlist “${playlist.name}”?`, 'Delete playlist'))) return;
    if (savingRef.current || deletingRef.current || isAnyPlaylistsBusy()) return;
    deletingRef.current = true;
    setDeleting(true);
    setPlaylistsBusy({ deletingPlaylist: true });
    // Undo holds the busy registry for the whole save and refuses to
    // overwrite a playlist recreated under the same id since the delete
    // (mirrors the Playlists view).
    const undoDelete = async () => {
      if (isAnyPlaylistsBusy()) throw new Error('Saving, importing or deleting is in progress — undo is not available yet. Try again in a moment.');
      setPlaylistsBusy({ deletingPlaylist: true });
      try {
        if (useAppStore.getState().playlists.some((existing) => existing.playlistId.trim() === playlist.playlistId.trim())) {
          throw new Error(`“${playlist.name}” already exists again, so undo did not overwrite it.`);
        }
        await savePlaylist(playlist);
      } finally { setPlaylistsBusy({ deletingPlaylist: false }); }
    };
    try {
      await deletePlaylist(playlist.playlistId);
      onClose();
      toast.info(`Deleted “${playlist.name}”`, undoDelete);
    } catch (err) {
      // Post-row backend failure ("Playlist deleted, but …" — the row is
      // gone and the store already repaired local state before rethrowing):
      // the playlist WAS deleted, so close and offer Undo like the success
      // path instead of a plain "Could not delete" error.
      const message = err instanceof Error ? err.message : String(err);
      const rowGone = !useAppStore.getState().playlists.some((existing) => existing.playlistId.trim() === playlist.playlistId.trim());
      if (message.startsWith('Playlist deleted, but') && rowGone) {
        onClose();
        toast.info(message, undoDelete);
      } else {
        toast.error(err, 'Could not delete');
      }
    }
    finally {
      deletingRef.current = false;
      setDeleting(false);
      setPlaylistsBusy({ deletingPlaylist: false });
    }
  };

  return (
    <div className="source-settings" ref={rootRef}>
      {playingHere && monitorId && (
        <button type="button" className="button" disabled={nextPending} aria-busy={nextPending}
          onClick={() => {
            if (nextPendingRef.current) return;
            nextPendingRef.current = true;
            setNextPending(true);
            playbackNext(monitorId)
              .catch((e) => toast.error(e, 'Could not go to the next one'))
              .finally(() => { nextPendingRef.current = false; setNextPending(false); });
          }}>
          Next in playlist<SkipForward size={14} />
        </button>
      )}
      <PlaylistEditor value={draft} onChange={setDraft} compact disabled={saving || deleting} />
      <div className="inspector-buttons">
        <button type="button" ref={saveBtnRef} className="button button-primary" disabled={!dirty || saving || deleting || !playlistIsValid(draft)}
          onFocus={() => { saveHadFocusRef.current = true; }}
          onBlur={(event) => {
            if (savingRenderRef.current) return;
            if (!(event.relatedTarget instanceof Node && event.currentTarget.contains(event.relatedTarget))) saveHadFocusRef.current = false;
          }}
          onClick={() => void save()}>
          {saving ? 'Saving…' : 'Save changes'}
        </button>
        {dirty && <button type="button" className="button" disabled={saving || deleting} onClick={() => setDraft(playlist)}>Undo changes</button>}
      </div>
      <button type="button" className="button" onClick={onMore}>All playlists…</button>
      <div className="inspector-danger">
        <button type="button" className="button button-danger-quiet" disabled={saving || deleting || sharedBusy} onClick={() => void remove()}>
          <Trash2 size={14} /> Delete playlist…
        </button>
      </div>
    </div>
  );
};
