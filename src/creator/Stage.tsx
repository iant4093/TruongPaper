import {
  useCallback,
  useEffect,
  useLayoutEffect,
  useRef,
  useState,
  type RefObject,
  type MutableRefObject,
  type PointerEvent,
} from 'react';
import { convertFileSrc } from '@tauri-apps/api/core';
import { RotateCw, Lock, Move } from 'lucide-react';
import { createPainter, loopTime, poseAt, hitLayer, type Painter } from './runtime';
import {
  clamp,
  canEditTracks,
  snapTime,
  type Track,
  type Layer,
  type Pose,
  type Project,
} from './model';
import { bounds, enclosing, snapMove, type Guide } from './arrange';
import type { Bands } from './runtime';
import { toast } from '../store/feedback';

type Handle = 'move' | 'rotate' | 'nw' | 'ne' | 'sw' | 'se';
interface Gesture {
  handle: Handle;
  id: string;
  pose: Pose;
  start: { x: number; y: number };
  group: string;
  preserve: boolean;
}

/** Resize around the opposite corner in the layer's own coordinate system. */
export function transform(g: Gesture, x: number, y: number, shift: boolean): Partial<Pose> {
  const { pose: p, handle, start } = g;
  const dx = x - start.x,
    dy = y - start.y;
  if (handle === 'move') return { x: p.x + dx, y: p.y + dy };
  if (handle === 'rotate') {
    const angle = Math.atan2(y - p.y, x - p.x) - Math.atan2(start.y - p.y, start.x - p.x);
    const rotation = p.rotation + (Math.atan2(Math.sin(angle), Math.cos(angle)) * 180) / Math.PI;
    return { rotation: shift ? Math.round(rotation / 15) * 15 : rotation };
  }
  const a = (p.rotation * Math.PI) / 180,
    c = Math.cos(a),
    s = Math.sin(a);
  const horiz = handle.endsWith('e') ? 1 : -1,
    vert = handle.startsWith('s') ? 1 : -1;
  let width = clamp(p.width + (dx * c + dy * s) * horiz, 2, 32768);
  let height = clamp(p.height + (dy * c - dx * s) * vert, 2, 32768);
  if (g.preserve !== shift) {
    const factor = Math.min(
      32768 / Math.max(p.width, p.height),
      Math.max(width / p.width, height / p.height),
    );
    width = p.width * factor;
    height = p.height * factor;
  }
  const u = (horiz * (width - p.width)) / 2,
    v = (vert * (height - p.height)) / 2;
  return { x: p.x + c * u - s * v, y: p.y + s * u + c * v, width, height };
}

export type Camera = { zoom: number; x: number; y: number };
export const resetCamera: Camera = { zoom: 1, x: 0, y: 0 };
export function zoomAt(view: Camera, zoom: number, x = 0, y = 0): Camera {
  const k = clamp(zoom, 0.25, 8),
    ratio = k / view.zoom;
  return { zoom: k, x: x - (x - view.x) * ratio, y: y - (y - view.y) * ratio };
}
export type SpacePan = { down: boolean; used: boolean };
export type PoseEdits = Map<string, Partial<Pose>>;
export function transformGroup(
  start: Map<string, Pose>,
  box: Pose,
  patch: Partial<Pose>,
): PoseEdits {
  const result: PoseEdits = new Map();
  if (start.size === 1) {
    for (const id of start.keys()) result.set(id, patch);
    return result;
  }
  const dx = (patch.width ?? box.width) / box.width,
    dy = (patch.height ?? box.height) / box.height;
  const angle = ((patch.rotation ?? 0) * Math.PI) / 180,
    c = Math.cos(angle),
    s = Math.sin(angle);
  for (const [id, p] of start) {
    const u = (p.x - box.x) * dx,
      v = (p.y - box.y) * dy;
    result.set(id, {
      x: (patch.x ?? box.x) + u * c - v * s,
      y: (patch.y ?? box.y) + u * s + v * c,
      ...(patch.width !== undefined ? { width: p.width * dx, height: p.height * dy } : {}),
      ...(patch.rotation !== undefined ? { rotation: p.rotation + patch.rotation } : {}),
    });
  }
  return result;
}
interface Props {
  canvas: RefObject<HTMLCanvasElement | null>;
  painter: RefObject<Painter | null>;
  preserveMedia: boolean;
  doc: Project;
  dir: string;
  layer?: Layer;
  selected: string[];
  time: number;
  playing: boolean;
  preview: boolean;
  target?: { width: number; height: number };
  panelWidth: number;
  view: Camera;
  setView: (view: Camera) => void;
  space: MutableRefObject<SpacePan>;
  grid: boolean;
  snap: boolean;
  demo: boolean;
  audio?: Bands;
  pause: () => void;
  select: (ids: string[]) => void;
  change: (patch: PoseEdits, group: string) => void;
  onText: () => void;
  context: (x: number, y: number, ids: string[]) => void;
  onPoster: (name: string, url: string) => void;
}
export function Stage({
  canvas,
  painter,
  preserveMedia,
  doc,
  dir,
  layer,
  selected,
  time: elapsed,
  playing,
  preview,
  target,
  panelWidth,
  view,
  setView,
  space,
  grid,
  snap,
  demo,
  audio,
  pause,
  select,
  change,
  onText,
  context,
  onPoster,
}: Props) {
  const time = loopTime(elapsed, doc.duration);
  const viewport = useRef<HTMLDivElement>(null);
  const drag = useRef<(Gesture & { startPoses: Map<string, Pose> }) | null>(null);
  const pan = useRef<{ x: number; y: number } | null>(null);
  const [area, setArea] = useState([0, 0]);
  const [revision, setRevision] = useState(0);
  const [failed, setFailed] = useState<string[]>([]);
  const [pointer, setPointer] = useState({ x: 0, y: 0 });
  const [guides, setGuides] = useState<Guide[]>([]);
  const surface = preview && target?.width && target.height ? target : doc;
  const scale =
    Math.max(
      0.001,
      Math.min(
        (area[0] - (preview ? 0 : 62)) / surface.width,
        (area[1] - (preview ? 0 : 76)) / surface.height,
      ),
    ) * (preview ? 1 : view.zoom);
  const resolution = Math.min(
    1,
    Math.max(1280, area[0] * (window.devicePixelRatio || 1)) /
      Math.max(surface.width, surface.height),
    (preview ? 4096 : 2560) / Math.max(surface.width, surface.height),
  );
  const visible = doc.layers.filter((l) => !l.hidden && selected.includes(l.id));
  const movable = visible.filter((l) => !l.locked);
  const outline = movable.length ? movable : visible;
  const box =
    outline.length && !preview && !playing
      ? outline.length === 1
        ? poseAt(outline[0], time)
        : enclosing(outline.map((l) => bounds(poseAt(l, time))))
      : null;
  const cell = Math.max(1, Math.round(doc.width / 24));
  const drawPoster = useRef(onPoster);
  drawPoster.current = onPoster;
  const measure = useCallback(() => {
    const el = viewport.current;
    if (!el) return;
    const { clientWidth: w, clientHeight: h } = el;
    setArea((size) => (size[0] === w && size[1] === h ? size : [w, h]));
  }, []);
  // WebKit can deliver ResizeObserver after the next zoom gesture. Measure
  // changes we control before paint so Fit and wheel zoom use the new layout.
  useLayoutEffect(() => measure(), [measure, panelWidth, preview]);
  useLayoutEffect(() => {
    const observer = new ResizeObserver(measure);
    observer.observe(viewport.current!);
    return () => observer.disconnect();
  }, [measure]);
  useLayoutEffect(() => {
    if (!canvas.current) return;
    const player = createPainter(canvas.current, {
      resolve: (asset) => convertFileSrc(dir + '/assets/' + asset),
      crossOrigin: true,
      redraw: () => setRevision((n) => n + 1),
      problem: (asset) => setFailed((old) => (old.includes(asset) ? old : [...old, asset])),
      decoded: (asset, media) => {
        setFailed((old) => (old.includes(asset) ? old.filter((a) => a !== asset) : old));
        if (media.tagName !== 'VIDEO') return;
        try {
          const pic = document.createElement('canvas');
          pic.width = 72;
          pic.height = 44;
          pic.getContext('2d')?.drawImage(media, 0, 0, 72, 44);
          drawPoster.current(asset, pic.toDataURL('image/jpeg', 0.8));
        } catch {
          /* A non-exportable frame keeps its video icon. */
        }
      },
    });
    painter.current = player;
    return () => {
      player.dispose();
      painter.current = null;
    };
  }, [dir, canvas, painter]);
  useLayoutEffect(() => {
    const beat = (period: number) => Math.pow(1 - (elapsed % period) / period, 3);
    painter.current?.draw(doc, elapsed, {
      playing,
      preserveMedia,
      cover: preview,
      pointer: preview || playing ? pointer : undefined,
      audio: demo ? { bass: beat(520), mid: beat(260), treble: beat(130) } : audio,
    });
  }, [
    doc,
    painter,
    preserveMedia,
    elapsed,
    playing,
    preview,
    revision,
    pointer,
    demo,
    dir,
    resolution,
    audio,
    surface.width,
    surface.height,
  ]);
  const wheelView = useRef(view);
  wheelView.current = view;
  useEffect(() => {
    const el = viewport.current;
    if (!el || preview) return;
    const wheel = (e: WheelEvent) => {
      e.preventDefault();
      const b = el.getBoundingClientRect();
      const dz = e.deltaY * (e.deltaMode === 1 ? 16 : 1);
      const v = wheelView.current;
      wheelView.current = zoomAt(
        v,
        v.zoom * Math.exp(-clamp(dz, -160, 160) * 0.002),
        e.clientX - b.left - b.width / 2,
        e.clientY - b.top - b.height / 2,
      );
      setView(wheelView.current);
    };
    el.addEventListener('wheel', wheel, { passive: false });
    return () => el.removeEventListener('wheel', wheel);
  }, [preview, setView]);
  const point = (e: { clientX: number; clientY: number }) => {
    const b = canvas.current!.getBoundingClientRect();
    return {
      x: ((e.clientX - b.left) * surface.width) / b.width,
      y: ((e.clientY - b.top) * surface.height) / b.height,
    };
  };
  function members(id: string) {
    const l = doc.layers.find((l) => l.id === id);
    return l?.group
      ? doc.layers.filter((item) => !item.locked && item.group === l.group).map((item) => item.id)
      : [id];
  }
  const down = (e: PointerEvent<HTMLDivElement>) => {
    if (preview) return;
    if (e.button === 1 || (e.button === 0 && space.current.down)) {
      e.preventDefault();
      space.current.used = true;
      pan.current = { x: e.clientX - view.x, y: e.clientY - view.y };
      e.currentTarget.setPointerCapture(e.pointerId);
      e.currentTarget.classList.add('panning');
      return;
    }
    if (e.button !== 0) return;
    e.preventDefault();
    pause();
    e.currentTarget.focus({ preventScroll: true });
    const handle = (e.target as HTMLElement).closest<HTMLElement>('[data-handle]')?.dataset
      .handle as Handle | undefined;
    const start = point(e);
    const inside = start.x >= 0 && start.y >= 0 && start.x <= doc.width && start.y <= doc.height;
    const id = handle
      ? outline[0]?.id
      : inside
        ? hitLayer(doc.layers, time, start.x, start.y)
        : undefined;
    if (!id) {
      select([]);
      return;
    }
    if (!handle && (e.shiftKey || e.ctrlKey || e.metaKey)) {
      select(selected.includes(id) ? selected.filter((s) => s !== id) : [...selected, id]);
      return;
    }
    const ids = selected.includes(id) ? selected : members(id);
    select(ids);
    const group = doc.layers.filter((l) => !l.locked && !l.hidden && ids.includes(l.id));
    if (!group.length) return;
    const affected: Track[] =
      handle === 'rotate'
        ? group.length > 1
          ? ['rotation', 'position']
          : ['rotation']
        : !handle || handle === 'move'
          ? ['position']
          : ['position', 'size'];
    const at = playing ? snapTime(time, doc.duration) : time;
    if (group.some((l) => !canEditTracks(l, at, ...affected))) {
      toast.error('Select an existing key or remove one before moving this layer.');
      return;
    }
    const poses = new Map(group.map((l) => [l.id, poseAt(l, at)]));
    const pose =
      group.length === 1 ? poses.get(group[0].id)! : enclosing([...poses.values()].map(bounds));
    e.currentTarget.setPointerCapture(e.pointerId);
    drag.current = {
      handle: handle ?? 'move',
      id,
      start,
      pose,
      startPoses: poses,
      preserve: group.length > 1 || ['image', 'video'].includes(group[0].kind),
      group: 'drag:' + e.timeStamp,
    };
  };
  const move = (e: PointerEvent<HTMLDivElement>) => {
    if (pan.current) {
      setView({ ...view, x: e.clientX - pan.current.x, y: e.clientY - pan.current.y });
      return;
    }
    const { x, y } = point(e);
    const g = drag.current;
    if (!g) {
      if ((playing || preview) && doc.layers.some((l) => l.depth))
        setPointer({
          x: clamp((2 * x) / surface.width - 1, -1, 1),
          y: clamp((2 * y) / surface.height - 1, -1, 1),
        });
      return;
    }
    const patch = transform(g, x, y, e.shiftKey);
    if (g.handle === 'move' && snap && !e.altKey) {
      const other = doc.layers
        .filter((l) => !l.hidden && !g.startPoses.has(l.id) && l.kind !== 'particles')
        .map((l) => bounds(poseAt(l, time)));
      const result = snapMove({ ...g.pose, ...patch }, other, doc, scale, grid ? cell : 0);
      patch.x = result.x;
      patch.y = result.y;
      setGuides(result.guides);
    } else if (guides.length) setGuides([]);
    change(transformGroup(g.startPoses, g.pose, patch), g.group);
  };
  const end = () => {
    drag.current = null;
    pan.current = null;
    viewport.current?.classList.remove('panning');
    setGuides([]);
  };
  const problem = doc.layers.find((l) => l.asset && failed.includes(l.asset));
  return (
    <div
      className="cr-stage"
      ref={viewport}
      tabIndex={0}
      aria-label="Canvas workspace"
      onPointerDown={down}
      onPointerMove={move}
      onPointerUp={end}
      onPointerCancel={end}
      onLostPointerCapture={end}
      onContextMenu={(e) => {
        e.preventDefault();
        if (preview) return;
        const p = point(e),
          id = hitLayer(doc.layers, time, p.x, p.y);
        if (!id) return;
        const ids = selected.includes(id) ? selected : members(id);
        select(ids);
        context(e.clientX, e.clientY, ids);
      }}
      onDoubleClick={(e) => {
        if (preview) return;
        const p = point(e),
          id = hitLayer(doc.layers, time, p.x, p.y);
        const target = doc.layers.find((l) => l.id === id);
        if (target) {
          select([target.id]);
          if (target.kind === 'text' && !target.locked) onText();
        }
      }}
    >
      <div
        className="cr-art"
        aria-label="Wallpaper canvas"
        role="application"
        tabIndex={0}
        style={{
          width: surface.width * scale,
          height: surface.height * scale,
          transform:
            'translate(-50%,-50%) translate(' +
            (preview ? 0 : view.x) +
            'px,' +
            (preview ? 0 : view.y) +
            'px)',
        }}
      >
        <canvas
          ref={canvas}
          width={Math.max(1, Math.round(surface.width * resolution))}
          height={Math.max(1, Math.round(surface.height * resolution))}
        />
        {grid && !preview && (
          <i
            aria-hidden="true"
            className="cr-grid"
            style={{ backgroundSize: cell * scale + 'px ' + cell * scale + 'px' }}
          />
        )}
        {box && (
          <div
            className={'cr-outline' + (!movable.length ? ' locked' : '')}
            style={{
              left: box.x * scale,
              top: box.y * scale,
              width: box.width * scale,
              height: box.height * scale,
              transform: 'translate(-50%,-50%) rotate(' + box.rotation + 'deg)',
            }}
          >
            {!movable.length ? (
              <Lock size={14} />
            ) : (
              <>
                {(['nw', 'ne', 'sw', 'se'] as const).map((h) => (
                  <span
                    key={h}
                    data-handle={h}
                    title="Drag to resize. Shift toggles proportions."
                  />
                ))}
                {(layer?.kind === 'particles' || movable.length > 1) && (
                  <span data-handle="move" title="Move selection">
                    <Move size={14} />
                  </span>
                )}
                <span data-handle="rotate" title="Drag to rotate. Shift snaps to 15°.">
                  <RotateCw size={12} />
                </span>
              </>
            )}
          </div>
        )}
        {guides.map(({ axis, at, gap }, i) => (
          <i
            key={i}
            className={'cr-guide-' + axis + (gap ? ' gap' : '')}
            style={axis === 'x' ? { left: at * scale } : { top: at * scale }}
          />
        ))}
        {guides.some((g) => g.gap) && <span className="cr-equal">Equal spacing</span>}
        {!doc.layers.length && !preview && (
          <div className="cr-stage-hint">Add a layer or drop an image or video here</div>
        )}
      </div>
      {problem && !preview && (
        <div className="cr-problem" role="alert">
          Cannot decode “{problem.name}”. Try another image or video format.
        </div>
      )}
    </div>
  );
}
