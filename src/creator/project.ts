import { convertFileSrc, invoke } from '@tauri-apps/api/core';
import { useCallback, useEffect, useRef, useState, type RefObject } from 'react';
import type { WallpaperItem } from '../types/ipc';
import { useAppStore, errorMessage } from '../store/useAppStore';
import { toast } from '../store/feedback';
import { writeDraft, clearDraft, releaseUnused, rememberRemoved, type Draft } from './draft';
import { MAX_LAYERS, newId, readProject, type Project } from './model';
import type { Painter } from './runtime';

export interface Report {
  editable: number;
  notes: string[];
}
export interface Session {
  wallpaperId: string;
  installDir: string;
  project: Project;
  saved: boolean;
  create?: boolean;
  missing?: string[];
  tutorial?: boolean;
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
  try {
    return { ...result, project: readProject(result.project), saved: !copy && isManaged(item) };
  } catch (error) {
    if (copy && result.wallpaperId !== item.wallpaperId) await abandonCopy(result);
    throw error;
  }
}

export async function abandonCopy(session: Session) {
  const layers = session.project?.layers;
  if (!Array.isArray(layers)) return;
  const names = new Set(layers.flatMap((layer) => (layer?.asset ? [layer.asset] : [])));
  if (names.size) return releaseMedia(session.wallpaperId, names);
  // The native import already created a folder for text-only projects too.
  await invoke('creator_release_media', { wallpaperId: session.wallpaperId, candidates: [] }).catch(
    (e) => toast.error(e, 'Unused project copy could not be removed'),
  );
}

export async function recoverDraft(draft: Draft): Promise<Session> {
  const result = await invoke<Session>('creator_open', {
    wallpaperId: draft.wallpaperId,
    copy: false,
    draft: readProject(draft.project),
    create: draft.create ?? true,
  });
  return {
    ...result,
    project: readProject(result.project),
    saved: false,
    create: draft.create ?? true,
  };
}

export function missingMedia(doc: Project, files?: string[]) {
  return files?.filter((name) => doc.layers.some((l) => l.asset === name)) ?? [];
}

// Probe the managed copy in the same webview as the canvas. A successful file
// copy says nothing about codec support, and an audio-only clip has no frame.
export async function checkReplacement(dir: string, asset: string, kind: 'image' | 'video') {
  const url = convertFileSrc(dir + '/assets/' + asset);
  const media = kind === 'video' ? document.createElement('video') : new Image();
  media.crossOrigin = 'anonymous';
  let timer: number | undefined;
  try {
    await new Promise<void>((resolve, reject) => {
      const fail = () =>
        reject(new Error(`Cannot decode this ${kind}. Try another file or format.`));
      timer = window.setTimeout(fail, 15000);
      if (media instanceof HTMLVideoElement) {
        media.muted = true;
        media.playsInline = true;
        media.preload = 'auto';
        media.onerror = fail;
        media.onloadeddata = () =>
          media.videoWidth && media.videoHeight && media.readyState >= 2 ? resolve() : fail();
        media.src = url;
      } else {
        media.src = url;
        void media.decode().then(resolve, fail);
      }
    });
  } finally {
    window.clearTimeout(timer);
    media.removeAttribute('src');
    if (media instanceof HTMLVideoElement) {
      media.onerror = media.onloadeddata = null;
      media.load();
    }
  }
}

// The host checks candidates against the last committed document. This matters
// on discard, when an earlier autosave may already have used a new copy.
export async function releaseMedia(wallpaperId: string, candidates: Set<string>) {
  await releaseUnused(wallpaperId, candidates).catch((e) =>
    toast.error(e, 'Unused media could not be removed'),
  );
}

export function thumbnail(
  canvas: HTMLCanvasElement | null,
  full?: { project: Project; painter: Painter; time: number },
): number[] | null {
  if (!canvas?.width || !canvas.height) return null;
  const copy = document.createElement('canvas');
  const { width, height } = full?.project ?? canvas;
  const scale = Math.min(1, 512 / Math.max(width, height));
  copy.width = Math.max(1, Math.round(width * scale));
  copy.height = Math.max(1, Math.round(height * scale));
  try {
    const ctx = copy.getContext('2d');
    if (!ctx) return null;
    if (full) full.painter.draw(full.project, full.time, { output: copy });
    else ctx.drawImage(canvas, 0, 0, copy.width, copy.height);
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
export function useProject(
  session: Session,
  canvas: RefObject<HTMLCanvasElement | null>,
  posters: Record<string, string>,
) {
  const painter = useRef<Painter | null>(null);
  const fullPreviewTime = useRef<number | null>(null);
  const [history] = useState(() => new History(session.project));
  const [doc, setDoc] = useState(session.project);
  const [missingFiles, setMissingFiles] = useState(session.missing);
  const [error, setError] = useState('');
  const [saving, setSaving] = useState(false);
  const [saved, setSaved] = useState({
    project: session.saved ? session.project : null,
    dir: session.installDir,
  });
  const written = useRef(saved);
  const canCreate = useRef(session.create ?? !session.saved);
  const leaving = useRef(false);
  const inFlight = useRef<Promise<string> | null>(null);
  const saveTimer = useRef<number | undefined>(undefined);
  const [backupFailed, setBackupFailed] = useState(false);
  const draftTimer = useRef<number | undefined>(undefined);
  const checkpoint = useCallback(() => {
    window.clearTimeout(draftTimer.current);
    draftTimer.current = undefined;
    if (history.doc === written.current.project && !inFlight.current) {
      clearDraft(session.wallpaperId);
      return;
    }
    setBackupFailed(!writeDraft(session.wallpaperId, history.doc, canCreate.current));
  }, [history, session.wallpaperId]);
  const change = useCallback(
    (fn: (p: Project) => Project, group?: string) => {
      if (leaving.current) return;
      const next = fn(history.doc);
      if (next === history.doc) return;
      if (next.layers.length > MAX_LAYERS) {
        toast.error('This wallpaper has reached the layer limit.');
        return;
      }
      if (!group?.startsWith('drag:')) rememberRemoved(session.wallpaperId, history.doc, next);
      history.edit(next, group);
      setDoc(next);
      // Avoid serializing a large project for every pixel of a drag.
      if (group?.startsWith('drag:')) {
        draftTimer.current ??= window.setTimeout(checkpoint, 100);
      } else checkpoint();
    },
    [history, checkpoint, session.wallpaperId],
  );
  const step = useCallback(
    (redo = false) => {
      if (leaving.current) return;
      const before = history.doc;
      history.step(redo);
      rememberRemoved(session.wallpaperId, before, history.doc);
      setDoc(history.doc);
      checkpoint();
    },
    [history, checkpoint, session.wallpaperId],
  );
  const flush = useCallback(async () => {
    // A manual save supersedes the pending debounce. Never let an old timer
    // silently retry a failed write while the user is reading its error.
    window.clearTimeout(saveTimer.current);
    if (inFlight.current) return inFlight.current;
    if (written.current.project === history.doc) return written.current.dir;
    setSaving(true);
    setError('');
    const write = async () => {
      while (written.current.project !== history.doc) {
        const project = history.doc;
        if (missingMedia(project, missingFiles).length)
          throw new Error('Relink or remove missing media before saving.');
        const item = await invoke<WallpaperItem>('creator_save', {
          wallpaperId: session.wallpaperId,
          create: canCreate.current,
          project: { ...project, title: project.title.trim() || 'Untitled wallpaper' },
          preview: thumbnail(
            canvas.current,
            fullPreviewTime.current !== null && painter.current
              ? { project, painter: painter.current, time: fullPreviewTime.current }
              : undefined,
          ),
        });
        useAppStore.setState((state) => ({
          wallpapers: state.wallpapers.some((w) => w.wallpaperId === item.wallpaperId)
            ? state.wallpapers.map((w) => (w.wallpaperId === item.wallpaperId ? item : w))
            : [item, ...state.wallpapers],
        }));
        written.current = { project, dir: item.installDir };
        canCreate.current = false;
        setSaved(written.current);
        if (history.doc === project) {
          window.clearTimeout(draftTimer.current);
          draftTimer.current = undefined;
          clearDraft(session.wallpaperId);
          setBackupFailed(false);
        }
      }
      // An import can start before the first save has rerendered the editor.
      return written.current.dir;
    };
    inFlight.current = write()
      .catch(async (err) => {
        // Media can disappear after opening (for instance a synced folder).
        // Ask the host to check the current snapshot, including unsaved layers.
        if (
          history.doc.layers.some((l) => l.asset) &&
          !missingMedia(history.doc, missingFiles).length
        ) {
          const check = await invoke<Session>('creator_open', {
            wallpaperId: session.wallpaperId,
            copy: false,
            draft: history.doc,
            create: canCreate.current,
          }).catch(() => null);
          if (check?.missing?.length)
            setMissingFiles((old) => [...new Set([...(old ?? []), ...check.missing!])]);
        }
        setError(errorMessage(err));
        throw err;
      })
      .finally(() => {
        inFlight.current = null;
        setSaving(false);
      });
    return inFlight.current;
  }, [history, session.wallpaperId, missingFiles, canvas]);
  // A copied video may decode after the first autosave. Keep its recovery draft
  // immediately, but give the first thumbnail a chance to include the actual frame.
  const waitingForPoster =
    !saved.project &&
    !backupFailed &&
    doc === session.project &&
    session.create === undefined &&
    doc.layers.some((l) => !l.hidden && l.kind === 'video' && l.asset && !posters[l.asset]);
  useEffect(() => {
    if (leaving.current || doc === written.current.project || inFlight.current) return;
    if (!written.current.project && draftTimer.current === undefined) checkpoint();
    if (missingMedia(doc, missingFiles).length) return;
    saveTimer.current = window.setTimeout(
      () => {
        if (!leaving.current) void flush().catch(() => {});
      },
      waitingForPoster ? 3000 : written.current.project && !backupFailed ? 650 : 80,
    );
    return () => window.clearTimeout(saveTimer.current);
  }, [doc, flush, checkpoint, missingFiles, backupFailed, waitingForPoster]);
  useEffect(() => {
    const persist = () => {
      if (leaving.current) return;
      checkpoint();
      void flush().catch(() => {});
    };
    const visibility = () => {
      if (document.hidden) persist();
    };
    const unwatch = useAppStore.subscribe((next, previous) => {
      if (previous.studioVisible && !next.studioVisible) persist();
    });
    document.addEventListener('visibilitychange', visibility);
    window.addEventListener('pagehide', persist);
    return () => {
      unwatch();
      window.clearTimeout(draftTimer.current);
      document.removeEventListener('visibilitychange', visibility);
      window.removeEventListener('pagehide', persist);
    };
  }, [flush, checkpoint]);
  const discard = () => {
    window.clearTimeout(saveTimer.current);
    window.clearTimeout(draftTimer.current);
    clearDraft(session.wallpaperId);
  };
  return {
    doc,
    current: () => history.doc,
    leaving,
    missingFiles,
    painter,
    fullPreviewTime,
    backupFailed,
    discard,
    change,
    step,
    canUndo: history.past.length > 0,
    canRedo: history.future.length > 0,
    dir: saved.dir,
    error: doc === saved.project ? '' : error,
    flush,
    saving,
    dirty: doc !== saved.project,
  };
}
