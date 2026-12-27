import { create } from 'zustand';
import type { Playlist } from '../types/ipc';

const DRAFT_KEY = 'truongpaper.playlistDrafts';

// Keep edits outside either editor. Studio unmounts hidden views to release memory.
function readDrafts(): Record<string, Playlist> {
  try {
    const saved: Playlist[] = JSON.parse(localStorage.getItem(DRAFT_KEY) ?? '[]');
    return Object.fromEntries(
      saved
        .filter(
          (p) =>
            p &&
            typeof p.playlistId === 'string' &&
            typeof p.name === 'string' &&
            Array.isArray(p.items) &&
            p.items.every((item) => item?.kind),
        )
        .map((p) => [p.playlistId, p]),
    );
  } catch {
    return {};
  }
}

interface Drafts {
  drafts: Record<string, Playlist>;
  edit: (draft: Playlist) => void;
  discard: (id: string, expected?: Playlist) => void;
}

export const usePlaylistDrafts = create<Drafts>((set) => ({
  drafts: readDrafts(),
  edit: (draft) =>
    set((state) => {
      const drafts = { ...state.drafts };
      delete drafts[draft.playlistId];
      return { drafts: { [draft.playlistId]: draft, ...drafts } };
    }),
  discard: (id, expected) =>
    set((state) => {
      if (expected && state.drafts[id] !== expected) return state;
      const drafts = { ...state.drafts };
      delete drafts[id];
      return { drafts };
    }),
}));

usePlaylistDrafts.subscribe(({ drafts }) => {
  try {
    if (Object.keys(drafts).length)
      localStorage.setItem(DRAFT_KEY, JSON.stringify(Object.values(drafts)));
    else localStorage.removeItem(DRAFT_KEY);
  } catch {
    // With persistent storage unavailable the draft still survives navigation and hiding.
  }
});

export function removeWallpaperFromDrafts(wallpaperId: string) {
  const { drafts, edit } = usePlaylistDrafts.getState();
  for (const draft of Object.values(drafts)) {
    const items = draft.items.filter((i) => i.kind !== 'workshop' || i.wallpaperId !== wallpaperId);
    if (items.length !== draft.items.length) edit({ ...draft, items });
  }
}
