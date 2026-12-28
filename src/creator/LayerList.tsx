import {
  useEffect,
  useLayoutEffect,
  useRef,
  useState,
  type MouseEvent,
  type ReactNode,
} from 'react';
import { convertFileSrc } from '@tauri-apps/api/core';
import {
  ArrowDown,
  ArrowUp,
  ChevronDown,
  ChevronRight,
  Copy,
  Diamond,
  Eye,
  EyeOff,
  Focus,
  Folder,
  FolderPlus,
  GripVertical,
  Image,
  Lock,
  LockOpen,
  Monitor,
  Search,
  Shapes,
  Sparkles,
  Trash2,
  Type,
  Video,
  X,
} from 'lucide-react';
import { blank, MAX_LAYERS, type Kind, type Layer, type Project } from './model';
import { createPainter } from './runtime';
import { selectedGroup } from './arrange';
const icons = { image: Image, video: Video, text: Type, shape: Shapes, particles: Sparkles };
const types = [
  ['image', 'Image'],
  ['video', 'Video'],
  ['text', 'Text'],
  ['shape', 'Shape'],
  ['particles', 'Particles'],
] as const;

export type MenuPoint = { x: number; y: number; ids: string[] };
export interface LayerActions {
  pick: (ids: string[]) => void;
  rename: (id: string, name: string) => void;
  patch: (ids: string[], value: Partial<Layer>) => void;
  reorder: (ids: string[], to: number, group?: string) => void;
  remove: (ids: string[]) => void;
  clone: (ids: string[]) => void;
  group: (ids: string[]) => void;
  ungroup: (ids: string[]) => void;
  solo: (ids: string[]) => void;
  menu: (menu: MenuPoint | null) => void;
  editName: (id: string | null) => void;
}
interface Props {
  doc: Project;
  dir: string;
  selected: string[];
  solo: string[];
  renaming: string | null;
  posters: Record<string, string>;
  missing: string[];
  actions: LayerActions;
  add: (kind: Kind) => void;
  handle: ReactNode;
}

function Preview({ l, doc, src }: { l: Layer; doc: Project; src?: string }) {
  const ref = useRef<HTMLCanvasElement>(null);
  const background = doc.background;
  useEffect(() => {
    if (!ref.current) return;
    const painter = createPainter(ref.current);
    const thumb = {
      ...l,
      x: 36,
      y: 22,
      width: 64,
      height: 38,
      rotation: 0,
      opacity: 100,
      hidden: false,
      blend: 'source-over' as const,
      water: 0,
      bloom: 0,
      light: 0,
      fontSize: 24,
      keys: [],
      count: 18,
    };
    painter.draw({ ...blank(), background, width: 72, height: 44, layers: [thumb] }, 0);
    return () => painter.dispose();
  }, [l, background, src]);
  const Icon = icons[l.kind];
  if (src) return <img className="cr-mini" loading="lazy" src={src} alt="" />;
  if (l.asset) return <Icon size={14} />;
  return <canvas className="cr-mini" ref={ref} width={72} height={44} aria-hidden="true" />;
}

function Rename({
  label,
  value,
  onDone,
}: {
  label: string;
  value: string;
  onDone: (s: string) => void;
}) {
  const [draft, update] = useState(value);
  const closed = useRef(false);
  const finish = (name: string) => {
    if (!closed.current) {
      closed.current = true;
      onDone(name.trim() || value);
    }
  };
  return (
    <input
      className="cr-inline-name"
      aria-label={label}
      autoFocus
      onFocus={(e) => e.target.select()}
      value={draft}
      maxLength={80}
      onChange={(e) => update(e.target.value)}
      onBlur={() => finish(draft)}
      onKeyDown={(e) => {
        if (e.key === 'Enter') finish(draft);
        if (e.key === 'Escape') {
          e.preventDefault();
          finish(value);
        }
      }}
    />
  );
}

export function LayerList({
  doc,
  dir,
  selected,
  solo,
  renaming,
  posters,
  missing,
  actions,
  add,
  handle,
}: Props) {
  const layers = doc.layers,
    full = layers.length >= MAX_LAYERS;
  const drag = useRef<{ ids: string[]; group: string } | null>(null);
  const [dragging, setDragging] = useState(false);
  const [filter, setFilter] = useState('');
  const [closed, setClosed] = useState<string[]>([]);
  const filtered = filter.trim().toLowerCase();
  const rows = layers.filter((l) => selected.includes(l.id));
  const move = rows.length > 0 && rows.every((l) => !l.locked);
  const ids = (group: string) => layers.filter((l) => l.group === group).map((l) => l.id);
  // A range follows the displayed rows, skipping filtered and collapsed children.
  const rowIds: string[] = [];
  const select = (id: string, e: MouseEvent) => {
    if (e.shiftKey && selected.length) {
      const a = rowIds.indexOf(selected[selected.length - 1]),
        b = rowIds.indexOf(id);
      if (a >= 0) {
        // The list runs top to bottom, opposite the document's layer order.
        actions.pick(rowIds.slice(Math.min(a, b), Math.max(a, b) + 1).reverse());
        return;
      }
    }
    if (e.ctrlKey || e.metaKey)
      actions.pick(selected.includes(id) ? selected.filter((k) => k !== id) : [...selected, id]);
    else actions.pick([id]);
  };
  const open = (e: MouseEvent, ids: string[]) => {
    e.preventDefault();
    actions.pick(ids);
    actions.menu({ x: e.clientX, y: e.clientY, ids });
  };
  const grip = (list: string[], locked: boolean) => (
    <span
      className="cr-grip"
      title="Drag to reorder"
      onPointerDown={(e) => {
        if (locked || e.button !== 0) return;
        e.preventDefault();
        e.currentTarget.closest('.cr-stack')?.setPointerCapture(e.pointerId);
        drag.current = { ids: list, group: 'drag:' + e.timeStamp };
        setDragging(true);
        actions.pick(list);
      }}
    >
      <GripVertical size={12} />
    </span>
  );
  const elements: ReactNode[] = [];
  // Older documents can have non-adjacent members. Repeat their heading
  // rather than silently changing compositing order on open.
  let previousGroup: string | undefined;
  for (let i = layers.length - 1; i >= 0; i--) {
    const l = layers[i],
      active = selected.includes(l.id),
      group = l.group;
    const title = group ? (doc.groups?.[group] ?? 'Group') : '';
    if (filtered && !(l.name + ' ' + l.kind + ' ' + title).toLowerCase().includes(filtered))
      continue;
    if (group && previousGroup !== group) {
      const children = ids(group);
      const hidden = closed.includes(group) && !filtered;
      const members = layers.filter((p) => p.group === group);
      const allHidden = members.every((p) => p.hidden);
      elements.push(
        <div
          key={group + ':' + l.id}
          data-index={i}
          className={
            'cr-layer cr-group' + (children.every((id) => selected.includes(id)) ? ' selected' : '')
          }
          onContextMenu={(e) => open(e, children)}
        >
          {grip(
            children,
            members.some((l) => l.locked),
          )}
          {renaming === group ? (
            <Rename label="Rename group" value={title} onDone={(v) => actions.rename(group, v)} />
          ) : (
            <button
              title={title}
              aria-label={'Select group ' + title}
              onClick={() => actions.pick(children)}
              onDoubleClick={() => actions.editName(group)}
            >
              <Folder size={14} />
              <span>{title}</span>
              <small>{children.length}</small>
            </button>
          )}
          <button
            className="cr-icon"
            aria-label={(allHidden ? 'Show group ' : 'Hide group ') + title}
            onClick={() => actions.patch(children, { hidden: !allHidden })}
          >
            {allHidden ? <EyeOff size={13} /> : <Eye size={13} />}
          </button>
          <button
            className="cr-icon"
            aria-label={(hidden ? 'Expand ' : 'Collapse ') + title}
            onClick={() =>
              setClosed(hidden ? closed.filter((g) => g !== group) : [...closed, group])
            }
          >
            {hidden ? <ChevronRight size={13} /> : <ChevronDown size={13} />}
          </button>
        </div>,
      );
    }
    previousGroup = group;
    if (group && closed.includes(group) && !filtered && renaming !== l.id) continue;
    rowIds.push(l.id);
    const chosen = active ? selected : [l.id];
    const asset =
      l.asset && !missing.includes(l.asset)
        ? l.kind === 'image'
          ? convertFileSrc(dir + '/assets/' + l.asset)
          : posters[l.asset]
        : undefined;
    elements.push(
      <div
        key={l.id}
        data-index={i}
        data-layer={l.id}
        className={[
          'cr-layer',
          active ? 'selected' : '',
          dragging && active ? 'dragging' : '',
          group ? 'nested' : '',
          l.hidden || (solo.length && !solo.includes(l.id)) ? 'hidden-layer' : '',
        ].join(' ')}
        onContextMenu={(e) => open(e, chosen)}
      >
        {grip(chosen, l.locked || layers.some((p) => chosen.includes(p.id) && p.locked))}
        {renaming === l.id ? (
          <Rename label="Rename layer" value={l.name} onDone={(v) => actions.rename(l.id, v)} />
        ) : (
          <button
            aria-pressed={active}
            title={l.name}
            onClick={(e) => select(l.id, e)}
            onDoubleClick={() => actions.editName(l.id)}
          >
            <Preview l={l} doc={doc} src={asset} />
            <span>{l.name || l.kind}</span>
            {l.keys.length > 0 && <Diamond size={8} fill="currentColor" />}
          </button>
        )}
        <button
          className="cr-icon"
          title={l.locked ? 'Unlock' : 'Lock'}
          aria-label={(l.locked ? 'Unlock ' : 'Lock ') + l.name}
          onClick={() => actions.patch([l.id], { locked: !l.locked })}
        >
          {l.locked ? <Lock size={13} /> : <LockOpen size={13} />}
        </button>
        <button
          className="cr-icon"
          title="Show or hide. Alt-click to solo."
          aria-label={(l.hidden ? 'Show ' : 'Hide ') + l.name}
          onClick={(e) =>
            e.altKey ? actions.solo([l.id]) : actions.patch([l.id], { hidden: !l.hidden })
          }
        >
          {l.hidden ? <EyeOff size={14} /> : <Eye size={14} />}
        </button>
      </div>,
    );
  }
  const first = layers.indexOf(rows[0]),
    last = layers.indexOf(rows[rows.length - 1]);
  return (
    <aside className="cr-left">
      {handle}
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
                <Icon size={16} />
                {label}
              </button>
            );
          })}
        </div>
      </div>
      <div className="cr-layer-heading">
        <h4>Layers</h4>
        <small>{layers.length}</small>
        <button
          className="cr-icon"
          aria-label="Group selected layers"
          title="Group selected layers"
          disabled={!move || rows.length < 2 || !!selectedGroup(doc, rows)}
          onClick={() => actions.group(selected)}
        >
          <FolderPlus size={14} />
        </button>
      </div>
      <label className="cr-find">
        <Search size={13} />
        <input
          value={filter}
          onChange={(e) => setFilter(e.target.value)}
          aria-label="Find layers"
          placeholder="Find layers"
        />
        {filter && (
          <button className="cr-icon" aria-label="Clear layer search" onClick={() => setFilter('')}>
            <X size={12} />
          </button>
        )}
      </label>
      <div
        className="cr-stack"
        onPointerMove={(e) => {
          if (!drag.current || !e.currentTarget.hasPointerCapture(e.pointerId)) return;
          const target = document
            .elementFromPoint(e.clientX, e.clientY)
            ?.closest<HTMLElement>('[data-index]');
          const b = e.currentTarget.getBoundingClientRect();
          if (e.clientY < b.top + 18) e.currentTarget.scrollTop -= 9;
          if (e.clientY > b.bottom - 18) e.currentTarget.scrollTop += 9;
          if (target && !drag.current.ids.includes(layers[Number(target.dataset.index)]?.id))
            actions.reorder(drag.current.ids, Number(target.dataset.index), drag.current.group);
        }}
        onLostPointerCapture={() => {
          drag.current = null;
          setDragging(false);
        }}
      >
        {elements.length ? (
          elements
        ) : (
          <small>
            {layers.length
              ? 'No matching layers.'
              : 'Drag to reorder layers. Shift-click to select a range.'}
          </small>
        )}
      </div>
      <div className="cr-stack-actions">
        <button
          className="cr-icon"
          aria-label="Move up"
          title="Move up"
          disabled={!move || last >= layers.length - 1}
          onClick={() => actions.reorder(selected, last + 1)}
        >
          <ArrowUp size={15} />
        </button>
        <button
          className="cr-icon"
          aria-label="Move down"
          title="Move down"
          disabled={!move || first <= 0}
          onClick={() => actions.reorder(selected, first - 1)}
        >
          <ArrowDown size={15} />
        </button>
        <button
          className="cr-icon"
          title="Solo selection in the editor"
          aria-label="Solo layers"
          aria-pressed={!!solo.length}
          disabled={!rows.length && !solo.length}
          onClick={() => actions.solo(solo.length ? [] : selected)}
        >
          <Focus size={15} />
        </button>
        <button
          className="cr-icon"
          aria-label="Duplicate layer"
          title="Duplicate layer"
          disabled={!rows.length || layers.length + rows.length > MAX_LAYERS}
          onClick={() => actions.clone(selected)}
        >
          <Copy size={15} />
        </button>
        <button
          className="cr-icon"
          aria-label="Delete layer"
          title="Delete layer"
          disabled={!move}
          onClick={() => actions.remove(selected)}
        >
          <Trash2 size={15} />
        </button>
      </div>
      <button
        className="cr-canvas-settings"
        aria-pressed={!rows.length}
        onClick={() => actions.pick([])}
      >
        <Monitor size={15} />
        Canvas settings
      </button>
    </aside>
  );
}

export function LayerMenu({
  doc,
  point,
  actions,
  solo,
}: {
  doc: Project;
  point: MenuPoint;
  actions: LayerActions;
  solo: string[];
}) {
  const ref = useRef<HTMLDivElement>(null);
  const selected = doc.layers.filter((l) => point.ids.includes(l.id));
  const group = selected[0]?.group;
  const grouped = group && selected.every((l) => l.group === group);
  const locked = selected.some((l) => l.locked);
  const hidden = selected.every((l) => l.hidden);
  useLayoutEffect(() => {
    const el = ref.current!,
      box = el.getBoundingClientRect();
    el.style.left = Math.max(4, Math.min(point.x, innerWidth - box.width - 8)) + 'px';
    el.style.top = Math.max(4, Math.min(point.y, innerHeight - box.height - 8)) + 'px';
    const previous = document.activeElement;
    el.querySelector<HTMLButtonElement>('button:enabled')?.focus();
    return () => {
      if (el.contains(document.activeElement) && previous instanceof HTMLElement)
        previous.focus({ preventScroll: true });
    };
  }, [point]);
  useEffect(() => {
    const outside = (e: globalThis.PointerEvent) => {
      if (!ref.current?.contains(e.target as Node)) actions.menu(null);
    };
    const navigate = (e: KeyboardEvent) => {
      if (e.key === 'Escape' || e.key === 'Tab') {
        if (e.key === 'Escape') e.preventDefault();
        actions.menu(null);
        return;
      }
      const el = ref.current;
      if (!el || !['ArrowDown', 'ArrowUp', 'Home', 'End'].includes(e.key)) return;
      const items = Array.from(el.querySelectorAll<HTMLButtonElement>('button:enabled'));
      const current = items.findIndex((item) => item === document.activeElement);
      const next =
        e.key === 'Home'
          ? 0
          : e.key === 'End'
            ? items.length - 1
            : (current + (e.key === 'ArrowDown' ? 1 : -1) + items.length) % items.length;
      e.preventDefault();
      items[next]?.focus();
    };
    document.addEventListener('pointerdown', outside, true);
    document.addEventListener('keydown', navigate, true);
    return () => {
      document.removeEventListener('pointerdown', outside, true);
      document.removeEventListener('keydown', navigate, true);
    };
  }, [actions]);
  function option(name: string, fn: () => void, disabled = false) {
    return (
      <button
        role="menuitem"
        disabled={disabled}
        onClick={() => {
          actions.menu(null);
          fn();
        }}
      >
        {name}
      </button>
    );
  }
  return (
    <div
      role="menu"
      aria-label="Layer actions"
      className="cr-context"
      ref={ref}
      onContextMenu={(e) => e.preventDefault()}
    >
      {selected.length === 1 && option('Rename', () => actions.editName(selected[0].id))}
      {grouped && option('Rename group', () => actions.editName(group))}
      {option(solo.length ? 'Show all layers' : 'Solo selection', () =>
        actions.solo(solo.length ? [] : point.ids),
      )}
      {option(hidden ? 'Show' : 'Hide', () => actions.patch(point.ids, { hidden: !hidden }))}
      {option(locked ? 'Unlock' : 'Lock', () => actions.patch(point.ids, { locked: !locked }))}
      {selected.length > 1 &&
        !selectedGroup(doc, selected) &&
        option('Group selection', () => actions.group(point.ids), locked)}
      {selected.some((l) => l.group) && option('Ungroup', () => actions.ungroup(point.ids), locked)}
      {option(
        'Duplicate',
        () => actions.clone(point.ids),
        doc.layers.length + selected.length > MAX_LAYERS,
      )}
      {option('Delete', () => actions.remove(point.ids), locked)}
    </div>
  );
}
