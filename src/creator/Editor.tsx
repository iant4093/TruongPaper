import { useEffect, useLayoutEffect, useMemo, useRef, useState } from 'react';
import {
  ArrowLeft,
  Grid3X3,
  Magnet,
  PanelLeft,
  PanelRight,
  Maximize2,
  Minimize2,
  Scan,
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
import { getCurrentWindow } from '@tauri-apps/api/window';
import { invoke, isTauri } from '@tauri-apps/api/core';
import { getCurrentWebview } from '@tauri-apps/api/webview';
import { open } from '@tauri-apps/plugin-dialog';
import { useAppStore } from '../store/useAppStore';
import { confirmAction, toast } from '../store/feedback';
import { Dropdown } from '../components/Dropdown';
import { WindowsCaptionButtons, isWindowsPlatform } from '../components/WindowControls';
import { usePageVisible } from '../lib/hooks';
import { Tour } from './Tour';
import { checkReplacement, missingMedia, releaseMedia, useProject, type Session } from './project';
import {
  editLayer,
  layerOf,
  canKey,
  tracksOf,
  canEditTracks,
  canEditPose,
  type Track,
  MAX_LAYERS,
  removeKey,
  setKey,
  snapTime,
  type Kind,
  type Layer,
  type Project,
} from './model';
import { createFrameClock, loopTime, poseAt, withProperties } from './runtime';
import { Stage, resetCamera, zoomAt, type PoseEdits } from './Stage';
import { LayerList, LayerMenu, type MenuPoint, type LayerActions } from './LayerList';
import { usePanels } from './Panels';
import { useSpectrum } from './audio';
import {
  arrange,
  cloneLayers,
  groupLayers,
  selectedGroup,
  reorderLayers,
  tidy,
  ungroup,
  type Arrange,
} from './arrange';
import { Alignment, Section } from './Tools';
import { Timeline } from './Timeline';
import { deleteKeys, type KeyRef } from './keyframes';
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
  ['Zoom around pointer', 'Wheel'],
  ['Pan canvas', 'Space + Drag'],
  ['Select multiple layers', mod + ' + Click'],
  ['Group / Ungroup', mod + ' + G / Shift + ' + mod + ' + G'],
  ['Rename layer', 'F2'],
  ['Select multiple keys', 'Shift + Click'],
  ['Copy / paste keys', mod + ' + C / ' + mod + ' + V'],
  ['Ignore guides', 'Alt + Drag'],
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
  const [tour, setTour] = useState(session.tutorial ?? false);
  const [posters, setPosters] = useState<Record<string, string>>({});
  const {
    doc,
    current,
    leaving,
    dir,
    change,
    step,
    canUndo,
    canRedo,
    dirty,
    flush,
    error,
    saving,
    discard,
    backupFailed,
    missingFiles,
    painter,
    fullPreviewTime,
  } = useProject(session, canvas, posters);
  const [ids, pick] = useState<string[]>([]);
  const [solo, soloLayers] = useState<string[]>([]);
  const [menu, setMenu] = useState<MenuPoint | null>(null);
  const [renaming, editName] = useState<string | null>(null);
  const [grid, setGrid] = useState(false);
  const [snap, setSnap] = useState(true);
  const panels = usePanels();
  const space = useRef({ down: false, used: false });
  const [fullscreen, setFullscreen] = useState(false);
  const restoreWindow = useRef(false);
  const [liveAudio, setLiveAudio] = useState(false);
  const [pane, setPane] = useState<Pane>('layer');
  const [time, setTime] = useState(0);
  const [track, setTrack] = useState<Track>();
  const [keySelection, setKeySelection] = useState<KeyRef[]>([]);
  const [playing, setPlaying] = useState(false);
  const [preview, setPreview] = useState(false);
  const [demo, setDemo] = useState(false);
  const [help, setHelp] = useState(false);
  const [view, setView] = useState(resetCamera);
  const [busy, setBusy] = useState('');
  const [dropping, setDropping] = useState(false);
  const visible = usePageVisible();
  const active = playing && visible;
  const position = loopTime(time, doc.duration);
  const meter = useSpectrum(liveAudio && visible);
  const selected = ids.filter((id) => doc.layers.some((l) => l.id === id));
  const selection = selected.at(-1) ?? null;
  const layer = doc.layers.find((l) => l.id === selection);
  const chosen = doc.layers.filter((l) => selected.includes(l.id));
  const groupId = selectedGroup(doc, chosen);
  const userProps = useAppStore(
    (s) => s.wallpapers.find((w) => w.wallpaperId === session.wallpaperId)?.userProperties,
  );
  const missing = useMemo(() => missingMedia(doc, missingFiles), [doc, missingFiles]);
  const broken = doc.layers.find((l) => l.asset && missing.includes(l.asset));
  fullPreviewTime.current = preview || solo.length ? time : null;
  const stageDoc = useMemo(() => {
    const visible = missing.length
      ? { ...doc, layers: doc.layers.filter((l) => !l.asset || !missing.includes(l.asset)) }
      : doc;
    if (preview) return withProperties(visible, userProps ?? {});
    if (!solo.length || !visible.layers.some((l) => solo.includes(l.id))) return visible;
    return {
      ...visible,
      layers: visible.layers.map((l) => ({ ...l, hidden: !solo.includes(l.id) })),
    };
  }, [doc, userProps, preview, solo, missing]);
  const monitors = useAppStore((s) => s.monitors);
  const selectedMonitor = useAppStore((s) => s.selectedMonitorId);
  const monitor = monitors.find((m) => m.monitorId === selectedMonitor) ?? monitors[0];
  const live = !!monitor && monitor.activeWallpaperId === session.wallpaperId;
  const selectMonitor = useAppStore((s) => s.selectMonitor);
  const applySource = useAppStore((s) => s.applyMonitorSource);
  const lastDuration = useRef(doc.duration);
  useLayoutEffect(() => {
    const previous = lastDuration.current;
    if (previous === doc.duration) return;
    lastDuration.current = doc.duration;
    setTime((ms) => Math.round((loopTime(ms, previous) * doc.duration) / previous));
  }, [doc.duration]);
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

  const selectMany = (items: string[], fromTimeline = false) => {
    if (!fromTimeline) setKeySelection([]);
    if (items.at(-1) !== selection) {
      setPane('layer');
      setTrack(undefined);
    }
    pick(items);
  };
  const select = (id: string | null) => selectMany(id ? [id] : []);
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
  const toggleFullscreen = async (on: boolean) => {
    try {
      if (isTauri()) {
        const win = getCurrentWindow();
        if (on) restoreWindow.current = !(await win.isFullscreen());
        if (restoreWindow.current) await win.setFullscreen(on);
      } else if (on && document.documentElement.requestFullscreen)
        await document.documentElement.requestFullscreen();
      else if (!on && document.fullscreenElement) await document.exitFullscreen();
      setFullscreen(on);
    } catch (e) {
      toast.error(e, 'Unable to change fullscreen mode');
    }
  };
  useEffect(() => {
    const sync = () => {
      if (!document.fullscreenElement && !isTauri()) setFullscreen(false);
    };
    document.addEventListener('fullscreenchange', sync);
    return () => document.removeEventListener('fullscreenchange', sync);
  }, []);
  const setPreviewMode = (on: boolean) => {
    if (!on && fullscreen) void toggleFullscreen(false);
    if (on) {
      setTour(false);
      setDemo(false);
      setKeySelection([]);
      setTrack(undefined);
    }
    setPreview(on);
    setPlaying(on);
  };
  const edit = (fn: (p: Project) => Project, group?: string) => {
    pause();
    change(fn, group);
  };
  const removeSelectedKeys = () => {
    if (!keySelection.length) return;
    edit((p) => deleteKeys(p, keySelection));
    setKeySelection([]);
  };
  const update = (id: string, patch: Partial<Layer>, group?: string) => {
    const at = playing ? snapTime(position, doc.duration) : position;
    const target = doc.layers.find((l) => l.id === id);
    if (target && !canEditPose(target, at, patch)) {
      toast.error('This layer has 200 keys. Edit an existing key or remove one first.');
      return;
    }
    edit(
      (p) => ({ ...p, layers: p.layers.map((l) => (l.id === id ? editLayer(l, at, patch) : l)) }),
      group,
    );
  };
  const toggleKey = (l: Layer, t?: Track) => {
    if (l.locked) return;
    const at = playing ? snapTime(position, doc.duration) : position;
    if (!canKey(l, at)) {
      toast.error('This layer has reached its 200-key limit.');
      return;
    }
    const k = l.keys.find((k) => k.time === at);
    const which = t ? [t] : undefined;
    const next =
      k && (!t || tracksOf(k).includes(t)) ? removeKey(l, at, which) : setKey(l, at, {}, which);
    edit((p) => ({ ...p, layers: p.layers.map((item) => (item.id === l.id ? next : item)) }));
    seek(at);
  };
  const addLayer = (l: Layer) => {
    edit((p) => ({ ...p, layers: [...p.layers, l] }));
    select(l.id);
    soloLayers([]);
  };
  const at = playing ? snapTime(position, doc.duration) : position;
  const applyPoses = (patches: PoseEdits, group: string) => {
    if (
      doc.layers.some(
        (l) => !l.locked && patches.has(l.id) && !canEditPose(l, at, patches.get(l.id)!),
      )
    ) {
      toast.error('Edit an existing key or remove one. This layer has 200 keys.');
      return;
    }
    edit(
      (p) => ({
        ...p,
        layers: p.layers.map((l) =>
          !l.locked && patches.has(l.id) ? editLayer(l, at, patches.get(l.id)!) : l,
        ),
      }),
      group,
    );
  };
  const align = (mode: Arrange) => {
    if (chosen.some((l) => !l.locked && !canEditTracks(l, at, 'position')))
      return toast.error('Edit an existing key or remove one first.');
    edit((p) => arrange(p, selected, at, mode));
  };
  const actions: LayerActions = {
    pick: selectMany,
    menu: setMenu,
    editName: (id) => {
      if (!panels.layers && id) panels.toggle('layers');
      editName(id);
    },
    rename: (id, name) => {
      editName(null);
      if (doc.groups?.[id]) edit((p) => ({ ...p, groups: { ...p.groups, [id]: name } }));
      else update(id, { name });
    },
    patch: (list, patch) =>
      edit((p) => ({
        ...p,
        layers: p.layers.map((l) => (list.includes(l.id) ? { ...l, ...patch } : l)),
      })),
    reorder: (list, to, group) => edit((p) => reorderLayers(p, list, to), group),
    remove: (list) => {
      if (!list.length || doc.layers.some((l) => list.includes(l.id) && l.locked)) return;
      edit((p) => tidy({ ...p, layers: p.layers.filter((l) => !list.includes(l.id)) }));
      soloLayers(solo.filter((id) => !list.includes(id)));
      select(null);
    },
    clone: (list) => {
      const copy = cloneLayers(doc, list);
      if (copy) {
        edit(() => copy.doc);
        selectMany(copy.ids);
        soloLayers([]);
      }
    },
    group: (list) => edit((p) => groupLayers(p, list)),
    ungroup: (list) => edit((p) => ungroup(p, list)),
    solo: (list) =>
      soloLayers(list.length === solo.length && list.every((id) => solo.includes(id)) ? [] : list),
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
      leaving.current = true;
      const unused = new Set(addedMedia.current);
      try {
        await flush();
        for (const l of session.project.layers) if (l.asset) unused.add(l.asset);
        for (const l of doc.layers) if (l.asset) unused.delete(l.asset);
      } catch {
        if (
          !(await confirmAction(
            'Could not save your changes',
            'Discard changes',
            'Stay in Creator to retry, or return to projects and lose unsaved edits.',
          ))
        ) {
          leaving.current = false;
          return;
        }
        discard();
        // Recovered drafts and imported copies can contain media from before
        // this session that never made it into a committed document.
        if (!session.saved)
          for (const l of session.project.layers) if (l.asset) unused.add(l.asset);
      }
      exit();
      await releaseMedia(session.wallpaperId, unused);
    });
  const apply = () =>
    void run('Apply', async () => {
      if (!monitor) return;
      await flush();
      await applySource(monitor.monitorId, { kind: 'workshop', wallpaperId: session.wallpaperId });
      toast.success(
        monitor.userPaused
          ? 'Applied to ' + monitor.name + '. Playback is paused.'
          : 'Showing on ' + monitor.name + '. Edits update the desktop automatically.',
      );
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
    const relink = existing?.asset && missing.includes(existing.asset);
    const folder = !broken && !dir ? await flush() : dir;
    for (const path of paths) {
      const before = current();
      if (!existing && before.layers.length >= MAX_LAYERS)
        throw new Error('This wallpaper has reached the layer limit.');
      const ext = path.split('.').pop()?.toLowerCase() ?? '';
      const kind = imageTypes.includes(ext) ? 'image' : videoTypes.includes(ext) ? 'video' : null;
      if (!kind) throw new Error('Choose a JPG, PNG, WebP, GIF, MP4, MOV, MKV or WebM file.');
      if (relink && existing && kind !== existing.kind)
        throw new Error('Choose another ' + existing.kind + ' file.');
      const asset = await invoke<string>('creator_add_asset', {
        wallpaperId: session.wallpaperId,
        path,
        retained: before.layers.flatMap((l) =>
          l.asset && (relink ? l.asset !== existing?.asset : l.id !== existing?.id)
            ? [l.asset]
            : [],
        ),
      });
      try {
        if (existing) await checkReplacement(folder, asset, kind);
        if (current() !== before)
          throw new Error('The project changed during import. Try adding the media again.');
      } catch (error) {
        // Only remove the failed import. The undo stack can still need other old files.
        await invoke('creator_release_media', {
          wallpaperId: session.wallpaperId,
          candidates: [asset],
        }).catch(() => addedMedia.current.add(asset));
        throw error;
      }
      addedMedia.current.add(asset);
      if (relink && existing) {
        edit((p) => ({
          ...p,
          layers: p.layers.map((l) => (l.asset === existing.asset ? { ...l, asset } : l)),
        }));
        return;
      }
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
      addLayer(layerOf(kind, before, { name, asset }));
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
        menu ||
        document.querySelector('[role="dialog"],[role="listbox"]')
      )
        return;
      const target = e.target as HTMLElement | null;
      const key = e.key.toLowerCase();
      const modifier = e.metaKey || e.ctrlKey;
      if (modifier && key === 's') {
        e.preventDefault();
        if (target?.matches?.('input[type=number],.cr-inline-name')) target.blur();
        void flush().catch(() => {});
        return;
      }
      if (target?.closest?.('input,textarea,select,[contenteditable="true"]')) return;
      if (key === 'escape') {
        if (fullscreen) void toggleFullscreen(false);
        else if (preview) setPreviewMode(false);
        else select(null);
      } else if (e.code === 'Space' && !target?.closest?.('button:focus-visible')) {
        if (!e.repeat) space.current = { down: true, used: false };
      } else if (preview) return;
      else if (modifier && (key === 'z' || key === 'y')) moveHistory(key === 'y' || e.shiftKey);
      else if (modifier && key === 'd') actions.clone(selected);
      else if (modifier && key === 'g') (e.shiftKey ? actions.ungroup : actions.group)(selected);
      else if (key === 'f2' && selection) actions.editName(groupId ?? selection);
      else if (modifier && key === 'a') selectMany(doc.layers.map((l) => l.id));
      else if (key === 'backspace' || key === 'delete') {
        // A focused control can disappear or lose focus after an edit. A visible
        // key selection still owns Delete, even when the event lands on the page.
        if (keySelection.length) removeSelectedKeys();
        else if (!e.repeat) actions.remove(selected);
      } else if (key === '?' || (key === '/' && e.shiftKey)) setHelp(true);
      else if (!layer || layer.locked || modifier) return;
      else if (key === 'k' && !e.repeat) {
        toggleKey(layer, track);
      } else if (key.startsWith('arrow')) {
        const step = e.shiftKey ? 10 : 1;
        const patches: PoseEdits = new Map();
        for (const l of chosen) {
          const p = poseAt(l, at);
          patches.set(l.id, {
            x: p.x + (key === 'arrowleft' ? -step : key === 'arrowright' ? step : 0),
            y: p.y + (key === 'arrowup' ? -step : key === 'arrowdown' ? step : 0),
          });
        }
        applyPoses(patches, 'move:' + selected.join(':'));
      } else return;
      e.preventDefault();
    };
    const release = () => {
      space.current.down = false;
    };
    const keyup = (e: KeyboardEvent) => {
      if (e.code === 'Space' && space.current.down) {
        if (!space.current.used) toggle();
        release();
        e.preventDefault();
      }
    };
    window.addEventListener('keydown', keydown);
    window.addEventListener('keyup', keyup);
    window.addEventListener('blur', release);
    return () => {
      window.removeEventListener('keydown', keydown);
      window.removeEventListener('keyup', keyup);
      window.removeEventListener('blur', release);
    };
  });

  const monitorControl = (liveAudio || demo) && (
    <button
      className="cr-chip cr-monitor"
      title={demo ? 'Stop test pulse' : 'Stop monitoring system audio'}
      aria-label={demo ? 'Stop test pulse from toolbar' : 'Stop monitoring system audio'}
      onClick={() => {
        if (demo) {
          setDemo(false);
          pause();
        }
        setLiveAudio(false);
      }}
    >
      {demo
        ? 'Test pulse'
        : meter.status === 'unavailable'
          ? 'Audio unavailable'
          : meter.status === 'starting'
            ? 'Connecting…'
            : 'Live audio'}
      <X size={12} />
    </button>
  );
  return (
    <div className={'cr-editor' + (preview ? ' previewing' : '') + (fullscreen ? ' cr-full' : '')}>
      <header className="cr-toolbar" data-tauri-drag-region>
        {preview ? (
          <>
            <button className="button" onClick={() => setPreviewMode(false)}>
              <X size={14} />
              Exit preview
            </button>
            <strong>{doc.title}</strong>
            {monitor && (
              <small>
                {monitor.name} · {monitor.width} × {monitor.height}
              </small>
            )}
            <button className="button" onClick={() => void toggleFullscreen(!fullscreen)}>
              {fullscreen ? <Minimize2 size={15} /> : <Maximize2 size={15} />}
              {fullscreen ? 'Exit fullscreen' : 'Fullscreen'}
            </button>
            <span className="cr-grow" data-tauri-drag-region />
            {monitorControl}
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
              disabled={!!busy}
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
              {busy
                ? busy + '…'
                : broken
                  ? 'Missing media'
                  : error
                    ? 'Unsaved'
                    : saving || dirty
                      ? 'Saving…'
                      : 'Saved'}
            </span>
            <span className="cr-divider" />
            <button
              className="cr-icon"
              title={'Undo (' + mod + ' Z)'}
              aria-label="Undo"
              onClick={() => moveHistory(false)}
              disabled={!canUndo || !!busy}
            >
              <Undo2 size={16} />
            </button>
            <button
              className="cr-icon"
              title={'Redo (' + mod + ' Shift Z)'}
              aria-label="Redo"
              onClick={() => moveHistory(true)}
              disabled={!canRedo || !!busy}
            >
              <Redo2 size={16} />
            </button>
            <span className="cr-grow" data-tauri-drag-region />
            {monitorControl}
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
              disabled={!!busy || !!broken}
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
                  ? monitor.userPaused
                    ? 'Resume playback on this display to see your edits'
                    : 'Saved edits update this display automatically'
                  : 'Apply to the selected display and keep edits live'
              }
              onClick={apply}
              disabled={!monitor || !!busy || live || !!broken}
            >
              <Monitor size={14} />
              {live
                ? monitor.userPaused
                  ? 'Applied · paused'
                  : 'Live on desktop'
                : 'Set wallpaper'}
            </button>
          </>
        )}
        {isWindowsPlatform() && <WindowsCaptionButtons />}
      </header>
      {tour && !preview && (
        <Tour
          layer={layer}
          time={position}
          playing={playing}
          addText={() => {
            seek(0);
            add('text');
          }}
          focusText={() => {
            if (!panels.inspector) panels.toggle('inspector');
            setPane('layer');
            requestAnimationFrame(() => {
              const field = document.querySelector<HTMLTextAreaElement>('#creator-text');
              const details = field?.closest('details');
              if (details) details.open = true;
              field?.focus();
              field?.select();
            });
          }}
          keyAtStart={() => {
            if (!layer) return;
            seek(0);
            edit((p) => ({
              ...p,
              layers: p.layers.map((l) => (l.id === layer.id ? setKey(l, 0) : l)),
            }));
          }}
          seek={seek}
          move={() => {
            if (layer) update(layer.id, { x: poseAt(layer, position).x + doc.width * 0.17 });
          }}
          play={() => {
            setTime(0);
            setPlaying(true);
          }}
          preview={() => setPreviewMode(true)}
          close={() => setTour(false)}
        />
      )}
      {!!broken && !preview && (
        <div className="cr-missing" role="alert">
          <CircleAlert size={16} />
          <span>
            <strong>
              {missing.length} missing {missing.length === 1 ? 'file' : 'files'}
            </strong>{' '}
            · {broken.name} ({broken.kind}). Check for missing or empty media and the 4 GB limit.
            Relink or remove affected layers to resume saving.
          </span>
          <button className="button" disabled={!!busy} onClick={() => add(broken.kind, broken)}>
            Relink
          </button>
          <button
            className="button"
            disabled={!!busy}
            onClick={async () => {
              if (
                await confirmAction(
                  'Remove layers using this missing file?',
                  'Remove layers',
                  'All layers using “' +
                    broken.name +
                    '” including locked copies will be removed. You can undo this.',
                )
              ) {
                edit((p) =>
                  tidy({ ...p, layers: p.layers.filter((l) => l.asset !== broken.asset) }),
                );
              }
            }}
          >
            Remove missing
          </button>
        </div>
      )}
      {backupFailed && dirty && (
        <div className="cr-save-error" role="alert">
          Recovery storage is full. Keep Creator open until saving finishes.
        </div>
      )}
      {error && !broken && (
        <div role="alert" className="cr-save-error">
          Could not save. {error}{' '}
          <button className="button" onClick={() => void flush().catch(() => {})}>
            Retry
          </button>
        </div>
      )}
      <div className="cr-workarea" style={preview ? undefined : panels.style} inert={!!busy}>
        {!preview &&
          (panels.layers ? (
            <LayerList
              doc={doc}
              selected={selected}
              solo={solo}
              dir={dir}
              actions={actions}
              renaming={renaming}
              posters={posters}
              missing={missing}
              handle={panels.handle('layers')}
              add={add}
            />
          ) : (
            <div />
          ))}
        <div className="cr-center">
          {!preview && (
            <div className="cr-stage-toolbar">
              <button
                className="cr-icon"
                title="Toggle layers"
                aria-label="Toggle layers"
                aria-pressed={!!panels.layers}
                onClick={() => panels.toggle('layers')}
              >
                <PanelLeft size={15} />
              </button>
              <span className="cr-size">
                {doc.width} × {doc.height}
              </span>
              <div className="cr-grow" />
              {solo.length > 0 && (
                <button className="cr-chip" onClick={() => soloLayers([])}>
                  Exit solo
                </button>
              )}
              <button
                className="cr-icon"
                title="Show grid"
                aria-label="Show grid"
                aria-pressed={grid}
                onClick={() => setGrid(!grid)}
              >
                <Grid3X3 size={14} />
              </button>
              <button
                className="cr-icon"
                title="Snap to guides. Hold Alt to bypass."
                aria-label="Snap to guides"
                aria-pressed={snap}
                onClick={() => setSnap(!snap)}
              >
                <Magnet size={14} />
              </button>
              <button
                className="cr-icon"
                title="Fit and recenter"
                aria-label="Fit and recenter"
                onClick={() => setView(resetCamera)}
              >
                <Scan size={14} />
              </button>
              <Dropdown
                label="Canvas zoom"
                value={view.zoom}
                placeholder={Math.round(view.zoom * 100) + '%'}
                options={[
                  [0.25, '25%'],
                  [0.5, '50%'],
                  [0.75, '75%'],
                  [1, 'Fit'],
                  [1.5, '150%'],
                  [2, '200%'],
                  [4, '400%'],
                  [8, '800%'],
                ]}
                onChange={(z) => setView(z === 1 ? resetCamera : zoomAt(view, z))}
              />
              <button
                className="cr-icon"
                title="Toggle inspector"
                aria-label="Toggle inspector"
                aria-pressed={!!panels.inspector}
                onClick={() => panels.toggle('inspector')}
              >
                <PanelRight size={15} />
              </button>
            </div>
          )}
          <Stage
            panelWidth={panels.layers + panels.inspector}
            doc={stageDoc}
            painter={painter}
            preserveMedia={preview || !!solo.length}
            selected={selected}
            layer={layer}
            preview={preview}
            view={view}
            setView={setView}
            grid={grid}
            snap={snap}
            space={space}
            target={monitor}
            playing={active}
            time={time}
            dir={dir}
            canvas={canvas}
            pause={pause}
            select={selectMany}
            change={applyPoses}
            demo={demo}
            audio={meter.bands}
            context={(x, y, ids) => setMenu({ x, y, ids })}
            onPoster={(name, url) =>
              setPosters((p) => (p[name] === url ? p : { ...p, [name]: url }))
            }
            onText={() => {
              if (!panels.inspector) panels.toggle('inspector');
              setPane('layer');
              requestAnimationFrame(() => {
                const input = document.getElementById('creator-text');
                const section = input?.closest('details');
                if (section) section.open = true;
                input?.focus();
              });
            }}
          />
          {!preview && (
            <Timeline
              doc={doc}
              playing={playing}
              time={at}
              layer={layer}
              change={edit}
              select={(id) => selectMany([id], true)}
              selection={keySelection}
              setSelection={setKeySelection}
              removeSelectedKeys={removeSelectedKeys}
              toggleKey={toggleKey}
              currentTrack={track}
              setTrack={setTrack}
              toggle={toggle}
              seek={seek}
            />
          )}
        </div>
        {!preview && !!panels.inspector && (
          <aside className="cr-right">
            {panels.handle('inspector')}
            {chosen.length > 1 ? (
              <div className="cr-controls">
                <h4>{chosen.length} layers selected</h4>
                <Section title="Arrange">
                  <Alignment count={chosen.length} align={align} />
                  <small>
                    Align to the selection. Select three or more layers to distribute them.
                  </small>
                </Section>
                {!groupId && (
                  <button
                    className="button"
                    disabled={chosen.some((l) => l.locked)}
                    onClick={() => actions.group(selected)}
                  >
                    Group layers
                  </button>
                )}
                {chosen.some((l) => l.group) && (
                  <button
                    className="button"
                    disabled={chosen.some((l) => l.locked)}
                    onClick={() => actions.ungroup(selected)}
                  >
                    Ungroup layers
                  </button>
                )}
                <button className="button" onClick={() => actions.solo(selected)}>
                  {solo.length ? 'Exit solo' : 'Solo selection'}
                </button>
                <button
                  className="button"
                  onClick={() => actions.patch(selected, { locked: !chosen.some((l) => l.locked) })}
                >
                  {chosen.some((l) => l.locked) ? 'Unlock selection' : 'Lock selection'}
                </button>
                <small>Drag a corner to resize together. Locked layers stay in place.</small>
              </div>
            ) : layer ? (
              <Inspector
                key={layer.id}
                doc={doc}
                layer={layer}
                time={at}
                pane={pane}
                setPane={setPane}
                change={(patch, group) => update(layer.id, patch, group)}
                demo={demo}
                align={align}
                meter={meter}
                liveAudio={liveAudio}
                toggleAudio={() => {
                  setDemo(false);
                  setLiveAudio(!liveAudio);
                }}
                toggleDemo={() => {
                  setLiveAudio(false);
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
      {menu && <LayerMenu actions={actions} point={menu} doc={doc} solo={solo} />}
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
