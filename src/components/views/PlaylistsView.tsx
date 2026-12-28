// src/components/views/PlaylistsView.tsx
// View 3: "Unified Playlists & Rotation" View
import React, { useRef, useState } from 'react';
import { save as saveDialog } from '@tauri-apps/plugin-dialog';
import { invoke } from '@tauri-apps/api/core';
import { Download, Pencil, Plus, Save, Trash2, Upload } from 'lucide-react';
import { useAppStore } from '../../store/useAppStore';
import { usePlaylistDrafts } from '../../store/playlistDrafts';
import { PLAYLIST_MODE_LABEL, ROTATION_INTERVALS, plural } from '../../lib/paperFormat';
import { confirmAction, toast } from '../../store/feedback';
import type { Playlist, SavedAlbum, WallpaperPreset } from '../../types/ipc';
import { SectionTitle, ViewHeader } from '../ui';
import { PlaylistEditor, playlistIsValid } from '../PlaylistEditor';
import { SkeletonList } from '../Skeleton';
import { useLeaving } from '../../lib/motion';

export interface PlaylistExportFile {
  format: 'truongpaper-playlists';
  version: 1;
  exportedAt: number;
  playlists: Playlist[];
  presets: WallpaperPreset[];
  albumSlugs: string[];
  savedAlbums?: SavedAlbum[];
}

const newPlaylistId = () =>
  typeof crypto !== 'undefined' && 'randomUUID' in crypto
    ? crypto.randomUUID()
    : `pl-${Date.now().toString(36)}-${Math.random().toString(36).slice(2, 8)}`;

// The native writer limits names to 128 UTF-8 bytes. encodeInto stops at a
// complete code point, so even a full-length title can accommodate the suffix.
const MAX_NAME_BYTES = 128;
const utf8 = new TextEncoder();
function copyName(name: string): string {
  const title = name.trim();
  const suffix = ' (copy)';
  const space = new Uint8Array(MAX_NAME_BYTES - utf8.encode(suffix).length);
  const { read } = utf8.encodeInto(title, space);
  return title.slice(0, read).trimEnd() + suffix;
}

export function parsePlaylistExport(raw: string): PlaylistExportFile {
  const data = JSON.parse(raw) as Partial<PlaylistExportFile>;
  if (
    data?.format !== 'truongpaper-playlists' ||
    data.version !== 1 ||
    !Array.isArray(data.playlists)
  ) {
    throw new Error('Not a TruongPaper playlist export file');
  }
  const playlists = data.playlists.filter(
    (p): p is Playlist =>
      !!p &&
      typeof p.playlistId === 'string' &&
      typeof p.name === 'string' &&
      ['photos_only', 'workshop_only', 'mixed'].includes(p.mode) &&
      !!p.name.trim() &&
      utf8.encode(p.name.trim()).length <= MAX_NAME_BYTES &&
      Number.isSafeInteger(p.intervalSeconds) &&
      p.intervalSeconds >= 0 &&
      Array.isArray(p.items) &&
      p.items.every(
        (item) =>
          item?.kind === 'photo_api_draw' ||
          (item?.kind === 'workshop' && typeof item.wallpaperId === 'string' && !!item.wallpaperId),
      ),
  );
  if (
    playlists.length !== data.playlists.length ||
    (data.presets != null && !Array.isArray(data.presets)) ||
    (data.albumSlugs != null &&
      (!Array.isArray(data.albumSlugs) ||
        data.albumSlugs.some((slug) => typeof slug !== 'string'))) ||
    (data.savedAlbums != null && !Array.isArray(data.savedAlbums))
  ) {
    throw new Error('The playlist file contains invalid entries. Nothing was imported.');
  }
  return {
    format: 'truongpaper-playlists',
    version: 1,
    exportedAt: Number(data.exportedAt ?? Date.now()),
    playlists,
    presets: data.presets ?? [],
    albumSlugs: data.albumSlugs ?? [],
    savedAlbums: data.savedAlbums ?? [],
  };
}

export const PlaylistsView: React.FC = () => {
  const loaded = useAppStore((s) => s.loaded);
  const loadFailed = useAppStore((s) => s.loadFailed);
  const monitors = useAppStore((s) => s.monitors);
  const playlists = useAppStore((s) => s.playlists);
  const shownPlaylists = useLeaving(playlists, (p) => p.playlistId);
  const settings = useAppStore((s) => s.settings);
  const savedAlbums = useAppStore((s) => s.savedAlbums);
  const presetsByWallpaper = useAppStore((s) => s.presetsByWallpaper);
  const savePlaylist = useAppStore((s) => s.savePlaylist);
  const exportPlaylistsFile = useAppStore((s) => s.exportPlaylists);
  const deletePlaylist = useAppStore((s) => s.deletePlaylist);
  const [importing, setImporting] = useState(false);

  /** Which displays currently play each playlist. */
  const usedBy = (playlistId: string) =>
    monitors
      .filter((m) => m.activeSource.kind === 'playlist' && m.activeSource.playlistId === playlistId)
      .map((m) => m.name);

  const drafts = usePlaylistDrafts((s) => s.drafts);
  const { edit, discard } = usePlaylistDrafts.getState();
  const [editingId, setEditingId] = useState<string | null>(() => Object.keys(drafts)[0] ?? null);
  const [saving, setSaving] = useState(false);
  const savedDraft = playlists.find((p) => p.playlistId === editingId);
  const draft = editingId ? (drafts[editingId] ?? savedDraft) : undefined;
  const unsaved = Object.values(drafts).filter(
    (p) => !playlists.some((s) => s.playlistId === p.playlistId),
  );
  const fileRef = useRef<HTMLInputElement | null>(null);

  const startNewPlaylist = () => {
    const playlistId = newPlaylistId();
    setEditingId(playlistId);
    edit({
      playlistId,
      name: 'New playlist',
      mode: 'mixed',
      intervalSeconds: settings?.rotationIntervalSeconds ?? 1800,
      items: [{ kind: 'photo_api_draw' }],
    });
  };

  const saveDraft = async () => {
    if (!draft || saving) return;
    setSaving(true);
    try {
      const saved = await savePlaylist(draft);
      discard(draft.playlistId, draft);
      if (!usePlaylistDrafts.getState().drafts[draft.playlistId]) {
        setEditingId((id) => (id === draft.playlistId ? null : id));
      }
      toast.success(`Saved playlist “${saved.name}”. Set it from Library.`);
    } catch (err) {
      toast.error(err);
    } finally {
      setSaving(false);
    }
  };

  const removePlaylist = async (p: Playlist) => {
    const users = usedBy(p.playlistId);
    const ok = await confirmAction(
      `Delete the playlist “${p.name}”?`,
      'Delete playlist',
      users.length
        ? `${users.join(', ')} ${users.length === 1 ? 'is' : 'are'} playing it right now.`
        : undefined,
    );
    if (!ok) return;
    try {
      await deletePlaylist(p.playlistId);
      discard(p.playlistId);
      setEditingId((id) => (id === p.playlistId ? null : id));
      toast.info(`Deleted “${p.name}”`, async () => {
        await savePlaylist(p);
      });
    } catch (err) {
      toast.error(err, 'Could not delete');
    }
  };

  const exportPlaylists = async () => {
    const referenced = new Set(
      playlists.flatMap((p) =>
        p.items.flatMap((i) => (i.kind === 'workshop' ? [i.wallpaperId] : [])),
      ),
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
      savedAlbums,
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
    } catch (err) {
      toast.error(err, 'Could not save the playlists');
    }
  };

  const importPlaylists = async (fileList: FileList | null) => {
    const file = fileList?.[0];
    if (!file || importing) return;
    setImporting(true);
    try {
      const parsed = parsePlaylistExport(await file.text());
      const reserved = new Set([
        ...useAppStore.getState().playlists.map((p) => p.playlistId),
        ...Object.keys(usePlaylistDrafts.getState().drafts),
      ]);
      const collisions = parsed.playlists.filter((p) => reserved.has(p.playlistId));
      if (collisions.length) {
        if (
          !(await confirmAction(
            'Keep existing playlists and load copies?',
            'Load copies',
            `${plural(collisions.length, 'playlist')} already in use. Your originals and unsaved edits will stay unchanged.`,
            'primary',
          ))
        )
          return;
        for (const p of collisions) {
          p.playlistId = newPlaylistId();
          p.name = copyName(p.name);
        }
      }
      const result = await invoke<{ albums: number; presets: number; skippedPresets: number }>(
        'playlist_import',
        { bundle: parsed },
      );
      const summary = `Loaded ${plural(parsed.playlists.length, 'playlist')}, ${plural(result.albums, 'album')} and ${plural(result.presets, 'preset')}.`;
      if (result.skippedPresets) {
        toast.info(
          `${summary} Skipped ${plural(result.skippedPresets, 'preset')} for unavailable wallpapers or existing presets.`,
        );
      } else toast.success(summary);
      await useAppStore
        .getState()
        .refreshAll()
        .catch((err) => toast.error(err, 'Playlists imported, but Studio could not refresh'));
    } catch (err) {
      toast.error(err);
    } finally {
      setImporting(false);
      if (fileRef.current) fileRef.current.value = '';
    }
  };

  const intervalLabel = (seconds: number) =>
    seconds === 0
      ? 'manual only'
      : `every ${ROTATION_INTERVALS.find((r) => r.seconds === seconds)?.label ?? `${seconds}s`}`;

  return (
    <div>
      <ViewHeader
        title="Playlists"
        actions={
          <>
            <button type="button" className="button" onClick={() => void exportPlaylists()}>
              <Download size={14} /> Save playlists to a file
            </button>
            <button
              type="button"
              className="button"
              disabled={importing}
              onClick={() => fileRef.current?.click()}
            >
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
        {shownPlaylists.map(({ item: p, leaving }) => {
          const users = usedBy(p.playlistId);
          return (
            <div
              key={p.playlistId}
              className={`card playlist-row row-enter${leaving ? ' is-leaving' : ''}`}
            >
              <div className="playlist-row-main">
                <div className="playlist-name">
                  {p.name}
                  {drafts[p.playlistId] && ' · Unsaved edits'}
                </div>
                <div className="view-subtitle" style={{ marginTop: 2 }}>
                  {PLAYLIST_MODE_LABEL[p.mode]} · {plural(p.items.length, 'item')} ·{' '}
                  {intervalLabel(p.intervalSeconds)}
                </div>
                <div className="view-subtitle" style={{ marginTop: 2 }}>
                  {users.length ? `Playing on: ${users.join(', ')}` : 'Not used by any display'}
                </div>
              </div>
              <button
                type="button"
                className="button"
                aria-label={`Edit ${p.name}`}
                onClick={() => setEditingId(p.playlistId)}
              >
                <Pencil size={13} /> Edit
              </button>
              <button
                type="button"
                className="button button-quiet"
                aria-label={`Delete ${p.name}`}
                onClick={() => void removePlaylist(p)}
              >
                <Trash2 size={13} /> Delete
              </button>
            </div>
          );
        })}
        {unsaved
          .filter((p) => p.playlistId !== editingId)
          .map((p) => (
            <button
              key={p.playlistId}
              type="button"
              className="button"
              onClick={() => setEditingId(p.playlistId)}
            >
              Continue editing {p.name || 'untitled playlist'}
            </button>
          ))}
        {playlists.length === 0 &&
          !draft &&
          !loaded &&
          (loadFailed ? (
            <div className="view-loading" role="status">
              Could not load your playlists. Use Retry above.
            </div>
          ) : (
            <SkeletonList rows={4} label="Loading your playlists" />
          ))}
        {playlists.length === 0 && !draft && loaded && (
          <div className="empty-state" role="status">
            No playlists yet.
            <div className="empty-actions">
              <button type="button" className="button button-primary" onClick={startNewPlaylist}>
                Create your first playlist
              </button>
            </div>
          </div>
        )}
        {!draft && playlists.length > 0 && (
          <button
            type="button"
            className="button"
            style={{ alignSelf: 'flex-start' }}
            onClick={startNewPlaylist}
          >
            <Plus size={14} /> New playlist
          </button>
        )}
      </div>

      {draft && (
        <div className="card" style={{ padding: 16, marginTop: 12 }}>
          <PlaylistEditor
            key={draft.playlistId}
            value={draft}
            onChange={(next) => {
              if (savedDraft && JSON.stringify(next) === JSON.stringify(savedDraft))
                discard(next.playlistId);
              else edit(next);
            }}
          />
          <div style={{ display: 'flex', gap: 8, marginTop: 14 }}>
            <button
              type="button"
              className="button button-primary"
              disabled={saving || !playlistIsValid(draft)}
              onClick={() => void saveDraft()}
            >
              <Save size={14} /> Save playlist
            </button>
            <button
              type="button"
              className="button"
              disabled={saving}
              onClick={() => {
                discard(draft.playlistId);
                setEditingId(null);
              }}
            >
              Cancel
            </button>
          </div>
        </div>
      )}
    </div>
  );
};
