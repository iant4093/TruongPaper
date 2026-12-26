import { invoke } from '@tauri-apps/api/core';
import { useCallback, useEffect, useRef, useState, type RefObject } from 'react';
import type { WallpaperItem } from '../types/ipc';
import { useAppStore, errorMessage } from '../store/useAppStore';
import { newId, readProject, type Project } from './model';

export interface Report {
  editable: number;
  notes: string[];
}
export interface Session {
  wallpaperId: string;
  installDir: string;
  project: Project;
  saved: boolean;
}
export const isManaged = (item: WallpaperItem) =>
  item.projectJson.truongpaper?.version === 1 &&
  /^local:creator-[a-f0-9]{32}$/.test(item.wallpaperId);
export const isEditable = (item: WallpaperItem) =>
  item.type === 'scene' || item.type === 'video' || item.projectJson.truongpaper?.version === 1;
export const fresh = (project: Project): Session => ({
  wallpaperId: 'local:creator-' + newId(16),
  installDir: '',
  project,
  saved: false,
});
export async function openProject(item: WallpaperItem, copy = false) {
  const result = await invoke<Session & { report: Report }>('creator_open', {
    wallpaperId: item.wallpaperId,
    copy,
  });
  return { ...result, project: readProject(result.project), saved: !copy && isManaged(item) };
}

export function thumbnail(canvas: HTMLCanvasElement | null): number[] | null {
  if (!canvas?.width || !canvas.height) return null;
  const copy = document.createElement('canvas');
  const scale = Math.min(1, 512 / Math.max(canvas.width, canvas.height));
  copy.width = Math.max(1, Math.round(canvas.width * scale));
  copy.height = Math.max(1, Math.round(canvas.height * scale));
  try {
    const ctx = copy.getContext('2d');
    if (!ctx) return null;
    ctx.drawImage(canvas, 0, 0, copy.width, copy.height);
    const jpg = copy.toDataURL('image/jpeg', 0.86);
    if (!jpg.startsWith('data:image/jpeg;base64,')) return null;
    return Array.from(atob(jpg.split(',')[1]), (c) => c.charCodeAt(0));
  } catch {
    // Keep the last thumbnail if a platform codec cannot export a video frame.
    return null;
  }
}

export class History {
  readonly past: Project[] = [];
  readonly future: Project[] = [];
  private last = '';
  private stamp = 0;
  constructor(public doc: Project) {}
  edit(next: Project, group?: string) {
    if (this.doc === next) return;
    const now = performance.now();
    if (!group || this.last !== group || (!group.startsWith('drag:') && now - this.stamp > 650)) {
      this.past.push(this.doc);
      if (this.past.length > 60) this.past.shift();
    }
    this.future.length = 0;
    this.last = group ?? '';
    this.stamp = now;
    this.doc = next;
  }
  step(redo: boolean) {
    const doc = (redo ? this.future : this.past).pop();
    if (doc) {
      (redo ? this.past : this.future).push(this.doc);
      this.doc = doc;
      this.last = '';
    }
  }
}

/** At most one save in flight. If another change lands during the IPC, write the newest
 * snapshot next. Apply, export and leaving the workspace all wait for that last write. */
export function useProject(session: Session, canvas: RefObject<HTMLCanvasElement | null>) {
  const [history] = useState(() => new History(session.project));
  const [doc, setDoc] = useState(session.project);
  const [dir, setDir] = useState(session.installDir);
  const [error, setError] = useState('');
  const [saving, setSaving] = useState(false);
  const [saved, setSaved] = useState(session.saved ? session.project : null);
  const written = useRef(saved);
  const inFlight = useRef<Promise<void> | null>(null);
  const saveTimer = useRef<number | undefined>(undefined);
  const change = useCallback(
    (fn: (p: Project) => Project, group?: string) => {
      history.edit(fn(history.doc), group);
      setDoc(history.doc);
    },
    [history],
  );
  const step = useCallback(
    (redo = false) => {
      history.step(redo);
      setDoc(history.doc);
    },
    [history],
  );
  const flush = useCallback(async () => {
    // A manual save supersedes the pending debounce. Never let an old timer
    // silently retry a failed write while the user is reading its error.
    window.clearTimeout(saveTimer.current);
    if (inFlight.current) return inFlight.current;
    if (written.current === history.doc) return;
    setSaving(true);
    setError('');
    const write = async () => {
      while (written.current !== history.doc) {
        const project = history.doc;
        const item = await invoke<WallpaperItem>('creator_save', {
          wallpaperId: session.wallpaperId,
          project: { ...project, title: project.title.trim() || 'Untitled wallpaper' },
          preview: thumbnail(canvas.current),
        });
        useAppStore.setState((state) => ({
          wallpapers: state.wallpapers.some((w) => w.wallpaperId === item.wallpaperId)
            ? state.wallpapers.map((w) => (w.wallpaperId === item.wallpaperId ? item : w))
            : [item, ...state.wallpapers],
        }));
        written.current = project;
        setSaved(project);
        setDir(item.installDir);
      }
    };
    inFlight.current = write()
      .catch((err) => {
        setError(errorMessage(err));
        throw err;
      })
      .finally(() => {
        inFlight.current = null;
        setSaving(false);
      });
    return inFlight.current;
  }, [history, session.wallpaperId, canvas]);
  useEffect(() => {
    if (doc === written.current || inFlight.current) return;
    saveTimer.current = window.setTimeout(
      () => void flush().catch(() => {}),
      written.current ? 650 : 80,
    );
    return () => window.clearTimeout(saveTimer.current);
  }, [doc, flush]);
  useEffect(() => {
    const persist = () => {
      void flush().catch(() => {});
    };
    const visibility = () => {
      if (document.hidden) persist();
    };
    document.addEventListener('visibilitychange', visibility);
    window.addEventListener('pagehide', persist);
    return () => {
      document.removeEventListener('visibilitychange', visibility);
      window.removeEventListener('pagehide', persist);
    };
  }, [flush]);
  return {
    doc,
    change,
    step,
    canUndo: history.past.length > 0,
    canRedo: history.future.length > 0,
    dir,
    error: doc === saved ? '' : error,
    flush,
    saving,
    dirty: doc !== saved,
  };
}
