// src/components/views/PlaylistsView.tsx
// View 3: "Unified Playlists & Rotation" View
import React, { useRef, useState } from 'react';
import { invoke } from '@tauri-apps/api/core';
import { save as saveDialog } from '@tauri-apps/plugin-dialog';
import { Download, Pencil, Plus, Save, Trash2, Upload } from 'lucide-react';
import { useAppStore } from '../../store/useAppStore';
import { PLAYLIST_MODE_LABEL, ROTATION_INTERVALS, plural } from '../../lib/format';
import { confirmAction, toast } from '../../store/feedback';
import type { Playlist, WallpaperPreset } from '../../types/ipc';
import { SectionTitle, ViewHeader } from '../ui';
import { PlaylistEditor, playlistIsValid } from '../PlaylistEditor';

export interface PlaylistExportFile {
  format: 'truongpaper-playlists';
  version: 1;
  exportedAt: number;
  playlists: Playlist[];
  presets: WallpaperPreset[];
  albumSlugs: string[];
  /** Entries dropped by validation, so the import can tell the user instead of staying silent. */
  droppedPlaylists?: number;
  droppedPresets?: number;
}

const newPlaylistId = () =>
  typeof crypto !== 'undefined' && 'randomUUID' in crypto
    ? crypto.randomUUID()
    : `pl-${Date.now().toString(36)}-${Math.random().toString(36).slice(2, 8)}`;

const isPlainRecord = (v: unknown): v is Record<string, unknown> =>
  !!v && typeof v === 'object' && !Array.isArray(v);

const isValidPlaylist = (p: unknown): p is Playlist =>
  isPlainRecord(p) &&
  typeof p.playlistId === 'string' && p.playlistId.trim() !== '' &&
  typeof p.name === 'string' && p.name.trim() !== '' &&
  ['photos_only', 'workshop_only', 'mixed'].includes(p.mode as string) &&
  typeof p.intervalSeconds === 'number' && Number.isFinite(p.intervalSeconds) && p.intervalSeconds >= 0 &&
  Array.isArray(p.items) && p.items.length > 0 &&
  p.items.every((i) =>
    isPlainRecord(i) &&
    (i.kind === 'photo_api_draw' || (i.kind === 'workshop' && typeof i.wallpaperId === 'string' && (i.wallpaperId as string).trim() !== '')),
  );

const isValidPreset = (p: unknown): p is WallpaperPreset =>
  isPlainRecord(p) &&
  typeof p.presetId === 'string' && p.presetId.trim() !== '' &&
  typeof p.wallpaperId === 'string' && p.wallpaperId.trim() !== '' &&
  typeof p.name === 'string' && p.name.trim() !== '' &&
  isPlainRecord(p.properties) &&
  Object.values(p.properties).every((v) => ['string', 'number', 'boolean'].includes(typeof v)) &&
  isPlainRecord(p.adjustments);

export function parsePlaylistExport(raw: string): PlaylistExportFile {
  const data = JSON.parse(raw.replace(/^\uFEFF/, '')) as Partial<PlaylistExportFile>;
  if (data.format !== 'truongpaper-playlists' || !Array.isArray(data.playlists)) {
    throw new Error('Not a TruongPaper playlist export file');
  }
  const playlists = data.playlists.filter(isValidPlaylist);
  const rawPresets = Array.isArray(data.presets) ? data.presets : [];
  const presets = rawPresets.filter(isValidPreset);
  return {
    format: 'truongpaper-playlists',
    version: 1,
    exportedAt: Number(data.exportedAt ?? Date.now()),
    playlists,
    presets,
    albumSlugs: Array.isArray(data.albumSlugs) ? data.albumSlugs.filter((s) => typeof s === 'string') : [],
    droppedPlaylists: data.playlists.length - playlists.length,
    droppedPresets: rawPresets.length - presets.length,
  };
}

export const PlaylistsView: React.FC = () => {
  const loaded = useAppStore((s) => s.loaded);
  const loadFailed = useAppStore((s) => s.loadFailed);
  const monitors = useAppStore((s) => s.monitors);
  const playlists = useAppStore((s) => s.playlists);
  const settings = useAppStore((s) => s.settings);
  const savedAlbums = useAppStore((s) => s.savedAlbums);
  const presetsByWallpaper = useAppStore((s) => s.presetsByWallpaper);
  const savePlaylist = useAppStore((s) => s.savePlaylist);
  const exportPlaylistsFile = useAppStore((s) => s.exportPlaylists);
  const deletePlaylist = useAppStore((s) => s.deletePlaylist);
  const addAlbum = useAppStore((s) => s.addAlbum);
  const savePreset = useAppStore((s) => s.savePreset);
  const refreshAll = useAppStore((s) => s.refreshAll);

  /** Which displays currently play each playlist. */
  const usedBy = (playlistId: string) =>
    monitors.filter((m) => m.activeSource.kind === 'playlist' && m.activeSource.playlistId === playlistId).map((m) => m.name);

  const [draft, setDraft] = useState<Playlist | null>(null);
  const [draftOriginal, setDraftOriginal] = useState<Playlist | null>(null);
  const fileRef = useRef<HTMLInputElement | null>(null);

  const draftDirty = !!draft && !!draftOriginal && JSON.stringify(draft) !== JSON.stringify(draftOriginal);
  const confirmDiscardDraft = () =>
    confirmAction('Discard unsaved changes?', 'Discard changes', 'Your edits to this playlist will be lost.');
  const openDraft = (playlist: Playlist) => {
    setDraft(playlist);
    setDraftOriginal(JSON.parse(JSON.stringify(playlist)) as Playlist);
  };
  const closeDraft = () => { setDraft(null); setDraftOriginal(null); };

  const startNewPlaylist = () =>
    openDraft({
      playlistId: newPlaylistId(),
      name: 'New playlist',
      mode: 'mixed',
      intervalSeconds: settings?.rotationIntervalSeconds || 1800,
      items: [{ kind: 'photo_api_draw' }],
    });

  const editPlaylist = async (playlist: Playlist) => {
    if (draftDirty && !(await confirmDiscardDraft())) return;
    openDraft(JSON.parse(JSON.stringify(playlist)) as Playlist);
  };

  const cancelDraft = async () => {
    if (draftDirty && !(await confirmDiscardDraft())) return;
    closeDraft();
  };

  const saveDraft = async () => {
    if (!draft) return;
    try {
      const saved = await savePlaylist(draft);
      closeDraft();
      toast.success(`Saved playlist “${saved.name}”. Set it from Library.`);
    } catch (err) {
      toast.error(err);
    }
  };

  const removePlaylist = async (p: Playlist) => {
    const users = usedBy(p.playlistId);
    const ok = await confirmAction(`Delete the playlist “${p.name}”?`, 'Delete playlist',
      users.length ? `${users.join(', ')} ${users.length === 1 ? 'is' : 'are'} playing it right now.` : undefined);
    if (!ok) return;
    try {
      await deletePlaylist(p.playlistId);
      if (draft?.playlistId === p.playlistId) closeDraft();
      toast.info(`Deleted “${p.name}”`, async () => { await savePlaylist(p); });
    } catch (err) { toast.error(err, 'Could not delete'); }
  };

  const exportPlaylists = async () => {
    const referenced = new Set(
      playlists.flatMap((p) => p.items.flatMap((i) => (i.kind === 'workshop' ? [i.wallpaperId] : [])))
    );
    const file: PlaylistExportFile = {
      format: 'truongpaper-playlists',
      version: 1,
      exportedAt: Date.now(),
      playlists,
      presets: Object.entries(presetsByWallpaper)
        .filter(([id]) => referenced.has(id))
        .flatMap(([, list]) => list),
      albumSlugs: savedAlbums.map((a) => a.albumSlug),
    };
    try {
      const path = await saveDialog({
        defaultPath: 'truongpaper-playlists.json',
        filters: [{ name: 'TruongPaper playlists', extensions: ['json'] }],
        title: 'Save playlists',
      });
      if (!path) return;
      await exportPlaylistsFile(path, JSON.stringify(file, null, 2));
      toast.success('Playlists saved to a file');
    } catch (err) { toast.error(err, 'Could not save the playlists'); }
  };

  /** Restore one preset: temporarily apply its values, save it, then put the wallpaper back. */
  const restorePreset = async (preset: WallpaperPreset): Promise<boolean> => {
    const state = useAppStore.getState();
    const wallpaper = state.wallpapers.find((w) => w.wallpaperId === preset.wallpaperId);
    if (!wallpaper) return false;
    if ((state.presetsByWallpaper[preset.wallpaperId] ?? []).some((p) => p.name === preset.name)) return false;
    const snapshotProps = { ...wallpaper.userProperties };
    const snapshotAdjustments = { ...wallpaper.adjustments };
    const writeProps = async (props: Record<string, string | number | boolean>) => {
      for (const [propKey, propValue] of Object.entries(props)) {
        await invoke('monitor_update_property', { wallpaperId: preset.wallpaperId, propKey, propValue });
      }
    };
    try {
      await writeProps(preset.properties);
      await invoke('monitor_update_adjustments', { wallpaperId: preset.wallpaperId, adjustments: preset.adjustments });
      await savePreset(preset.wallpaperId, preset.name);
      await writeProps(snapshotProps).catch(() => {});
      await invoke('monitor_update_adjustments', { wallpaperId: preset.wallpaperId, adjustments: snapshotAdjustments }).catch(() => {});
      return true;
    } catch (err) {
      await writeProps(snapshotProps).catch(() => {});
      await invoke('monitor_update_adjustments', { wallpaperId: preset.wallpaperId, adjustments: snapshotAdjustments }).catch(() => {});
      throw err;
    }
  };

  const importPlaylists = async (fileList: FileList | null) => {
    const file = fileList?.[0];
    if (!file) return;
    let parsed: PlaylistExportFile;
    try {
      parsed = parsePlaylistExport(await file.text());
    } catch (err) {
      toast.error(err, 'Could not load the playlist file');
      if (fileRef.current) fileRef.current.value = '';
      return;
    }
    try {
      const overwrites = parsed.playlists.filter((p) => playlists.some((existing) => existing.playlistId === p.playlistId));
      if (overwrites.length > 0) {
        const names = overwrites.map((p) => `“${p.name}”`).join(', ');
        if (!await confirmAction(
          `Overwrite ${plural(overwrites.length, 'existing playlist')}?`,
          'Overwrite playlists',
          `${names} ${overwrites.length === 1 ? 'is' : 'are'} already in your library and will be replaced by the file’s version.`,
        )) return;
      }
      let savedCount = 0;
      let restoredPresets = 0;
      let skippedPresets = 0;
      const failures: unknown[] = [];
      for (const p of parsed.playlists) {
        try { await savePlaylist(p); savedCount += 1; }
        catch (err) { failures.push(err); }
      }
      for (const preset of parsed.presets) {
        try {
          if (await restorePreset(preset)) restoredPresets += 1;
          else skippedPresets += 1;
        } catch (err) { failures.push(err); }
      }
      let savedAlbumsCount = 0;
      for (const slug of parsed.albumSlugs) {
        if (savedAlbums.some((a) => a.albumSlug === slug)) continue;
        try { await addAlbum(slug); savedAlbumsCount += 1; }
        catch (err) { failures.push(err); }
      }
      if (restoredPresets > 0) await refreshAll().catch(() => {});
      const problems: string[] = [];
      if (parsed.droppedPlaylists) problems.push(`${plural(parsed.droppedPlaylists, 'invalid playlist')} skipped`);
      if (parsed.droppedPresets) problems.push(`${plural(parsed.droppedPresets, 'invalid preset')} skipped`);
      if (skippedPresets > 0) problems.push(`${plural(skippedPresets, 'preset')} skipped (wallpaper not installed, or already saved)`);
      if (problems.length > 0) toast.error(new Error(problems.join('; ')), 'Some entries were skipped');
      if (failures.length > 0) {
        toast.error(failures[0], `Could not load ${plural(failures.length, 'entry')} from the file`);
      }
      if (savedCount > 0 || savedAlbumsCount > 0 || restoredPresets > 0) {
        const presetPart = restoredPresets > 0 ? ` and restored ${plural(restoredPresets, 'preset')}` : '';
        toast.success(`Loaded ${plural(savedCount, 'playlist')} and ${plural(savedAlbumsCount, 'album')}${presetPart}`);
      } else if (failures.length === 0 && problems.length === 0) {
        toast.info('Nothing to load — the file has no playlists.');
      }
    } finally {
      if (fileRef.current) fileRef.current.value = '';
    }
  };

  const intervalLabel = (seconds: number) =>
    seconds === 0 ? 'manual only' : `every ${ROTATION_INTERVALS.find((r) => r.seconds === seconds)?.label ?? `${seconds}s`}`;

  return (
    <div>
      <ViewHeader
        title="Playlists"
        subtitle="Mix photos and wallpapers. Pick a playlist for each display in Displays."
        actions={
          <>
            <button type="button" className="button" onClick={() => void exportPlaylists()}>
              <Download size={14} /> Save playlists to a file
            </button>
            <button type="button" className="button" onClick={() => fileRef.current?.click()}>
              <Upload size={14} /> Load playlists from a file
            </button>
            <input
              ref={fileRef}
              type="file"
              accept="application/json,.json"
              aria-label="Import playlist file"
              style={{ display: 'none' }}
              onChange={(e) => void importPlaylists(e.target.files)}
            />
          </>
        }
      />

      <SectionTitle>Your playlists</SectionTitle>
      <div className="stack">
        {playlists.map((p) => {
          const users = usedBy(p.playlistId);
          return (
            <div key={p.playlistId} className="card playlist-row">
              <div className="playlist-row-main">
                <div className="playlist-name">{p.name}</div>
                <div className="view-subtitle" style={{ marginTop: 2 }}>
                  {PLAYLIST_MODE_LABEL[p.mode]} · {plural(p.items.length, 'item')} · {intervalLabel(p.intervalSeconds)}
                </div>
                <div className="view-subtitle" style={{ marginTop: 2 }}>
                  {users.length ? `Playing on: ${users.join(', ')}` : 'Not used by any display'}
                </div>
              </div>
              <button type="button" className="button" aria-label={`Edit ${p.name}`} onClick={() => void editPlaylist(p)}>
                <Pencil size={13} /> Edit
              </button>
              <button type="button" className="button button-quiet" aria-label={`Delete ${p.name}`} onClick={() => void removePlaylist(p)}>
                <Trash2 size={13} /> Delete
              </button>
            </div>
          );
        })}
        {playlists.length === 0 && !draft && !loaded && (
          <div className="view-loading" role="status">
            {loadFailed ? 'Could not load your playlists.' : 'Loading…'}
            {loadFailed && (
              <button type="button" className="button" style={{ marginLeft: 10 }}
                onClick={() => void refreshAll().catch(() => {})}>Retry</button>
            )}
          </div>
        )}
        {playlists.length === 0 && !draft && loaded && (
          <div className="empty-state" role="status">
            No playlists yet.
            <div className="empty-actions">
              <button type="button" className="button button-primary" onClick={startNewPlaylist}>Create your first playlist</button>
            </div>
          </div>
        )}
        {!draft && playlists.length > 0 && (
          <button type="button" className="button" style={{ alignSelf: 'flex-start' }} onClick={startNewPlaylist}>
            <Plus size={14} /> New playlist
          </button>
        )}
      </div>

      {draft && (
        <div className="card" style={{ padding: 16, marginTop: 12 }}>
          <PlaylistEditor value={draft} onChange={setDraft} />
          <div style={{ display: 'flex', gap: 8, marginTop: 14 }}>
            <button
              type="button"
              className="button button-primary"
              disabled={!playlistIsValid(draft)}
              onClick={() => void saveDraft()}
            >
              <Save size={14} /> Save playlist
            </button>
            <button type="button" className="button" onClick={() => void cancelDraft()}>
              Cancel
            </button>
          </div>
        </div>
      )}

    </div>
  );
};
