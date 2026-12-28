import { useCallback, useEffect, useLayoutEffect, useRef, useState } from 'react';
import { invoke } from '@tauri-apps/api/core';
import { open } from '@tauri-apps/plugin-dialog';
import {
  ArrowLeft,
  ArrowUpRight,
  CheckCircle2,
  GraduationCap,
  ChevronRight,
  Copy,
  FolderOpen,
  Import,
  ListChecks,
  Plus,
  Search,
} from 'lucide-react';
import type { WallpaperItem } from '../types/ipc';
import { useAppStore, errorMessage } from '../store/useAppStore';
import { confirmAction, toast } from '../store/feedback';
import { clearDraft, readDraft } from './draft';
import { Dialog } from './Dialog';
import { wallpaperPreviewSrc } from '../lib/paperFormat';
import { Thumb } from '../components/Thumb';
import { templates } from './templates';
import { blank, type Project } from './model';
import { createPainter } from './runtime';
import {
  abandonCopy,
  recoverDraft,
  releaseMedia,
  fresh,
  isManaged,
  isEditable,
  openProject,
  type Report,
  type Session,
} from './project';
import { Editor } from './Editor';
import './creator.css';
import './workspace.css';

function Artwork({ create }: { create: () => Project }) {
  const ref = useRef<HTMLCanvasElement>(null);
  useEffect(() => {
    if (!ref.current) return;
    const painter = createPainter(ref.current);
    painter.draw(create(), 0);
    return () => painter.dispose();
  }, [create]);
  return <canvas width={640} height={360} aria-hidden="true" ref={ref} />;
}

function Compatibility({
  item,
  busy,
  back,
  accept,
  close,
}: {
  item: WallpaperItem;
  busy: boolean;
  back?: () => void;
  accept: () => void;
  close: () => void;
}) {
  const [report, setReport] = useState<Report | null>(null);
  const [error, setError] = useState('');
  const playback = useAppStore((s) => s.diagnosticsByWallpaper[item.wallpaperId]);
  useEffect(() => {
    let active = true;
    invoke<Report>('creator_report', { wallpaperId: item.wallpaperId })
      .then((result) => {
        if (active) setReport(result);
      })
      .catch((e) => {
        if (active) setError(errorMessage(e));
      });
    return () => {
      active = false;
    };
  }, [item.wallpaperId]);
  const canImport = report && (report.editable > 0 || item.projectJson.truongpaper?.version === 1);
  return (
    <Dialog title="Compatibility report" close={close}>
      <div className="cr-source">
        <Thumb src={wallpaperPreviewSrc(item)} alt="" height={52} />
        <div>
          <strong>{item.title}</strong>
          <small>{item.type} wallpaper</small>
        </div>
      </div>
      <div className="cr-report">
        {playback?.length ? (
          <>
            <h4>Playback in TruongPaper</h4>
            <ul>
              {playback.map((note, i) => (
                <li key={i}>{note}</li>
              ))}
            </ul>
          </>
        ) : null}
        {error ? (
          <p role="alert">{error}</p>
        ) : !report ? (
          <p role="status">Checking layers and media…</p>
        ) : (
          <>
            <h4>
              {canImport ? <CheckCircle2 size={16} /> : <ListChecks size={16} />} {report.editable}{' '}
              editable {report.editable === 1 ? 'layer' : 'layers'}
            </h4>
            {canImport && <p>Creator makes a local copy. Your original stays in the Library.</p>}
            {report.notes.length > 0 && (
              <>
                <h4>Conversion details</h4>
                <ul>
                  {report.notes.map((note, i) => (
                    <li key={i}>{note}</li>
                  ))}
                </ul>
              </>
            )}
          </>
        )}
      </div>
      <footer>
        {back && (
          <button className="button" onClick={back} disabled={busy}>
            <ArrowLeft size={14} />
            Library
          </button>
        )}
        <button className="button" onClick={close} disabled={busy}>
          Close
        </button>
        {canImport && (
          <button className="button button-primary" onClick={accept} disabled={busy}>
            {busy ? 'Copying layers…' : 'Open a copy'}
          </button>
        )}
      </footer>
    </Dialog>
  );
}

export function CreatorView({
  request,
  onConsumed,
  onEditing,
  onOpening,
}: {
  request: string | null;
  onConsumed: () => void;
  onEditing: (editing: boolean) => void;
  onOpening?: (opening: boolean) => void;
}) {
  const library = useAppStore((s) => s.wallpapers);
  const removing = useAppStore((s) => s.removingWallpaperIds);
  const [draft, setDraft] = useState(readDraft);
  const [session, setSession] = useState<Session | null>(null);
  const [picker, setPicker] = useState(false);
  const [search, setSearch] = useState('');
  const [source, setSource] = useState<WallpaperItem | null>(null);
  const [busy, setBusy] = useState(false);
  const opening = useRef(false);
  const mounted = useRef(false);
  useLayoutEffect(() => {
    mounted.current = true;
    return () => {
      mounted.current = false;
    };
  }, []);
  useLayoutEffect(() => {
    onOpening?.(busy);
    return () => {
      if (busy) onOpening?.(false);
    };
  }, [busy, onOpening]);
  const projects = library.filter(isManaged);
  // An import can finish after the user has navigated away. Only a mounted
  // workspace should be able to hide Studio's navigation.
  useLayoutEffect(() => {
    if (!session) return;
    onEditing(true);
    return () => onEditing(false);
  }, [session, onEditing]);
  const begin = useCallback((s: Session) => {
    setPicker(false);
    setSource(null);
    setSearch('');
    setSession(s);
  }, []);
  const edit = useCallback(
    async (item: WallpaperItem, copy = false) => {
      if (session || opening.current || removing.includes(item.wallpaperId)) return;
      opening.current = true;
      setBusy(true);
      try {
        const result = await openProject(item, copy);
        if (
          !mounted.current ||
          useAppStore.getState().removingWallpaperIds.includes(item.wallpaperId)
        ) {
          if (copy) await abandonCopy(result);
          return;
        }
        begin(result);
      } catch (e) {
        toast.error(e, 'Could not open project');
      } finally {
        opening.current = false;
        setBusy(false);
      }
    },
    [begin, removing, session],
  );
  const handled = useRef<string | null>(null);
  useEffect(() => {
    if (!request || draft) {
      handled.current = null;
      return;
    }
    if (handled.current === request) return;
    // Never hand another document to a mounted editor, even if a request
    // was queued by a dialog before the first open finished.
    if (session || busy || opening.current || removing.includes(request)) {
      handled.current = request;
      onConsumed();
      return;
    }
    const item = library.find((w) => w.wallpaperId === request);
    if (!item) return;
    handled.current = request;
    onConsumed();
    if (isManaged(item)) void edit(item);
    else setSource(item);
  }, [request, library, onConsumed, edit, draft, busy, session, removing]);
  const fromFolder = async () => {
    setBusy(true);
    try {
      const path = await open({
        directory: true,
        multiple: false,
        title: 'Choose a wallpaper folder containing project.json',
      });
      if (path) setSource(await useAppStore.getState().importLocalWallpaper(path));
    } catch (e) {
      toast.error(e, 'Could not import wallpaper');
    } finally {
      setBusy(false);
    }
  };
  const close = () => {
    if (!busy) {
      setPicker(false);
      setSource(null);
      setSearch('');
    }
  };
  const entries = library.filter(
    (w) => !isManaged(w) && w.title.toLowerCase().includes(search.trim().toLowerCase()),
  );
  if (draft)
    return (
      <div className="cr-gallery">
        <div className="cr-recover">
          <h2>Recover your last edit?</h2>
          <p>
            Creator found unsaved changes to{' '}
            <strong>{draft.project.title || 'Untitled wallpaper'}</strong> from{' '}
            {new Date(draft.updated).toLocaleString()}. Recovering reopens the project and resumes
            autosave.
          </p>
          <div className="view-actions">
            <button
              disabled={busy}
              className="button"
              onClick={async () => {
                if (
                  !(await confirmAction(
                    'Discard recovery copy?',
                    'Discard changes',
                    'Your last saved version stays in the Library.',
                  ))
                )
                  return;
                clearDraft(draft.wallpaperId);
                setDraft(null);
                const candidates = new Set<string>();
                if (Array.isArray(draft.project.layers)) {
                  for (const layer of draft.project.layers)
                    if (typeof layer?.asset === 'string') candidates.add(layer.asset);
                }
                await releaseMedia(draft.wallpaperId, candidates);
              }}
            >
              Discard edits
            </button>
            <button
              disabled={busy}
              className="button button-primary"
              onClick={async () => {
                setBusy(true);
                try {
                  const session = await recoverDraft(draft);
                  if (request) onConsumed();
                  setDraft(null);
                  begin(session);
                } catch (e) {
                  toast.error(e, 'Could not recover project');
                } finally {
                  setBusy(false);
                }
              }}
            >
              Recover project
            </button>
          </div>
        </div>
      </div>
    );
  if (session)
    return <Editor key={session.wallpaperId} session={session} exit={() => setSession(null)} />;
  return (
    <div className="cr-gallery">
      <div className="view-header">
        <div>
          <h2>Creator</h2>
          <div className="view-subtitle">
            Build a live wallpaper from scratch or start with a preset.
          </div>
        </div>
        <div className="view-actions">
          <button
            className="button"
            disabled={busy}
            onClick={() => begin({ ...fresh(blank('My first animation')), tutorial: true })}
          >
            <GraduationCap size={16} /> Guided tour
          </button>
          <button className="button" disabled={busy} onClick={() => setPicker(true)}>
            <Import size={15} />
            Import
          </button>
          <button
            className="button button-primary"
            disabled={busy}
            onClick={() => begin(fresh(blank()))}
          >
            <Plus size={16} />
            New wallpaper
          </button>
        </div>
      </div>
      <h3>Starter presets</h3>
      <div className="cr-presets">
        {templates.map((t) => (
          <button key={t.name} disabled={busy} onClick={() => begin(fresh(t.create()))}>
            <Artwork create={t.create} />
            <span>
              <strong>{t.name}</strong>
              <small>{t.description}</small>
            </span>
            <ArrowUpRight size={16} />
          </button>
        ))}
      </div>
      <h3>Your projects</h3>
      {busy && !picker && !source && <p role="status">Opening project…</p>}
      {projects.length > 0 ? (
        <div className="cr-projects">
          {projects.map((item) => (
            <div key={item.wallpaperId}>
              <button
                disabled={busy || removing.includes(item.wallpaperId)}
                onClick={() => void edit(item)}
              >
                <Thumb src={wallpaperPreviewSrc(item)} alt="" height="auto" />
                <strong>{item.title}</strong>
              </button>
              <button
                className="cr-icon"
                title="Duplicate as a new project"
                aria-label={'Duplicate ' + item.title}
                disabled={busy || removing.includes(item.wallpaperId)}
                onClick={() => void edit(item, true)}
              >
                <Copy size={15} />
              </button>
            </div>
          ))}
        </div>
      ) : (
        <div className="cr-empty">
          <FolderOpen size={22} />
          <div>
            <strong>No projects yet</strong>
            <small>New projects save here and in your Library as you work.</small>
          </div>
        </div>
      )}
      {source ? (
        <Compatibility
          key={source.wallpaperId}
          item={source}
          busy={busy || removing.includes(source.wallpaperId)}
          close={close}
          back={picker ? () => setSource(null) : undefined}
          accept={() => void edit(source, true)}
        />
      ) : (
        picker && (
          <Dialog title="Import into Creator" close={close}>
            <div className="cr-row">
              <label className="cr-search">
                <Search size={15} />
                <input
                  value={search}
                  onChange={(e) => setSearch(e.target.value)}
                  placeholder="Search your Library"
                  aria-label="Search your Library"
                />
              </label>
              <button className="button" disabled={busy} onClick={() => void fromFolder()}>
                <FolderOpen size={15} />
                Open folder
              </button>
            </div>
            <div className="cr-list">
              {entries.map((item) => (
                <button
                  key={item.wallpaperId}
                  className="cr-source"
                  onClick={() => setSource(item)}
                  disabled={busy || removing.includes(item.wallpaperId)}
                >
                  <Thumb src={wallpaperPreviewSrc(item)} alt="" height={46} lazy />
                  <div>
                    <strong>{item.title}</strong>
                    <small>
                      {item.type}
                      {isEditable(item) ? '' : ' · Playback only'}
                    </small>
                  </div>
                  <ChevronRight size={16} />
                </button>
              ))}
              {!entries.length && (
                <p>Choose a folder containing project.json or add a video in the Library.</p>
              )}
            </div>
            <small>
              {busy ? 'Importing…' : 'Select a wallpaper to see which layers can be edited.'}
            </small>
          </Dialog>
        )
      )}
    </div>
  );
}
