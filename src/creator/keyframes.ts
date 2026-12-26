import {
  canKey,
  curveOf,
  poseOf,
  removeKey,
  setKey,
  tracksOf,
  type Ease,
  type Key,
  type Pose,
  type Project,
  type Track,
} from './model';

export type KeyRef = { id: string; time: number; track: Track };
export type KeyClip = KeyRef & { pose: Pose; ease: Ease };
export const keyToken = (item: KeyRef) => [item.id, item.time, item.track].join(':');
export function refs(id: string, key: Key, track?: Track): KeyRef[] {
  return (track ? [track] : tracksOf(key)).map((track) => ({ id, time: key.time, track }));
}
export function captureKeys(project: Project, selection: KeyRef[]): KeyClip[] {
  const selected = new Set(selection.map(keyToken));
  const result: KeyClip[] = [];
  for (const l of project.layers)
    for (const k of l.keys)
      for (const ref of refs(l.id, k)) {
        if (selected.has(keyToken(ref)))
          result.push({ ...ref, pose: poseOf(k), ease: curveOf(k, ref.track) });
      }
  return result;
}

export function deleteKeys(doc: Project, selection: KeyRef[]): Project {
  const remove = new Map<string, Map<number, Track[]>>();
  for (const ref of selection) {
    let row = remove.get(ref.id);
    if (!row) remove.set(ref.id, (row = new Map()));
    row.set(ref.time, [...(row.get(ref.time) ?? []), ref.track]);
  }
  return {
    ...doc,
    layers: doc.layers.map((l) => {
      if (l.locked || !remove.has(l.id)) return l;
      for (const [time, list] of remove.get(l.id)!) l = removeKey(l, time, list);
      return l;
    }),
  };
}

export type KeyResult = { doc: Project; selection: KeyRef[] } | { error: string };
export function placeKeys(
  doc: Project,
  clip: KeyClip[],
  offset: number,
  move = false,
  targetId?: string,
): KeyResult {
  if (!clip.length) return { error: 'Select keyframes first.' };
  const shifted = clip.map((k) => ({ ...k, id: targetId ?? k.id, time: k.time + offset }));
  if (shifted.some((k) => k.time < 0 || k.time > doc.duration))
    return { error: 'These keys would fall outside the loop.' };
  const base = move ? deleteKeys(doc, clip) : doc;
  const layers = new Map(base.layers.map((l) => [l.id, l]));
  for (const k of shifted) {
    const l = layers.get(k.id);
    if (!l || l.locked) return { error: 'Select an unlocked destination layer.' };
    if (!canKey(l, k.time)) return { error: 'Layer has reached its 200-key limit.' };
    const existing = l.keys.find((at) => at.time === k.time);
    if (existing && tracksOf(existing).includes(k.track))
      return { error: 'There is already a key here. Choose another time.' };
    layers.set(l.id, setKey(l, k.time, { ...k.pose, ease: k.ease }, [k.track]));
  }
  return {
    doc: { ...base, layers: [...layers.values()] },
    selection: shifted.map(({ id, time, track }) => ({ id, time, track })),
  };
}
