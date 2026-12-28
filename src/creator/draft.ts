import { invoke } from '@tauri-apps/api/core';
import type { Project } from './model';

const key = 'truongpaper.creator.draft.v1';
export type Draft = { wallpaperId: string; project: Project; updated: number; create?: boolean };

// One Studio window edits one project. Never trust a stored directory or a URL.
// Reopening goes through the managed project validator in the native host.
export function readDraft(): Draft | null {
  try {
    const data = JSON.parse(localStorage.getItem(key) ?? 'null');
    if (
      data &&
      /^local:creator-[a-f0-9]{32}$/.test(data.wallpaperId) &&
      data.project?.version === 1 &&
      typeof data.project.title === 'string' &&
      Number.isFinite(data.updated)
    )
      return data;
  } catch {
    /* Unavailable web storage must not block Studio startup. */
  }
  return null;
}

export function writeDraft(wallpaperId: string, project: Project, create = false) {
  try {
    localStorage.setItem(
      key,
      JSON.stringify({ wallpaperId, project, create, updated: Date.now() }),
    );
    return true;
  } catch {
    return false;
  }
}

// An undo can still use removed media until the editor closes. Keep only
// filenames here, so quitting without Back can finish cleanup on next launch.
const cleanupKey = 'truongpaper.creator.unused.v1';
function pendingMedia(): Record<string, string[]> {
  try {
    const data = JSON.parse(localStorage.getItem(cleanupKey) ?? '{}');
    return Object.fromEntries(
      Object.entries(data as Record<string, string[]>).filter(
        ([id, names]) =>
          /^local:creator-[a-f0-9]{32}$/.test(id) &&
          Array.isArray(names) &&
          names.every((s) => typeof s === 'string'),
      ),
    );
  } catch {
    return {};
  }
}
function storeMedia(queue: Record<string, string[]>) {
  try {
    if (Object.keys(queue).length) localStorage.setItem(cleanupKey, JSON.stringify(queue));
    else localStorage.removeItem(cleanupKey);
  } catch {
    // Back still passes its own candidates when local storage is unavailable.
  }
}
export function rememberRemoved(id: string, before: Project, after: Project) {
  const retained = new Set(after.layers.map((layer) => layer.asset));
  const removed = before.layers.flatMap(({ asset }) =>
    asset && !retained.has(asset) ? [asset] : [],
  );
  if (!removed.length) return;
  const queue = pendingMedia();
  queue[id] = [...new Set([...(queue[id] ?? []), ...removed])];
  storeMedia(queue);
}

// Called only at session end or cold start. The host rechecks the committed
// document, which may also reference assets restored by Undo or Discard.
export async function releaseUnused(id: string, candidates: Set<string>) {
  const pending = pendingMedia();
  const names = new Set([...(pending[id] ?? []), ...candidates]);
  if (!names.size) return;
  pending[id] = [...names];
  storeMedia(pending);
  await invoke('creator_release_media', { wallpaperId: id, candidates: [...names] });
  const remaining = pendingMedia();
  remaining[id] = (remaining[id] ?? []).filter((name) => !names.has(name));
  if (!remaining[id].length) delete remaining[id];
  storeMedia(remaining);
}

let draining = false;
export async function drainCreatorMedia() {
  if (draining) return;
  draining = true;
  try {
    // Do not clean up a recoverable draft until the user decides its fate.
    for (const id of Object.keys(pendingMedia())) {
      if (readDraft()?.wallpaperId === id) continue;
      await releaseUnused(id, new Set()).catch(() => {
        // Keep the queue intact for a retry if a media player still owns the file.
      });
    }
  } finally {
    draining = false;
  }
}
export function clearDraft(wallpaperId: string) {
  try {
    if (readDraft()?.wallpaperId === wallpaperId) localStorage.removeItem(key);
  } catch {
    /* Native save remains the source of truth. */
  }
}
