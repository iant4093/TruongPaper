import { poseAt } from './runtime';

export type Kind = 'image' | 'video' | 'text' | 'shape' | 'particles';
export type Weather = 'dust' | 'rain' | 'snow' | 'fog' | 'sparks';
export type Shape = 'rectangle' | 'ellipse' | 'ridge' | 'triangle';
export type Ease = 'linear' | 'smooth' | 'in' | 'out' | 'hold';
export type Control = 'visible' | 'color' | 'text' | 'opacity';
export interface Pose {
  x: number;
  y: number;
  width: number;
  height: number;
  rotation: number;
  opacity: number;
}
export interface Key extends Pose {
  time: number;
  ease: Ease;
}
export interface Layer extends Pose {
  id: string;
  name: string;
  kind: Kind;
  hidden: boolean;
  locked: boolean;
  asset?: string;
  fit: 'cover' | 'contain' | 'stretch';
  color: string;
  gradient: string;
  angle: number;
  shape: Shape;
  radius: number;
  text: string;
  font: string;
  fontSize: number;
  bold: boolean;
  align: 'left' | 'center' | 'right';
  weather: Weather;
  count: number;
  speed: number;
  blend: 'source-over' | 'screen' | 'multiply' | 'overlay' | 'lighter';
  bloom: number;
  light: number;
  water: number;
  depth: number;
  audio: number;
  band: 'bass' | 'mid' | 'treble';
  keys: Key[];
  controls: Control[];
}

export interface Project {
  version: 1;
  title: string;
  width: number;
  height: number;
  background: string;
  duration: number;
  fps: number;
  layers: Layer[];
}

export const MAX_LAYERS = 100;
export const MAX_KEYS = 200;
export const fonts = [
  'Arial',
  'Georgia',
  'Trebuchet MS',
  'Verdana',
  'Courier New',
  'Times New Roman',
];
export const dimensions = [
  ['Landscape', 1920, 1080],
  ['Ultrawide', 2560, 1080],
  ['Portrait', 1080, 1920],
  ['Square', 1080, 1080],
  ['4K', 3840, 2160],
] as const;
export const clamp = (n: number, lo: number, hi: number) => Math.min(hi, Math.max(lo, n));
export function newId(bytes = 8) {
  return Array.from(crypto.getRandomValues(new Uint8Array(bytes)), (n) =>
    n.toString(16).padStart(2, '0'),
  ).join('');
}

export function blank(title = 'Untitled wallpaper'): Project {
  return {
    version: 1,
    title,
    width: 1920,
    height: 1080,
    background: '#101521',
    duration: 10000,
    fps: 30,
    layers: [],
  };
}

const labels = {
  image: 'Image',
  video: 'Video',
  shape: 'Shape',
  text: 'Text',
  particles: 'Particles',
};
export function layerOf(
  kind: Kind,
  project: Pick<Project, 'width' | 'height'>,
  patch: Partial<Layer> = {},
): Layer {
  const { width: w, height: h } = project;
  const unit = Math.min(w, h);
  return {
    id: newId(),
    kind,
    name: labels[kind],
    hidden: false,
    locked: false,
    fit: 'cover',
    x: w / 2,
    y: h / 2,
    width: kind === 'text' ? w * 0.66 : kind === 'shape' ? unit * 0.42 : w,
    height: kind === 'text' ? unit * 0.22 : kind === 'shape' ? unit * 0.42 : h,
    rotation: 0,
    opacity: 100,
    color: kind === 'shape' ? '#9280ff' : '#ffffff',
    gradient: '',
    angle: 90,
    shape: 'rectangle',
    radius: 0,
    text: 'Your text',
    font: 'Arial',
    fontSize: Math.round(unit * 0.1),
    bold: true,
    align: 'center',
    weather: 'dust',
    count: 110,
    speed: 1,
    blend: 'source-over',
    bloom: 0,
    light: 0,
    water: 0,
    depth: 0,
    audio: 0,
    band: 'bass',
    keys: [],
    controls: [],
    ...patch,
  };
}

export const poseFields = ['x', 'y', 'width', 'height', 'rotation', 'opacity'] as const;
export function poseOf(layer: Pose): Pose {
  const { x, y, width, height, rotation, opacity } = layer;
  return { x, y, width, height, rotation, opacity };
}

export const snapTime = (ms: number, duration: number) =>
  clamp(Math.round(ms / 10) * 10, 0, duration);

export function setKey(
  layer: Layer,
  time: number,
  patch: Partial<Pose> & { ease?: Ease } = {},
): Layer {
  const prev = layer.keys.find((k) => k.time === time);
  if (!prev && layer.keys.length >= MAX_KEYS) return layer;
  const key = { ...poseAt(layer, time), time, ease: prev?.ease ?? 'smooth', ...patch };
  return {
    ...layer,
    keys: [...layer.keys.filter((k) => k.time !== time), key].sort((a, b) => a.time - b.time),
  };
}

export function moveKey(layer: Layer, from: number, to: number): Layer {
  const key = layer.keys.find((k) => k.time === from);
  if (!key || layer.keys.some((k) => k.time === to)) return layer;
  return {
    ...layer,
    keys: layer.keys
      .map((k) => (k === key ? { ...k, time: to } : k))
      .sort((a, b) => a.time - b.time),
  };
}

export function removeKey(layer: Layer, time: number): Layer {
  return { ...layer, ...poseAt(layer, time), keys: layer.keys.filter((k) => k.time !== time) };
}

/** Once a layer has animation, a transform edit at the playhead writes just that pose. */
export function editLayer(layer: Layer, time: number, patch: Partial<Layer>): Layer {
  if (!layer.keys.length || !poseFields.some((k) => patch[k] !== undefined))
    return { ...layer, ...patch };
  const changes = { ...patch };
  const pose: Partial<Pose> = {};
  for (const k of poseFields) {
    if (changes[k] !== undefined) {
      pose[k] = changes[k];
      delete changes[k];
    }
  }
  return setKey({ ...layer, ...changes }, time, pose);
}

export function duplicate(layer: Layer): Layer {
  const move = (p: Pose) => ({ x: p.x + 24, y: p.y + 24 });
  return {
    ...layer,
    ...move(layer),
    keys: layer.keys.map((k) => ({ ...k, ...move(k) })),
    id: newId(),
    locked: false,
    name: layer.name.slice(0, 74) + ' copy',
  };
}

export function resize(project: Project, width: number, height: number): Project {
  const sx = width / project.width,
    sy = height / project.height;
  const scale = (p: Pose) => ({
    x: p.x * sx,
    y: p.y * sy,
    width: p.width * sx,
    height: p.height * sy,
  });
  return {
    ...project,
    width,
    height,
    layers: project.layers.map((l) => ({
      ...l,
      ...scale(l),
      fontSize: clamp(Math.round(l.fontSize * Math.min(sx, sy)), 1, 2000),
      keys: l.keys.map((k) => ({ ...k, ...scale(k) })),
    })),
  };
}

export function retime(project: Project, duration: number): Project {
  return {
    ...project,
    duration,
    layers: project.layers.map((l) => ({
      ...l,
      keys: l.keys
        .map((k) => ({ ...k, time: Math.round((k.time * duration) / project.duration) }))
        .filter((k, i, keys) => !i || k.time !== keys[i - 1].time),
    })),
  };
}

/** Read a data document, never HTML or a script from another wallpaper. */
export function readProject(input: Partial<Project>): Project {
  if (input?.version !== 1 || !Array.isArray(input.layers) || input.layers.length > MAX_LAYERS)
    throw new Error('This project requires a different version of Creator.');
  const p = { ...blank(), ...input };
  if (
    !Number.isInteger(p.width) ||
    !Number.isInteger(p.height) ||
    p.width < 64 ||
    p.height < 64 ||
    p.width > 8192 ||
    p.height > 8192 ||
    !Number.isInteger(p.duration) ||
    p.duration < 1000 ||
    p.duration > 600000 ||
    ![15, 24, 30, 60].includes(p.fps) ||
    typeof p.title !== 'string' ||
    !/^#[0-9a-f]{6}$/i.test(p.background)
  )
    throw new Error('Invalid canvas settings.');
  const ids = new Set<string>();
  p.layers = input.layers.map((raw) => {
    if (!Object.hasOwn(labels, raw.kind)) throw new Error('Unknown layer type.');
    const l = layerOf(raw.kind, p, raw);
    if (
      !/^[a-z0-9]{1,32}$/.test(l.id) ||
      ids.has(l.id) ||
      typeof l.name !== 'string' ||
      typeof l.text !== 'string' ||
      typeof l.font !== 'string' ||
      !Array.isArray(l.controls) ||
      !Array.isArray(l.keys) ||
      l.keys.length > MAX_KEYS ||
      ![l, ...l.keys].every(
        (k) => poseFields.every((f) => Number.isFinite(k[f])) && k.width > 0 && k.height > 0,
      ) ||
      !l.keys.every(
        (k, i) =>
          Number.isInteger(k.time) &&
          k.time >= 0 &&
          k.time <= p.duration &&
          (!i || k.time > l.keys[i - 1].time),
      ) ||
      ![
        l.count,
        l.speed,
        l.bloom,
        l.depth,
        l.light,
        l.angle,
        l.radius,
        l.audio,
        l.water,
        l.fontSize,
      ].every(Number.isFinite) ||
      !/^#[0-9a-f]{6}$/i.test(l.color) ||
      (l.gradient && !/^#[0-9a-f]{6}$/i.test(l.gradient)) ||
      (['image', 'video'].includes(l.kind) &&
        !/^[a-z0-9]{1,64}\.(png|jpg|jpeg|webp|gif|mp4|webm|mov|mkv)$/.test(l.asset ?? ''))
    ) {
      throw new Error('Creator could not read a layer in this project.');
    }
    ids.add(l.id);
    return l;
  });
  return p;
}
