import {
  useEffect,
  useLayoutEffect,
  useRef,
  useState,
  type RefObject,
  type PointerEvent,
} from 'react';
import { convertFileSrc } from '@tauri-apps/api/core';
import { RotateCw, Lock, Move } from 'lucide-react';
import { createPainter, loopTime, poseAt, hitLayer, type Painter } from './runtime';
import { clamp, type Layer, type Pose, type Project } from './model';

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

interface Props {
  canvas: RefObject<HTMLCanvasElement | null>;
  doc: Project;
  dir: string;
  layer: Layer | undefined;
  time: number;
  playing: boolean;
  preview: boolean;
  zoom: number;
  demo: boolean;
  pause: () => void;
  select: (id: string | null) => void;
  change: (id: string, patch: Partial<Layer>, group?: string) => void;
  onText: () => void;
}

export function Stage({
  canvas,
  doc,
  dir,
  layer,
  time: elapsed,
  playing,
  preview,
  zoom,
  demo,
  pause,
  select,
  change,
  onText,
}: Props) {
  const time = loopTime(elapsed, doc.duration);
  const viewport = useRef<HTMLDivElement>(null);
  const painter = useRef<Painter | null>(null);
  const drag = useRef<Gesture | null>(null);
  const [area, setArea] = useState([0, 0]);
  const [revision, setRevision] = useState(0);
  const [failed, setFailed] = useState<string[]>([]);
  const [pointer, setPointer] = useState({ x: 0, y: 0 });
  const [guides, setGuides] = useState({ x: false, y: false });
  const scale =
    Math.max(
      0.001,
      Math.min(
        (area[0] - (preview ? 0 : 62)) / doc.width,
        (area[1] - (preview ? 0 : 76)) / doc.height,
      ),
    ) * (preview ? 1 : zoom);
  const resolution = Math.min(
    1,
    Math.max(1280, area[0] * (window.devicePixelRatio || 1)) / Math.max(doc.width, doc.height),
    2560 / Math.max(doc.width, doc.height),
  );
  const view = layer && !layer.hidden && !preview && !playing ? poseAt(layer, time) : null;
  useLayoutEffect(() => {
    const el = viewport.current!;
    const sync = () => setArea([el.clientWidth, el.clientHeight]);
    sync();
    const observer = new ResizeObserver(sync);
    observer.observe(el);
    return () => observer.disconnect();
  }, []);
  useLayoutEffect(() => {
    if (!canvas.current) return;
    const player = createPainter(canvas.current, {
      resolve: (asset) => convertFileSrc(dir + '/assets/' + asset),
      crossOrigin: true,
      redraw: () => setRevision((n) => n + 1),
      problem: (asset) => setFailed((prev) => [...prev, asset]),
    });
    painter.current = player;
    return () => {
      player.dispose();
      painter.current = null;
    };
  }, [dir, canvas]);
  useLayoutEffect(() => {
    const beat = (period: number) => Math.pow(1 - (elapsed % period) / period, 3);
    painter.current?.draw(doc, elapsed, {
      playing,
      pointer: preview || playing ? pointer : undefined,
      audio: demo ? { bass: beat(520), mid: beat(260), treble: beat(130) } : undefined,
    });
  }, [doc, elapsed, playing, preview, revision, pointer, demo, dir, resolution]);
  useEffect(() => {
    if (!layer || layer.hidden || layer.locked) drag.current = null;
  }, [layer]);
  const point = (e: PointerEvent) => {
    const b = canvas.current!.getBoundingClientRect();
    return {
      x: ((e.clientX - b.left) * doc.width) / b.width,
      y: ((e.clientY - b.top) * doc.height) / b.height,
    };
  };
  const down = (e: PointerEvent<HTMLDivElement>) => {
    if (preview || e.button !== 0) return;
    e.preventDefault();
    pause();
    e.currentTarget.focus({ preventScroll: true });
    const handle = (e.target as HTMLElement).closest<HTMLElement>('[data-handle]')?.dataset
      .handle as Handle | undefined;
    const start = point(e);
    const id = handle ? layer?.id : hitLayer(doc.layers, time, start.x, start.y);
    select(id ?? null);
    const target = doc.layers.find((l) => l.id === id);
    if (!target || target.locked) return;
    e.currentTarget.setPointerCapture(e.pointerId);
    drag.current = {
      handle: handle ?? 'move',
      start,
      id: target.id,
      pose: poseAt(target, time),
      preserve: target.kind === 'image' || target.kind === 'video',
      group: 'drag:' + e.timeStamp,
    };
  };
  const move = (e: PointerEvent<HTMLDivElement>) => {
    const { x, y } = point(e);
    if (!drag.current) {
      if ((playing || preview) && doc.layers.some((l) => l.depth))
        setPointer({ x: (x / doc.width) * 2 - 1, y: (y / doc.height) * 2 - 1 });
      return;
    }
    const g = drag.current;
    const patch = transform(g, x, y, e.shiftKey);
    if (g.handle === 'move' && patch.x !== undefined && patch.y !== undefined) {
      const snapX = !e.altKey && Math.abs(patch.x - doc.width / 2) * scale < 5;
      const snapY = !e.altKey && Math.abs(patch.y - doc.height / 2) * scale < 5;
      if (snapX) patch.x = doc.width / 2;
      if (snapY) patch.y = doc.height / 2;
      setGuides({ x: snapX, y: snapY });
    }
    change(g.id, patch, g.group);
  };
  const end = () => {
    drag.current = null;
    setGuides({ x: false, y: false });
  };
  const problem = doc.layers.find((l) => l.asset && failed.includes(l.asset));
  return (
    <div
      className="cr-stage"
      ref={viewport}
      onPointerDown={(e) => {
        if (!preview && e.target === e.currentTarget) select(null);
      }}
    >
      <div
        className="cr-art"
        aria-label="Wallpaper canvas"
        role="application"
        tabIndex={0}
        style={{ width: doc.width * scale, height: doc.height * scale }}
        onPointerDown={down}
        onPointerMove={move}
        onPointerUp={end}
        onPointerCancel={end}
        onLostPointerCapture={end}
        onDoubleClick={() => {
          if (!preview && layer?.kind === 'text' && !layer.locked) onText();
        }}
      >
        <canvas
          ref={canvas}
          width={Math.max(1, Math.round(doc.width * resolution))}
          height={Math.max(1, Math.round(doc.height * resolution))}
        />
        {view && (
          <div
            className={'cr-outline' + (layer?.locked ? ' locked' : '')}
            style={{
              left: view.x * scale,
              top: view.y * scale,
              width: view.width * scale,
              height: view.height * scale,
              transform: 'translate(-50%,-50%) rotate(' + view.rotation + 'deg)',
            }}
          >
            {layer?.locked ? (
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
                {layer?.kind === 'particles' && (
                  <span data-handle="move" title="Move particles">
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
        {guides.x && <i className="cr-guide-x" />}
        {guides.y && <i className="cr-guide-y" />}
        {!doc.layers.length && !preview && (
          <div className="cr-stage-hint">Add a layer or drop an image or video here</div>
        )}
      </div>
      {problem && (
        <div className="cr-problem" role="alert">
          Cannot decode “{problem.name}”. Try another image or video format.
        </div>
      )}
    </div>
  );
}
