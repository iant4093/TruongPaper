import { blank, layerOf, setKey, type Layer, type Project } from './model';

function backdrop(project: Project, color: string, gradient: string) {
  return layerOf('shape', project, {
    name: 'Sky',
    width: 1920,
    height: 1080,
    color,
    gradient,
    locked: true,
  });
}
function drift(l: Layer, dx: number, dy: number, duration: number) {
  let layer = setKey(l, 0);
  layer = setKey(layer, duration / 2, { x: l.x + dx, y: l.y + dy });
  return setKey(layer, duration, { x: l.x, y: l.y });
}

function sunset() {
  const p = blank('Afterglow');
  p.duration = 16000;
  const shape = (patch: Partial<Layer>) => layerOf('shape', p, patch);
  p.layers = [
    backdrop(p, '#342361', '#ff7847'),
    layerOf('particles', p, {
      name: 'Sunset haze',
      weather: 'fog',
      x: 1150,
      y: 690,
      width: 2120,
      height: 715,
      count: 24,
      speed: 0.22,
      color: '#ff9a5c',
      opacity: 34,
      locked: true,
    }),
    layerOf('particles', p, {
      name: 'Embers',
      color: '#ffeed4',
      weather: 'dust',
      count: 148,
      opacity: 76,
      speed: 0.5,
    }),
    drift(
      shape({
        name: 'Sun',
        shape: 'ellipse',
        x: 1150,
        y: 565,
        width: 528,
        height: 528,
        color: '#fff5ae',
        gradient: '#ff9761',
        bloom: 96,
        depth: 9,
        controls: ['color'],
      }),
      0,
      -62,
      p.duration,
    ),
    shape({
      name: 'Far hills',
      shape: 'ridge',
      width: 2120,
      height: 480,
      y: 773,
      x: 938,
      color: '#ac435b',
      gradient: '#5d2255',
      depth: 17,
    }),
    shape({
      name: 'Foothills',
      shape: 'ridge',
      width: 2600,
      height: 585,
      y: 896,
      x: 738,
      color: '#552553',
      gradient: '#21183b',
      depth: 28,
    }),
    shape({
      name: 'Lake',
      y: 920,
      height: 322,
      width: 1920,
      color: '#af455f',
      gradient: '#271738',
      locked: true,
    }),
    shape({
      name: 'Reflection',
      x: 1150,
      y: 857,
      height: 190,
      width: 91,
      shape: 'triangle',
      rotation: 180,
      opacity: 61,
      water: 92,
      color: '#f15232',
      gradient: '#fff4a1',
      blend: 'screen',
    }),
    shape({
      name: 'Shore',
      shape: 'ridge',
      width: 3000,
      height: 520,
      y: 1167,
      x: 864,
      color: '#34143b',
      gradient: '#100e20',
      depth: 50,
    }),
    layerOf('particles', p, {
      name: 'Mist',
      weather: 'fog',
      count: 9,
      opacity: 38,
      height: 185,
      y: 769,
      speed: 1.5,
      color: '#ffb494',
      controls: ['visible'],
    }),
  ];
  return p;
}

function orbit() {
  const p = blank('Orbit');
  p.duration = 24000;
  const disk = (patch: Partial<Layer>) => layerOf('shape', p, { shape: 'ellipse', ...patch });
  p.layers = [
    backdrop(p, '#0a0e20', '#262651'),
    layerOf('particles', p, {
      name: 'Stars',
      count: 590,
      speed: 0.14,
      color: '#dce6ff',
      opacity: 95,
      depth: -14,
    }),
    layerOf('particles', p, {
      name: 'Nebula',
      weather: 'fog',
      count: 30,
      height: 1080,
      width: 2250,
      rotation: -18,
      color: '#685dee',
      opacity: 47,
      speed: 0.45,
    }),
    disk({
      name: 'Halo',
      width: 808,
      height: 808,
      y: 522,
      color: '#96e6ff',
      gradient: '#a277ff',
      angle: 146,
      bloom: 100,
      audio: 24,
      controls: ['color'],
    }),
    disk({
      name: 'Planet',
      width: 800,
      height: 800,
      x: 973,
      y: 524,
      color: '#0e132c',
      gradient: '#261d56',
      angle: 135,
      audio: 24,
    }),
    drift(
      disk({
        name: 'Moon',
        x: 1320,
        y: 288,
        width: 172,
        height: 172,
        color: '#f6e6fe',
        gradient: '#5637ac',
        angle: 135,
        depth: 45,
        bloom: 54,
      }),
      -465,
      -142,
      p.duration,
    ),
    layerOf('text', p, {
      name: 'Title',
      text: 'O R B I T',
      y: 555,
      font: 'Arial',
      fontSize: 113,
      bold: false,
      depth: 22,
      controls: ['text', 'color'],
    }),
  ];
  return p;
}

function rain() {
  const p = blank('Blue hour');
  const block = (patch: Partial<Layer>) => layerOf('shape', p, patch);
  p.layers = [
    backdrop(p, '#071532', '#3ea4ae'),
    layerOf('particles', p, {
      name: 'Clouds',
      weather: 'fog',
      count: 24,
      color: '#80ffe2',
      opacity: 55,
    }),
    block({
      name: 'Moon',
      x: 644,
      y: 376,
      width: 356,
      height: 356,
      shape: 'ellipse',
      color: '#b8fbf6',
      bloom: 80,
      gradient: '#5fb9c8',
      controls: ['color'],
    }),
    block({
      name: 'Mountain',
      y: 815,
      width: 2150,
      height: 665,
      shape: 'ridge',
      depth: 18,
      color: '#32617b',
      gradient: '#23455f',
    }),
    block({
      name: 'Forest',
      x: 1194,
      y: 880,
      width: 2700,
      height: 713,
      shape: 'ridge',
      color: '#163454',
      gradient: '#081628',
      depth: 32,
    }),
    layerOf('particles', p, {
      name: 'Drifting fog',
      weather: 'fog',
      color: '#71d4ff',
      count: 36,
      y: 729,
      height: 560,
      opacity: 50,
    }),
    block({
      name: 'Near ridge',
      x: 1509,
      y: 1034,
      width: 3220,
      height: 644,
      shape: 'ridge',
      color: '#09152a',
      gradient: '#060d1c',
      depth: 55,
    }),
    layerOf('particles', p, {
      name: 'Rain',
      weather: 'rain',
      count: 410,
      opacity: 36,
      speed: 0.84,
      color: '#c0edff',
      controls: ['visible', 'opacity'],
    }),
  ];
  return p;
}

export const templates = [
  { name: 'Afterglow', description: 'Parallax · Water', create: sunset },
  { name: 'Orbit', description: 'Text · Audio response', create: orbit },
  { name: 'Blue hour', description: 'Rain · Fog', create: rain },
];
