import { useRef, useState } from 'react';
import {
  ArrowDown,
  ArrowUp,
  Copy,
  Diamond,
  Eye,
  EyeOff,
  GripVertical,
  Image,
  Lock,
  LockOpen,
  Monitor,
  Shapes,
  Sparkles,
  Trash2,
  Type,
  Video,
} from 'lucide-react';
import { MAX_LAYERS, type Kind, type Layer } from './model';

const icons = { image: Image, video: Video, text: Type, shape: Shapes, particles: Sparkles };
const types = [
  ['image', 'Image'],
  ['video', 'Video'],
  ['text', 'Text'],
  ['shape', 'Shape'],
  ['particles', 'Particles'],
] as const;
interface Props {
  layers: Layer[];
  selected?: Layer;
  select: (id: string | null) => void;
  add: (kind: Kind) => void;
  change: (id: string, patch: Partial<Layer>) => void;
  reorder: (from: number, to: number, group?: string) => void;
  remove: () => void;
  clone: () => void;
}

export function LayerList({
  layers,
  selected,
  select,
  add,
  change,
  reorder,
  remove,
  clone,
}: Props) {
  const index = layers.findIndex((l) => l.id === selected?.id);
  const full = layers.length >= MAX_LAYERS;
  const [dragged, setDragged] = useState<string | null>(null);
  const group = useRef('');
  return (
    <aside className="cr-left">
      <div className="cr-add">
        <h4>Add layer</h4>
        <div>
          {types.map(([kind, label]) => {
            const Icon = icons[kind];
            return (
              <button
                key={kind}
                disabled={full}
                aria-label={'Add ' + label.toLowerCase()}
                title={full ? 'Layer limit reached' : 'Add ' + label.toLowerCase()}
                onClick={() => add(kind)}
              >
                <Icon size={17} />
                {label}
              </button>
            );
          })}
        </div>
      </div>
      <div className="cr-layer-heading">
        <h4>Layers</h4>
        <small>{layers.length}</small>
      </div>
      <div
        className="cr-stack"
        onPointerMove={(e) => {
          if (!dragged || !e.currentTarget.hasPointerCapture(e.pointerId)) return;
          const target = document
            .elementFromPoint(e.clientX, e.clientY)
            ?.closest<HTMLElement>('[data-index]');
          const from = layers.findIndex((l) => l.id === dragged);
          if (target && from >= 0 && Number(target.dataset.index) !== from)
            reorder(from, Number(target.dataset.index), group.current);
        }}
        onLostPointerCapture={() => setDragged(null)}
      >
        {!layers.length && <small>Images, text and effects stack here. Drag to reorder.</small>}
        {layers
          .map((l, i) => {
            const Icon = icons[l.kind];
            return (
              <div
                key={l.id}
                data-index={i}
                className={
                  'cr-layer' +
                  (l === selected ? ' selected' : '') +
                  (l.id === dragged ? ' dragging' : '') +
                  (l.hidden ? ' hidden-layer' : '')
                }
              >
                <span
                  className="cr-grip"
                  title="Drag to reorder"
                  onPointerDown={(e) => {
                    if (e.button !== 0 || l.locked) return;
                    e.preventDefault();
                    const stack = e.currentTarget.closest('.cr-stack');
                    stack?.setPointerCapture(e.pointerId);
                    group.current = 'drag:' + e.timeStamp;
                    select(l.id);
                    setDragged(l.id);
                  }}
                >
                  <GripVertical size={12} />
                </span>
                <button aria-pressed={l === selected} onClick={() => select(l.id)} title={l.name}>
                  <Icon size={14} />
                  <span>{l.name || l.kind}</span>
                  {l.keys.length > 0 ? <Diamond size={9} fill="currentColor" /> : null}
                </button>
                <button
                  className="cr-icon"
                  title={l.locked ? 'Unlock' : 'Lock'}
                  aria-label={(l.locked ? 'Unlock ' : 'Lock ') + l.name}
                  onClick={() => change(l.id, { locked: !l.locked })}
                >
                  {l.locked ? <Lock size={13} /> : <LockOpen size={13} />}
                </button>
                <button
                  className="cr-icon"
                  title={l.hidden ? 'Show' : 'Hide'}
                  aria-label={(l.hidden ? 'Show ' : 'Hide ') + l.name}
                  onClick={() => change(l.id, { hidden: !l.hidden })}
                >
                  {l.hidden ? <EyeOff size={14} /> : <Eye size={14} />}
                </button>
              </div>
            );
          })
          .reverse()}
      </div>
      <div className="cr-stack-actions">
        <button
          className="cr-icon"
          aria-label="Move up"
          title="Move up"
          disabled={index < 0 || index === layers.length - 1 || selected?.locked}
          onClick={() => reorder(index, index + 1)}
        >
          <ArrowUp size={15} />
        </button>
        <button
          className="cr-icon"
          aria-label="Move down"
          title="Move down"
          disabled={index <= 0 || selected?.locked}
          onClick={() => reorder(index, index - 1)}
        >
          <ArrowDown size={15} />
        </button>
        <button
          className="cr-icon"
          aria-label="Duplicate layer"
          title="Duplicate layer (Ctrl/⌘ D)"
          disabled={!selected || full}
          onClick={clone}
        >
          <Copy size={15} />
        </button>
        <button
          className="cr-icon"
          aria-label="Delete layer"
          title="Delete layer"
          disabled={!selected || selected.locked}
          onClick={remove}
        >
          <Trash2 size={15} />
        </button>
      </div>
      <button className="cr-canvas-settings" aria-pressed={!selected} onClick={() => select(null)}>
        <Monitor size={15} />
        Canvas settings
      </button>
    </aside>
  );
}
