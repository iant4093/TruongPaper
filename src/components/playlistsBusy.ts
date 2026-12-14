// Saving/importing/deleting flags for playlists, in a module-level registry
// held as an external store. Both hosts that write playlists consult it: the
// Playlists view (which unmounts on a tab switch, so per-instance useState
// would reset the flags mid-flight) and the details drawer's playlist panel
// (SourceDetails), whose delete must not race a save/import started from the
// view — and vice versa. Kept in its own module so neither host has to import
// the other's (lazily loaded) view module to share the registry.
import { useSyncExternalStore } from 'react';

export interface PlaylistsBusyState { savingDraft: boolean; importingPlaylists: boolean; deletingPlaylist: boolean }
let playlistsBusyState: PlaylistsBusyState = { savingDraft: false, importingPlaylists: false, deletingPlaylist: false };
const playlistsBusyListeners = new Set<() => void>();
const subscribePlaylistsBusy = (listener: () => void): (() => void) => {
  playlistsBusyListeners.add(listener);
  return () => { playlistsBusyListeners.delete(listener); };
};
const getPlaylistsBusySnapshot = (): PlaylistsBusyState => playlistsBusyState;
export const setPlaylistsBusy = (patch: Partial<PlaylistsBusyState>): void => {
  playlistsBusyState = { ...playlistsBusyState, ...patch };
  // Per-listener guard: one throwing subscriber must not break the others
  // (or escape into the write that triggered the notification).
  playlistsBusyListeners.forEach((listener) => { try { listener(); } catch { /* guarded */ } });
};
/** Synchronous snapshot for re-entry guards that must tell the individual
 *  flags apart (e.g. PresetBar's busy-by-others recheck, where its own claim
 *  holds `savingDraft` but never the import/delete flags). */
export const getPlaylistsBusyState = (): PlaylistsBusyState => playlistsBusyState;
/** Synchronous read for re-entry guards in async completions. */
export const isAnyPlaylistsBusy = (): boolean =>
  playlistsBusyState.savingDraft || playlistsBusyState.importingPlaylists || playlistsBusyState.deletingPlaylist;
export const usePlaylistsBusy = (): PlaylistsBusyState =>
  useSyncExternalStore(subscribePlaylistsBusy, getPlaylistsBusySnapshot, getPlaylistsBusySnapshot);
