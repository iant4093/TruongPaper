import {
  canEditTracks,
  duplicate,
  editLayer,
  MAX_LAYERS,
  newId,
  type Layer,
  type Pose,
  type Project,
} from './model';
import { poseAt } from './runtime';

export type Box = { left: number; right: number; top: number; bottom: number };
export function bounds(p: Pose): Box {
  const a = (p.rotation * Math.PI) / 180,
    c = Math.abs(Math.cos(a)),
    s = Math.abs(Math.sin(a));
  const x = (c * p.width + s * p.height) / 2,
    y = (s * p.width + c * p.height) / 2;
  return { left: p.x - x, right: p.x + x, top: p.y - y, bottom: p.y + y };
}
export function enclosing(boxes: Box[]): Pose {
  const left = Math.min(...boxes.map((b) => b.left)),
    right = Math.max(...boxes.map((b) => b.right));
  const top = Math.min(...boxes.map((b) => b.top)),
    bottom = Math.max(...boxes.map((b) => b.bottom));
  return {
    x: (left + right) / 2,
    y: (top + bottom) / 2,
    width: right - left,
    height: bottom - top,
    rotation: 0,
    opacity: 100,
  };
}

export type Arrange =
  'left' | 'right' | 'top' | 'bottom' | 'center-x' | 'center-y' | 'space-x' | 'space-y';
export function arrange(doc: Project, ids: string[], time: number, mode: Arrange) {
  const rows = doc.layers
    .filter((l) => ids.includes(l.id) && !l.locked)
    .map((l) => ({ l, p: poseAt(l, time) }));
  if (!rows.length || rows.some(({ l }) => !canEditTracks(l, time, 'position'))) return doc;
  const all =
    rows.length === 1
      ? { left: 0, top: 0, right: doc.width, bottom: doc.height }
      : bounds(enclosing(rows.map((r) => bounds(r.p))));
  const horizontal = ['left', 'right', 'center-x', 'space-x'].includes(mode);
  const axis = horizontal ? 'x' : 'y';
  const low = horizontal ? 'left' : 'top',
    high = horizontal ? 'right' : 'bottom';
  const distribution = mode.startsWith('space-');
  if (distribution && rows.length < 3) return doc;
  const size = (p: Pose) => bounds(p)[high] - bounds(p)[low];
  const gap =
    (all[high] - all[low] - rows.reduce((s, r) => s + size(r.p), 0)) / (rows.length - 1 || 1);
  let cursor = all[low];
  const result = new Map<string, Layer>();
  for (const { l, p } of rows.sort((a, b) => bounds(a.p)[low] - bounds(b.p)[low])) {
    const span = size(p);
    const v = distribution
      ? cursor + span / 2
      : mode === low
        ? all[low] + span / 2
        : mode === high
          ? all[high] - span / 2
          : (all[low] + all[high]) / 2;
    result.set(l.id, editLayer(l, time, { [axis]: v }));
    cursor += span + gap;
  }
  return { ...doc, layers: doc.layers.map((l) => result.get(l.id) ?? l) };
}
export function tidy(doc: Project): Project {
  if (!doc.groups) return doc;
  const groups = Object.fromEntries(
    Object.entries(doc.groups).filter(([id]) => doc.layers.some((l) => l.group === id)),
  );
  return { ...doc, groups };
}
// Selecting an entire group and pressing Ctrl+G again must not erase its name.
export function selectedGroup(doc: Project, rows: Layer[]) {
  const id = rows[0]?.group;
  return id &&
    rows.every((l) => l.group === id) &&
    doc.layers.filter((l) => l.group === id).length === rows.length
    ? id
    : undefined;
}
export function groupLayers(doc: Project, ids: string[], group = newId()) {
  const inside = doc.layers.filter((l) => ids.includes(l.id));
  if (inside.length < 2 || inside.some((l) => l.locked) || selectedGroup(doc, inside)) return doc;
  // Place the new group above the entire source block. Splitting that
  // block would put its lower members under the wrong header.
  const last = inside[inside.length - 1];
  let top = doc.layers.indexOf(last);
  while (last.group && doc.layers[top + 1]?.group === last.group) top++;
  const unselected = doc.layers.slice(0, top + 1).filter((l) => !ids.includes(l.id));
  return tidy({
    ...doc,
    groups: { ...doc.groups, [group]: 'Group ' + (Object.keys(doc.groups ?? {}).length + 1) },
    layers: [...unselected, ...inside.map((l) => ({ ...l, group })), ...doc.layers.slice(top + 1)],
  });
}
export function ungroup(doc: Project, ids: string[]) {
  const groups = new Set(
    doc.layers.filter((l) => l.group && ids.includes(l.id)).map((l) => l.group),
  );
  if (!groups.size || doc.layers.some((l) => l.locked && groups.has(l.group))) return doc;
  return tidy({
    ...doc,
    layers: doc.layers.map((l) =>
      l.group && groups.has(l.group) ? { ...l, group: undefined } : l,
    ),
  });
}
export function cloneLayers(doc: Project, ids: string[]) {
  const originals = doc.layers.filter((l) => ids.includes(l.id));
  if (!originals.length || originals.length + doc.layers.length > MAX_LAYERS) return null;
  const groups = { ...doc.groups };
  const copies = new Map<string, string>();
  const layers = originals.map((l) => {
    const copy = duplicate(l);
    if (l.group && originals.length > 1) {
      const id = copies.get(l.group) ?? newId();
      copies.set(l.group, id);
      groups[id] = (doc.groups?.[l.group] ?? 'Group').slice(0, 74) + ' copy';
      copy.group = id;
    } else delete copy.group;
    return copy;
  });
  return {
    doc: { ...doc, layers: [...doc.layers, ...layers], groups },
    ids: layers.map((l) => l.id),
  };
}
export function reorderLayers(doc: Project, ids: string[], to: number) {
  const moving = doc.layers.filter((l) => ids.includes(l.id));
  const target = doc.layers[to];
  if (!moving.length || !target || ids.includes(target.id) || moving.some((l) => l.locked))
    return doc;
  const up = doc.layers.indexOf(moving[0]) < to;
  const rest = doc.layers.filter((l) => !ids.includes(l.id));
  let index = rest.indexOf(target);
  const sameGroup = moving.every((l) => l.group === target.group);
  if (target.group && !sameGroup) {
    const indices = rest.flatMap((l, i) => (l.group === target.group ? [i] : []));
    index = up ? Math.max(...indices) : Math.min(...indices);
  }
  const bundle = moving.map((l) =>
    l.group && !sameGroup && rest.some((r) => r.group === l.group) ? { ...l, group: undefined } : l,
  );
  rest.splice(index + Number(up), 0, ...bundle);
  return tidy({ ...doc, layers: rest });
}

export type Guide = { axis: 'x' | 'y'; at: number; gap?: boolean };
export function snapMove(pose: Pose, others: Box[], doc: Project, scale: number, grid: number) {
  const own = bounds(pose);
  const guides: Guide[] = [];
  const axis = (axis: 'x' | 'y', lo: 'left' | 'top', hi: 'right' | 'bottom', full: number) => {
    let value = pose[axis],
      best = 5 / scale,
      lines: Guide[] = [];
    function candidate(delta: number, points: number[], gap = false) {
      if (Math.abs(delta) >= best) return;
      best = Math.abs(delta);
      value = pose[axis] + delta;
      lines = points.map((at) => ({ axis, at, gap }));
    }
    const points = [pose[axis], own[lo], own[hi]];
    for (const target of [full / 2, 0, full])
      for (const point of points) candidate(target - point, [target]);
    for (const box of others)
      for (const target of [box[lo], (box[lo] + box[hi]) / 2, box[hi]])
        for (const point of points) candidate(target - point, [target]);
    const perp = axis === 'x' ? (['top', 'bottom'] as const) : (['left', 'right'] as const);
    const near = others.filter((b) => b[perp[0]] <= own[perp[1]] && b[perp[1]] >= own[perp[0]]);
    const left = near.filter((b) => b[hi] <= own[lo] + 5 / scale).sort((a, b) => b[hi] - a[hi]);
    const right = near.filter((b) => b[lo] >= own[hi] - 5 / scale).sort((a, b) => a[lo] - b[lo]);
    if (left[0] && right[0])
      candidate((left[0][hi] + right[0][lo]) / 2 - pose[axis], [left[0][hi], right[0][lo]], true);
    if (left[1] && left[0][lo] > left[1][hi])
      candidate(
        left[0][hi] + left[0][lo] - left[1][hi] - own[lo],
        [left[1][hi], left[0][lo], left[0][hi]],
        true,
      );
    if (right[1] && right[1][lo] > right[0][hi])
      candidate(
        right[0][lo] - right[1][lo] + right[0][hi] - own[hi],
        [right[0][lo], right[0][hi], right[1][lo]],
        true,
      );
    if (grid)
      candidate(Math.round(pose[axis] / grid) * grid - pose[axis], [
        Math.round(pose[axis] / grid) * grid,
      ]);
    guides.push(...lines);
    return value;
  };
  return {
    x: axis('x', 'left', 'right', doc.width),
    y: axis('y', 'top', 'bottom', doc.height),
    guides,
  };
}
