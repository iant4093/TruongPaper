import { useEffect, useRef, useState } from 'react';
import {
  ArrowLeft,
  Check,
  CircleAlert,
  Download,
  Eye,
  Keyboard,
  Monitor,
  Redo2,
  Undo2,
  X,
} from 'lucide-react';
import { invoke } from '@tauri-apps/api/core';
import { getCurrentWebview } from '@tauri-apps/api/webview';
import { open } from '@tauri-apps/plugin-dialog';
import { useAppStore } from '../store/useAppStore';
import { confirmAction, toast } from '../store/feedback';
import { Dropdown } from '../components/Dropdown';
import { WindowsCaptionButtons, isWindowsPlatform } from '../components/WindowControls';
import { usePageVisible } from '../lib/hooks';
import { useProject, type Session } from './project';
import {
  duplicate,
  editLayer,
  layerOf,
  MAX_KEYS,
  MAX_LAYERS,
  removeKey,
  setKey,
  snapTime,
  type Kind,
  type Layer,
  type Project,
} from './model';
import { createFrameClock, loopTime, poseAt } from './runtime';
import { Stage } from './Stage';
import { LayerList } from './LayerList';
import { Timeline } from './Timeline';
import { Inspector, CanvasSettings, type Pane } from './Inspector';
import { Dialog } from './Dialog';

const imageTypes = ['jpg', 'jpeg', 'png', 'gif', 'webp'],
  videoTypes = ['mp4', 'webm', 'mov', 'mkv'];
const mac = /Mac/.test(navigator.platform);
const mod = mac ? '⌘' : 'Ctrl';
const shortcuts = [
  ['Play or pause', 'Space'],
  ['Add or remove a keyframe', 'K'],
  ['Move a layer', 'Arrow keys'],
  ['Move by 10 pixels', 'Shift + Arrow'],
  ['Ignore center guides', 'Alt + Drag'],
  ['Snap rotation to 15°', 'Shift + Drag'],
  ['Undo / Redo', mod + ' + Z / ' + mod + ' + Shift + Z'],
  ['Duplicate layer', mod + ' + D'],
  ['Remove layer', 'Delete'],
  ['Save', mod + ' + S'],
  ['Leave preview or deselect', 'Esc'],
];

export function Editor({ session, exit }: { session: Session; exit: () => void }) {
  const canvas = useRef<HTMLCanvasElement>(null);
  const addedMedia = useRef(new Set<string>());
  const { doc, dir, change, step, canUndo, canRedo, dirty, flush, error, saving } = useProject(
    session,
    canvas,
  );
  const [selection, setSelection] = useState<string | null>(null);
  const [pane, setPane] = useState<Pane>('layer');
  const [time, setTime] = useState(0);
  const [playing, setPlaying] = useState(false);
  const [preview, setPreview] = useState(false);
  const [demo, setDemo] = useState(false);
  const [help, setHelp] = useState(false);
  const [zoom, setZoom] = useState(1);
  const [busy, setBusy] = useState('');
  const [dropping, setDropping] = useState(false);
  const visible = usePageVisible();
  const active = playing && visible;
  const position = loopTime(time, doc.duration);
  const layer = doc.layers.find((l) => l.id === selection);
  const monitors = useAppStore((s) => s.monitors);
  const selectedMonitor = useAppStore((s) => s.selectedMonitorId);
  const monitor = monitors.find((m) => m.monitorId === selectedMonitor) ?? monitors[0];
  const live = !!monitor && monitor.activeWallpaperId === session.wallpaperId;
  const selectMonitor = useAppStore((s) => s.selectMonitor);
  const applySource = useAppStore((s) => s.applyMonitorSource);
  const playerTime = useRef(time);
  playerTime.current = time;

  useEffect(() => {
    if (!active) return;
    let handle = 0,
      cursor = playerTime.current;
    const clock = createFrameClock();
    const frame = (now: number) => {
      const dt = clock(now, doc.fps);
      if (dt !== null) {
        cursor += dt;
        setTime(Math.round(cursor));
      }
      handle = requestAnimationFrame(frame);
    };
    handle = requestAnimationFrame(frame);
    return () => cancelAnimationFrame(handle);
  }, [active, doc.fps]);

  const select = (id: string | null) => {
    if (id !== selection) setPane('layer');
    setSelection(id);
  };
  const seek = (ms: number) => {
    setPlaying(false);
    setTime(Math.round(Math.max(0, Math.min(ms, doc.duration))));
  };
  const pause = () => {
    if (!playing) return;
    setPlaying(false);
    setTime(time - position + snapTime(position, doc.duration));
  };
  const toggle = () => {
    if (playing) pause();
    else setPlaying(true);
  };
  const setPreviewMode = (on: boolean) => {
    setPreview(on);
    setPlaying(on);
  };
  const edit = (fn: (p: Project) => Project, group?: string) => {
    pause();
    change(fn, group);
  };
  const update = (id: string, patch: Partial<Layer>, group?: string) => {
    const at = playing ? snapTime(position, doc.duration) : position;
    edit(
      (p) => ({ ...p, layers: p.layers.map((l) => (l.id === id ? editLayer(l, at, patch) : l)) }),
      group,
    );
  };
  const replace = (value: Layer, group?: string) => {
    edit((p) => ({ ...p, layers: p.layers.map((l) => (l.id === value.id ? value : l)) }), group);
  };
  const addLayer = (l: Layer) => {
    edit((p) => ({ ...p, layers: [...p.layers, l] }));
    select(l.id);
  };
  const remove = () => {
    if (!layer || layer.locked) return;
    edit((p) => ({ ...p, layers: p.layers.filter((l) => l.id !== selection) }));
    select(null);
  };
  const clone = () => {
    if (layer && doc.layers.length < MAX_LAYERS) addLayer(duplicate(layer));
  };
  const reorder = (from: number, to: number, group?: string) => {
    edit((p) => {
      const layers = [...p.layers];
      layers.splice(to, 0, ...layers.splice(from, 1));
      return { ...p, layers };
    }, group);
  };
  const moveHistory = (redo: boolean) => {
    pause();
    step(redo);
  };
  async function run(label: string, fn: () => Promise<void>) {
    if (busy) return;
    setBusy(label);
    try {
      await fn();
    } catch (e) {
      toast.error(e, label + ' failed');
    } finally {
      setBusy('');
    }
  }
  const leave = () =>
    void run('Save', async () => {
      try {
        await flush();
      } catch {
        if (
          !(await confirmAction(
            'Could not save your changes',
            'Discard changes',
            'Stay in Creator to retry, or return to projects and lose unsaved edits.',
          ))
        )
          return;
        return exit();
      }
      exit();
      // The undo stack lives for one editing session. Don't release copies
      // while a layer can still be restored or if its last save failed.
      const unused = new Set(addedMedia.current);
      for (const l of session.project.layers) if (l.asset) unused.add(l.asset);
      for (const l of doc.layers) if (l.asset) unused.delete(l.asset);
      if (unused.size) {
        await invoke('creator_release_media', {
          wallpaperId: session.wallpaperId,
          candidates: [...unused],
        }).catch((e) => toast.error(e, 'Project saved, but unused media could not be removed'));
      }
    });
  const apply = () =>
    void run('Apply', async () => {
      if (!monitor) return;
      await flush();
      await applySource(monitor.monitorId, { kind: 'workshop', wallpaperId: session.wallpaperId });
      toast.success('Showing on ' + monitor.name + '. Edits update the desktop automatically.');
    });
  const exportFolder = () =>
    void run('Export', async () => {
      const path = await open({
        directory: true,
        multiple: false,
        title: 'Choose where to create the project folder',
      });
      if (!path) return;
      await flush();
      const folder = await invoke<string>('creator_export', {
        wallpaperId: session.wallpaperId,
        path,
      });
      toast.success('Exported to ' + folder);
    });
  const addFiles = async (paths: string[], existing?: Layer) => {
    await flush();
    let count = doc.layers.length;
    for (const path of paths) {
      if (!existing && count >= MAX_LAYERS)
        throw new Error('This wallpaper has reached the layer limit.');
      const ext = path.split('.').pop()?.toLowerCase() ?? '';
      const kind = imageTypes.includes(ext) ? 'image' : videoTypes.includes(ext) ? 'video' : null;
      if (!kind) throw new Error('Choose a JPG, PNG, WebP, GIF, MP4, MOV, MKV or WebM file.');
      const asset = await invoke<string>('creator_add_asset', {
        wallpaperId: session.wallpaperId,
        path,
      });
      addedMedia.current.add(asset);
      if (existing) {
        update(existing.id, { asset, kind });
        return;
      }
      const name =
        path
          .split(/[\\/]/)
          .pop()
          ?.replace(/\.[^.]+$/, '')
          .slice(0, 80) || 'Media';
      addLayer(layerOf(kind, doc, { name, asset }));
      count++;
    }
  };
  const add = (kind: Kind, existing?: Layer) => {
    if (kind !== 'image' && kind !== 'video') {
      addLayer(layerOf(kind, doc));
      return;
    }
    void run('Import', async () => {
      const path = await open({
        multiple: !existing,
        directory: false,
        title: 'Choose ' + kind,
        filters: [{ name: kind, extensions: kind === 'image' ? imageTypes : videoTypes }],
      });
      if (path) await addFiles(Array.isArray(path) ? path : [path], existing);
    });
  };
  const drop = useRef<(paths: string[]) => void>(() => {});
  drop.current = (paths) => {
    if (!preview && !busy && !help) void run('Import', () => addFiles(paths));
  };
  useEffect(() => {
    let active = true;
    const events = getCurrentWebview().onDragDropEvent(({ payload }) => {
      if (!active) return;
      setDropping(payload.type === 'enter' || payload.type === 'over');
      if (payload.type === 'drop') drop.current(payload.paths);
    });
    return () => {
      active = false;
      void events.then((off) => off()).catch(() => {});
    };
  }, []);

  useEffect(() => {
    const keydown = (e: KeyboardEvent) => {
      if (
        e.defaultPrevented ||
        busy ||
        help ||
        document.querySelector('[role="dialog"],[role="listbox"]')
      )
        return;
      const target = e.target as HTMLElement | null;
      const key = e.key.toLowerCase();
      const modifier = e.metaKey || e.ctrlKey;
      if (modifier && key === 's') {
        e.preventDefault();
        void flush().catch(() => {});
        return;
      }
      if (target?.closest?.('input,textarea,select,[contenteditable="true"]')) return;
      if (key === 'escape') {
        if (preview) setPreviewMode(false);
        else select(null);
      } else if (e.code === 'Space' && !target?.closest?.('button:focus-visible')) toggle();
      else if (preview) return;
      else if (modifier && (key === 'z' || key === 'y')) moveHistory(key === 'y' || e.shiftKey);
      else if (modifier && key === 'd') clone();
      else if (key === 'backspace' || key === 'delete') remove();
      else if (key === '?' || (key === '/' && e.shiftKey)) setHelp(true);
      else if (!layer || layer.locked || modifier) return;
      else if (key === 'k' && !e.repeat) {
        const at = playing ? snapTime(position, doc.duration) : position;
        const k = layer.keys.find((k) => k.time === at);
        if (k || layer.keys.length < MAX_KEYS)
          replace(k ? removeKey(layer, at) : setKey(layer, at));
      } else if (key.startsWith('arrow')) {
        const p = poseAt(layer, position);
        const step = e.shiftKey ? 10 : 1;
        update(
          layer.id,
          {
            x: p.x + (key === 'arrowleft' ? -step : key === 'arrowright' ? step : 0),
            y: p.y + (key === 'arrowup' ? -step : key === 'arrowdown' ? step : 0),
          },
          'move:' + layer.id,
        );
      } else return;
      e.preventDefault();
    };
    window.addEventListener('keydown', keydown);
    return () => window.removeEventListener('keydown', keydown);
  });

  return (
    <div className={'cr-editor' + (preview ? ' previewing' : '')}>
      <header className="cr-toolbar" data-tauri-drag-region>
        {preview ? (
          <>
            <button className="button" onClick={() => setPreviewMode(false)}>
              <X size={14} />
              Exit preview
            </button>
            <strong>{doc.title}</strong>
            <span className="cr-grow" data-tauri-drag-region />
            <button className="button" onClick={toggle}>
              {playing ? 'Pause' : 'Play'}
            </button>
          </>
        ) : (
          <>
            <button
              className="cr-icon"
              title="Back to projects"
              aria-label="Back to projects"
              disabled={!!busy}
              onClick={leave}
            >
              <ArrowLeft size={18} />
            </button>
            <input
              className="cr-title"
              aria-label="Project title"
              maxLength={96}
              value={doc.title}
              placeholder="Untitled wallpaper"
              onChange={(e) => change((p) => ({ ...p, title: e.target.value }), 'title')}
              onKeyDown={(e) => {
                if (e.key === 'Enter') e.currentTarget.blur();
              }}
            />
            <span
              className="cr-status"
              role="status"
              title={error || 'Projects save automatically to your Library'}
            >
              {error ? <CircleAlert size={15} /> : !saving && !dirty && <Check size={14} />}
              {busy ? busy + '…' : error ? 'Unsaved' : saving || dirty ? 'Saving…' : 'Saved'}
            </span>
            <span className="cr-divider" />
            <button
              className="cr-icon"
              title={'Undo (' + mod + ' Z)'}
              aria-label="Undo"
              onClick={() => moveHistory(false)}
              disabled={!canUndo}
            >
              <Undo2 size={16} />
            </button>
            <button
              className="cr-icon"
              title={'Redo (' + mod + ' Shift Z)'}
              aria-label="Redo"
              onClick={() => moveHistory(true)}
              disabled={!canRedo}
            >
              <Redo2 size={16} />
            </button>
            <span className="cr-grow" data-tauri-drag-region />
            <button
              className="cr-icon cr-help"
              aria-label="Keyboard shortcuts"
              title="Keyboard shortcuts (?)"
              onClick={() => setHelp(true)}
            >
              <Keyboard size={17} />
            </button>
            <button
              className="button"
              aria-label="Preview"
              title="Preview"
              onClick={() => setPreviewMode(true)}
            >
              <Eye size={15} />
              <span>Preview</span>
            </button>
            <button
              className="button"
              aria-label="Export project"
              title="Export project folder"
              disabled={!!busy}
              onClick={exportFolder}
            >
              <Download size={15} />
              <span>Export</span>
            </button>
            <span className="cr-divider" />
            <Dropdown
              label="Target display"
              className="cr-display"
              value={monitor?.monitorId ?? ''}
              placeholder="No displays"
              options={monitors.map((m) => [m.monitorId, m.name])}
              onChange={selectMonitor}
            />
            <button
              className="button button-primary"
              title={
                live
                  ? 'Saved edits update this display automatically'
                  : 'Apply to the selected display and keep edits live'
              }
              onClick={apply}
              disabled={!monitor || !!busy || live}
            >
              <Monitor size={14} />
              {live ? 'Live on desktop' : 'Set wallpaper'}
            </button>
          </>
        )}
        {isWindowsPlatform() && <WindowsCaptionButtons />}
      </header>
      {error && (
        <div role="alert" className="cr-save-error">
          Could not save. {error}{' '}
          <button className="button" onClick={() => void flush().catch(() => {})}>
            Retry
          </button>
        </div>
      )}
      <div className="cr-workarea" inert={!!busy}>
        {!preview && (
          <LayerList
            layers={doc.layers}
            selected={layer}
            select={select}
            add={add}
            change={update}
            reorder={reorder}
            remove={remove}
            clone={clone}
          />
        )}
        <div className="cr-center">
          {!preview && (
            <div className="cr-stage-toolbar">
              <span>
                {doc.width} × {doc.height}
              </span>
              <Dropdown
                label="Canvas zoom"
                value={zoom}
                options={[
                  [0.5, '50%'],
                  [0.75, '75%'],
                  [1, 'Fit'],
                  [1.5, '150%'],
                  [2, '200%'],
                ]}
                onChange={setZoom}
              />
            </div>
          )}
          <Stage
            doc={doc}
            layer={layer}
            preview={preview}
            zoom={zoom}
            playing={active}
            time={time}
            dir={dir}
            canvas={canvas}
            pause={pause}
            select={select}
            change={update}
            demo={demo}
            onText={() => {
              setPane('layer');
              requestAnimationFrame(() => document.getElementById('creator-text')?.focus());
            }}
          />
          {!preview && (
            <Timeline
              duration={doc.duration}
              playing={playing}
              time={position}
              layer={layer}
              change={replace}
              toggle={toggle}
              seek={seek}
            />
          )}
        </div>
        {!preview && (
          <aside className="cr-right">
            {layer ? (
              <Inspector
                key={layer.id}
                doc={doc}
                layer={layer}
                time={position}
                pane={pane}
                setPane={setPane}
                change={(patch, group) => update(layer.id, patch, group)}
                demo={demo}
                toggleDemo={() => {
                  setDemo(!demo);
                  setPlaying(!demo);
                }}
                replaceMedia={() => add(layer.kind, layer)}
              />
            ) : (
              <CanvasSettings doc={doc} change={edit} />
            )}
          </aside>
        )}
      </div>
      {dropping && !preview && <div className="cr-drop">Drop images or videos to add layers</div>}
      {help && (
        <Dialog title="Keyboard shortcuts" close={() => setHelp(false)}>
          <div className="cr-keys">
            {shortcuts.map(([action, key]) => (
              <div key={action} className="cr-row">
                {action}
                <kbd>{key}</kbd>
              </div>
            ))}
          </div>
        </Dialog>
      )}
    </div>
  );
}
