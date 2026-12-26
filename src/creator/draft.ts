import type { Project } from './model';

const key = 'truongpaper.creator.draft.v1';
export type Draft = { wallpaperId: string; project: Project; updated: number };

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

export function writeDraft(wallpaperId: string, project: Project) {
  try {
    localStorage.setItem(key, JSON.stringify({ wallpaperId, project, updated: Date.now() }));
    return true;
  } catch {
    return false;
  }
}
export function clearDraft(wallpaperId: string) {
  try {
    if (readDraft()?.wallpaperId === wallpaperId) localStorage.removeItem(key);
  } catch {
    /* Native save remains the source of truth. */
  }
}
