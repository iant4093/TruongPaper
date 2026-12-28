// @vitest-environment jsdom
import { afterEach, beforeAll, describe, expect, it, vi } from 'vitest';
import {
  act,
  cleanup,
  fireEvent,
  render,
  renderHook,
  screen,
  waitFor,
} from '@testing-library/react';
import { installBrowserPreviewMocksIfNeeded } from '../src/dev/mockTauri';
import { useAppStore } from '../src/store/useAppStore';
import { useFeedback } from '../src/store/feedback';
import { CreatorView } from '../src/creator/CreatorView';
import type { WallpaperItem } from '../src/types/ipc';
import {
  blank,
  duplicate,
  editLayer,
  layerOf,
  moveKey,
  poseOf,
  readProject,
  removeKey,
  resize,
  retime,
  setKey,
} from '../src/creator/model';
import {
  animated,
  createFrameClock,
  createPainter,
  installPlayer,
  fontPixels,
  loopTime,
  hitLayer,
  poseAt,
  spectrum,
  withProperties,
} from '../src/creator/runtime';
import { templates } from '../src/creator/templates';
import { transform, transformGroup, zoomAt, resetCamera } from '../src/creator/Stage';
import {
  arrange,
  bounds,
  cloneLayers,
  enclosing,
  groupLayers,
  reorderLayers,
  snapMove,
  ungroup,
} from '../src/creator/arrange';
import { clearDraft, drainCreatorMedia, readDraft, writeDraft } from '../src/creator/draft';
import { captureKeys, refs, placeKeys, deleteKeys } from '../src/creator/keyframes';
import { CanvasSettings } from '../src/creator/Inspector';
import { Editor } from '../src/creator/Editor';
import { fresh, History, missingMedia, useProject } from '../src/creator/project';

const initial = useAppStore.getState();
beforeAll(() => {
  installBrowserPreviewMocksIfNeeded();
  vi.stubGlobal(
    'ResizeObserver',
    class {
      observe() {}
      disconnect() {}
    },
  );
  vi.spyOn(HTMLCanvasElement.prototype, 'getContext').mockImplementation(
    () =>
      new Proxy(
        {},
        {
          get: (_, key) =>
            String(key).includes('Gradient') ? () => ({ addColorStop() {} }) : () => {},
        },
      ) as never,
  );
  vi.spyOn(HTMLCanvasElement.prototype, 'toDataURL').mockReturnValue('data:image/jpeg;base64,/9j/');
});
afterEach(() => {
  cleanup();
  localStorage.clear();
  useAppStore.setState(initial, true);
});

describe('Creator data and player', () => {
  it('snaps screen-space edges, centres, grid and equal gaps without changing zoom focus', () => {
    const p = blank();
    const layer = layerOf('shape', p, { x: 100, y: 120, width: 60, height: 40 });
    const left = bounds(layer),
      right = bounds({ ...layer, x: 400 });
    expect(snapMove({ ...layer, x: 249 }, [left, right], p, 1, 0)).toMatchObject({
      x: 250,
      guides: expect.arrayContaining([expect.objectContaining({ gap: true, at: 130 })]),
    });
    expect(snapMove({ ...layer, x: 702 }, [left, right], p, 1, 0).x).toBe(700);
    expect(snapMove({ ...layer, x: 33 }, [], p, 1, 0).x).toBe(30);
    expect(snapMove({ ...layer, x: 33 }, [], p, 2, 0).x).toBe(33);
    expect(snapMove({ ...layer, x: 958, y: 541 }, [], p, 1, 0)).toMatchObject({ x: 960, y: 540 });
    expect(snapMove({ ...layer, x: 317 }, [], p, 1, 80).x).toBe(320);
    expect(zoomAt(resetCamera, 2, 140, 80)).toEqual({ zoom: 2, x: -140, y: -80 });
    expect(zoomAt(zoomAt(resetCamera, 2, 140, 80), 1, 140, 80)).toEqual(resetCamera);
    expect(zoomAt(resetCamera, 50).zoom).toBe(8);
  });
  it('arranges rotated bounds, moves groups together and leaves locked layers untouched', () => {
    const p = blank();
    p.layers = [100, 140, 500, 550].map((x, i) =>
      layerOf('shape', p, {
        x,
        y: 140,
        width: 70,
        height: 30,
        rotation: i === 1 ? 90 : 0,
        locked: i === 3,
      }),
    );
    const ids = p.layers.map((l) => l.id);
    const aligned = arrange(p, ids, 0, 'left');
    expect(aligned.layers.map((l) => Math.round(l.x))).toEqual([100, 80, 100, 550]);
    const spread = arrange(p, ids, 0, 'space-x');
    expect(spread.layers[1].x).toBeCloseTo(300);
    const two = [p.layers[0], p.layers[2]];
    const box = enclosing(two.map(bounds));
    const poses = new Map(two.map((l) => [l.id, poseOf(l)]));
    const rotate = transformGroup(poses, box, { rotation: 90 });
    expect(rotate.get(ids[0])?.x).toBeCloseTo(300);
    expect(rotate.get(ids[0])?.y).toBeCloseTo(-60);
    const grow = transformGroup(poses, box, { width: box.width * 2, height: box.height * 2 });
    expect(grow.get(ids[2])).toMatchObject({ x: 700, width: 140, height: 60 });
    expect(groupLayers(p, ids)).toBe(p);
    const grouped = groupLayers(p, ids.slice(0, 2), 'pair');
    expect(groupLayers(grouped, ids.slice(0, 2))).toBe(grouped);
    expect(reorderLayers(grouped, [ids[3]], 0)).toBe(grouped);
    const ordered = reorderLayers(grouped, [ids[2]], 1);
    expect(ordered.layers.map((l) => l.id)).toEqual([ids[2], ids[0], ids[1], ids[3]]);
    const copy = cloneLayers(grouped, ids.slice(0, 2))!;
    expect(copy.doc.layers[4].group).toBe(copy.doc.layers[5].group);
    expect(copy.doc.layers[4].group).not.toBe('pair');
    expect(ungroup(grouped, [ids[0]]).layers.every((l) => !l.group)).toBe(true);
  });
  it('validates group ownership and key channels in imported data', () => {
    const p = blank();
    const l = layerOf('shape', p);
    expect(() => readProject({ ...p, layers: [{ ...l, group: 'absent' }] })).toThrow();
    const bad = JSON.parse(JSON.stringify(setKey(l, 0)));
    bad.keys[0].tracks = ['no-such-track'];
    expect(() => readProject({ ...p, layers: [bad] })).toThrow();
    expect(() => readProject({ ...p, layers: [{ ...l, group: 'constructor' }] })).toThrow();
    expect(
      missingMedia({ ...p, layers: [{ ...l, kind: 'image', asset: 'a.png' }] }, ['a.png', 'b.png']),
    ).toEqual(['a.png']);
  });

  it('keeps both parts of a regrouped stack under their own headings', () => {
    const p = blank();
    p.layers = ['one', 'two', 'three', 'four'].map((name) => layerOf('shape', p, { name }));
    const ids = p.layers.map((l) => l.id);
    const original = groupLayers(p, ids, 'original');
    const regrouped = groupLayers(original, ids.slice(1, 3), 'pair');
    expect(regrouped.layers.map((l) => l.group)).toEqual(['original', 'original', 'pair', 'pair']);
    expect(regrouped.layers.map((l) => l.name)).toEqual(['one', 'four', 'two', 'three']);
    const clone = cloneLayers(regrouped, ids.slice(1, 3))!;
    const moved = reorderLayers(clone.doc, clone.ids, 1);
    expect(moved.layers.slice(-4).map((l) => l.group)).toEqual([
      'original',
      'original',
      'pair',
      'pair',
    ]);
    const history = new History(original);
    history.edit(regrouped);
    history.step(false);
    expect(history.doc).toBe(original);
  });
  it('keeps independent tracks, per-track easing and selected ranges across a round trip', () => {
    const p = blank();
    let l = layerOf('text', p, { x: 0, opacity: 100 });
    l = setKey(l, 0, { x: 10, ease: 'hold' }, ['position']);
    l = setKey(l, 1000, { x: 100 }, ['position']);
    l = setKey(l, 0, { opacity: 0, ease: 'linear' }, ['opacity']);
    l = setKey(l, 1000, { opacity: 100 }, ['opacity']);
    l = setKey(l, 400, { rotation: 30 }, ['rotation']);
    expect(poseAt(l, 500)).toMatchObject({ x: 10, opacity: 50, rotation: 30 });
    p.layers = [l];
    const project = readProject(JSON.parse(JSON.stringify(p)));
    const selected = l.keys.flatMap((k) =>
      k.tracks?.includes('position') ? refs(l.id, k, 'position') : [],
    );
    const clip = captureKeys(project, selected);
    expect(clip.length).toBe(2);
    expect(placeKeys(p, clip, 0)).toHaveProperty('error');
    expect(placeKeys(p, clip, 9200)).toHaveProperty('error');
    const move = placeKeys(p, clip, 500, true);
    if ('error' in move) throw new Error(move.error);
    const copy = placeKeys(move.doc, clip, 2000);
    if ('error' in copy) throw new Error(copy.error);
    expect(poseAt(copy.doc.layers[0], 2600)).toMatchObject({ x: 10, opacity: 100 });
    const result = deleteKeys(copy.doc, copy.selection);
    expect(result.layers[0].keys.map((k) => k.time)).toEqual([0, 400, 500, 1000, 1500]);
    expect(poseAt(result.layers[0], 500)).toMatchObject({ opacity: 50 });
  });
  it('does not round away nearby keys or compound temporary numeric drafts', () => {
    const p = blank();
    p.duration = 60000;
    p.layers = [
      setKey(setKey(setKey(layerOf('text', p, { fontSize: 100 }), 0), 10, { x: 123 }), 60000),
    ];
    let doc = p;
    const changes = (fn: (d: typeof p) => typeof p) => {
      doc = fn(doc);
    };
    const ui = render(<CanvasSettings doc={p} change={changes} />);
    const type = (label: string, values: string[]) => {
      const box = screen.getByLabelText(label);
      fireEvent.focus(box);
      for (const value of values) fireEvent.change(box, { target: { value } });
      fireEvent.blur(box);
      ui.rerender(<CanvasSettings doc={doc} change={changes} />);
    };
    type('Width', ['1', '19', '192', '1920']);
    expect(doc.layers[0].fontSize).toEqual(100);
    type('Duration', ['1', '10']);
    expect(doc.layers[0].keys.map((k) => k.time)).toEqual([0, 2, 10000]);
    expect(retime(doc, 1000).layers[0].keys.map((k) => k.time)).toEqual([0, 1, 1000]);
  });
  it('scales text consistently across presets, separate dimension edits and saved round trips', () => {
    const p = blank();
    p.layers = [layerOf('text', p, { fontSize: 100 })];
    const portrait = resize(p, 1080, 1920);
    const restore = (project: typeof p) => resize(readProject(project), p.width, p.height);
    expect(restore(portrait).layers[0].fontSize).toBe(100);
    for (const [w, h] of [
      [3840, 2160],
      [960, 540],
      [1247, 703],
    ]) {
      const direct = resize(p, w, h);
      const widthFirst = resize(resize(p, w, p.height), w, h);
      const heightFirst = resize(resize(p, p.width, h), w, h);
      const size = direct.layers[0].fontSize;
      expect(size).toBeCloseTo((100 * h) / 1080, 9);
      for (const version of [widthFirst, heightFirst]) {
        expect(version.layers[0].fontSize).toBeCloseTo(size, 9);
        expect(restore(version).layers[0].fontSize).toBeCloseTo(100, 9);
      }
    }
  });
  it('keeps the original size when an intermediate canvas hits a font limit', () => {
    const p = blank();
    p.layers = [1, 1300].map((fontSize) => layerOf('text', p, { fontSize }));
    const tall = resize(p, 1920, 1920);
    expect(fontPixels(tall.layers[1].fontSize)).toBe(2000);
    const portrait = resize(readProject(JSON.parse(JSON.stringify(tall))), 1080, 1920);
    expect(portrait.layers[1].fontSize).toBeCloseTo(1300);
    const small = resize(p, 64, 64);
    expect(fontPixels(small.layers[0].fontSize)).toBe(1);
    expect(resize(small, 1920, 1080).layers[0].fontSize).toBeCloseTo(1);
  });
  it('preserves all keyed poses at capacity and allows edits to an existing key', () => {
    let l = layerOf('shape', blank());
    for (let i = 0; i < 200; i++) l = setKey(l, i * 10);
    expect(editLayer(l, 3000, { x: 33 })).toBe(l);
    expect(poseAt(editLayer(l, 1000, { x: 33 }), 1000).x).toBe(33);
  });
  it.each(templates)('round trips $name including its animation', ({ create }) => {
    const p = create();
    expect(animated(p)).toBe(true);
    expect(readProject(JSON.parse(JSON.stringify(p)))).toEqual(p);
    expect(new Set(p.layers.map((l) => l.id)).size).toBe(p.layers.length);
  });
  it('keeps the requested frame rate across refresh rates and avoids bursts after sleep', () => {
    for (const hz of [60, 90, 120, 144, 165])
      for (const fps of [15, 24, 30, 60]) {
        const clock = createFrameClock();
        expect(clock(0, fps)).toBe(0);
        let frames = 0,
          elapsed = 0;
        for (let i = 1; i <= hz * 10; i++) {
          const dt = clock((i * 1000) / hz, fps);
          if (dt !== null) {
            frames++;
            elapsed += dt;
          }
        }
        expect(frames).toBe(10 * fps);
        expect(elapsed).toBeCloseTo(10000);
        expect(clock(30000, fps)).toBe(150);
        expect(clock(30001, fps)).toBeNull();
        expect(clock(30002, fps, true)).toBe(2);
      }
  });

  it('repeats transform keys without resetting the rain field or hiding the last key', () => {
    const project = blank();
    const rain = layerOf('particles', project, { weather: 'rain', count: 2 });
    project.layers = [setKey(setKey(rain, 0), project.duration, { x: 0, ease: 'linear' })];
    const target = document.createElement('canvas');
    const ctx = target.getContext('2d')!;
    const move = vi.fn(),
      translate = vi.fn();
    const canvas = {
      width: 1920,
      height: 1080,
      getContext: () =>
        new Proxy(ctx, {
          get: (o, k) =>
            k === 'moveTo' ? move : k === 'translate' ? translate : Reflect.get(o, k),
        }),
    } as unknown as HTMLCanvasElement;
    const painter = createPainter(canvas);
    painter.draw(project, 100);
    const start = move.mock.calls[0];
    const pose = translate.mock.calls[1];
    move.mockClear();
    translate.mockClear();
    painter.draw(project, project.duration + 100);
    expect(move.mock.calls[0]).not.toEqual(start);
    expect(translate.mock.calls[1]).toEqual(pose);
    expect(loopTime(project.duration, project.duration)).toBe(project.duration);
    painter.dispose();
  });

  it.each([15, 30, 60])('caps live %i fps paints independently of playback speed', (fps) => {
    const p = blank();
    p.fps = fps;
    const start = setKey(layerOf('shape', p, { x: 0 }), 0, { ease: 'linear' });
    p.layers = [setKey(start, p.duration, { x: 1000 })];
    const draw = vi.fn(),
      translate = vi.fn();
    const canvas = document.createElement('canvas');
    const ctx = canvas.getContext('2d')!;
    canvas.getContext = (() =>
      new Proxy(ctx, {
        get: (obj, key) =>
          key === 'setTransform' ? draw : key === 'translate' ? translate : Reflect.get(obj, key),
      })) as unknown as typeof canvas.getContext;
    let tick!: FrameRequestCallback;
    const raf = vi.spyOn(window, 'requestAnimationFrame').mockImplementation((f) => {
      tick = f;
      return 1;
    });
    const listen = vi.spyOn(window, 'addEventListener').mockImplementation(() => {});
    const player = window as unknown as {
      wallpaperPropertyListener?: { applyGeneralProperties(props: { fps: number }): void };
      __truongpaper_creator_update?: unknown;
      __truongpaper_fps_limit?: number;
      __truongpaper_frame_time?: number;
    };
    try {
      installPlayer(canvas, p);
      let frame = 0,
        elapsed = 0;
      for (const [cap, speed] of [
        [60, 1],
        [30, 0.5],
        [30, 1.5],
        [30, 2],
        [60, 3],
      ]) {
        player.wallpaperPropertyListener!.applyGeneralProperties({ fps: cap });
        draw.mockClear();
        for (let i = 0; i < 120; i++) {
          // Start as a standalone export, then simulate desktop speed adjustments.
          if (speed !== 1) player.__truongpaper_frame_time = (frame * 1000) / 120;
          tick(elapsed);
          elapsed += (1000 * speed) / 120;
          frame++;
        }
        const paints = Math.min(fps, cap);
        expect(draw).toHaveBeenCalledTimes(paints);
        const lastPaint = elapsed - (1000 * speed) / paints;
        expect(translate.mock.calls.at(-1)?.[0]).toBeCloseTo((1000 * lastPaint) / p.duration);
      }
    } finally {
      raf.mockRestore();
      listen.mockRestore();
      delete player.wallpaperPropertyListener;
      delete player.__truongpaper_creator_update;
      delete player.__truongpaper_fps_limit;
      delete player.__truongpaper_frame_time;
    }
  });

  it('interpolates, holds, moves keys without overwriting and removes the last key at its pose', () => {
    const l = layerOf('shape', blank(), { x: 0 });
    const start = setKey(l, 0, { ease: 'in' });
    const end = editLayer(start, 1000, { x: 100, rotation: 60, opacity: 50 });
    expect(poseAt(end, 500)).toMatchObject({ x: 25, rotation: 15, opacity: 87.5 });
    expect(poseAt(end, 5000).x).toBe(100);
    const hold = setKey(end, 0, { ease: 'hold' });
    expect(poseAt(hold, 999).x).toBe(0);
    expect(poseAt(hold, 1000).x).toBe(100);
    expect(moveKey(end, 1000, 0)).toBe(end);
    expect(moveKey(end, 1000, 600).keys.map((k) => k.time)).toEqual([0, 600]);
    expect(removeKey(removeKey(end, 0), 1000)).toMatchObject({ x: 100, keys: [] });
    expect(editLayer(end, 100, { name: 'Renamed' }).keys).toBe(end.keys);
    const copy = duplicate(end);
    expect(copy.id).not.toBe(l.id);
    expect(poseAt(copy, 500)).toMatchObject({ x: 49 });
  });
  it('keeps keyframes relative when changing size and duration', () => {
    const p = blank();
    const l = layerOf('shape', p);
    p.layers = [setKey(setKey(l, 0), p.duration, { x: p.width })];
    const result = retime(resize(p, 960, 540), 5000);
    expect(result.layers[0].keys[1]).toMatchObject({ time: 5000, x: 960, y: 270 });
    expect(p.layers[0].keys[1].time).toBe(10000);
  });
  it('hits the rotated shape through unused and locked areas', () => {
    const p = blank();
    const a = layerOf('shape', p, { x: 100, y: 100, width: 100, height: 40, rotation: 90 });
    const b = { ...a, id: 'b', locked: true };
    const c = layerOf('particles', p);
    expect(hitLayer([a, b, c], 0, 100, 142)).toBe(a.id);
    expect(hitLayer([a, b, c], 0, 142, 100)).toBe(c.id);
    expect(hitLayer([{ ...a, shape: 'ellipse' }], 0, 119, 148)).toBeNull();
    expect(hitLayer([{ ...a, shape: 'ridge' }], 0, 119, 100)).toBeNull();
    expect(hitLayer([{ ...a, hidden: true }], 0, 100, 100)).toBeNull();
  });
  it('rotates with snapping and resizes a rotated rectangle around a fixed corner', () => {
    const p = poseOf(
      layerOf('shape', blank(), { x: 100, y: 100, width: 100, height: 50, rotation: 90 }),
    );
    const drag = {
      handle: 'se' as const,
      id: 'layer',
      pose: p,
      start: { x: 75, y: 150 },
      preserve: false,
      group: 'drag:1',
    };
    const result = transform(drag, 65, 170, false);
    expect(result.width).toBeCloseTo(120);
    expect(result.height).toBeCloseTo(60);
    expect(result.x).toBeCloseTo(95);
    expect(result.y).toBeCloseTo(110);
    expect(
      transform({ ...drag, handle: 'rotate', start: { x: 100, y: 0 } }, 200, 104, true).rotation,
    ).toBe(180);
  });
  it('maps both stereo channels and only applies exposed properties without mutating the document', () => {
    const bins = Array(128).fill(0);
    bins[64] = 1;
    expect(spectrum(bins)).toEqual({ bass: 0.25, mid: 0, treble: 0 });
    const p = blank();
    const l = layerOf('text', p, { id: 'a', controls: ['text', 'color', 'opacity'], opacity: 48 });
    p.layers = [setKey(l, 0)];
    const out = withProperties(p, {
      tp_a_text: 'Hello',
      tp_a_color: '1 0.5 0',
      tp_a_visible: false,
      tp_a_opacity: 50,
    });
    expect(out.layers[0]).toMatchObject({
      text: 'Hello',
      color: '#ff8000',
      hidden: false,
      opacity: 24,
    });
    expect(poseAt(out.layers[0], 0).opacity).toBe(24);
    expect(p.layers[0].opacity).toBe(48);
    expect(animated(p)).toBe(false);
  });
  it('rejects invalid, ambiguous or external media references', () => {
    const p = blank();
    const l = layerOf('image', p, { asset: 'file.png' });
    for (const asset of ['../file.png', 'https://bad.example/photo.jpg', 'bad.svg', '/file.webm']) {
      expect(() => readProject({ ...p, layers: [{ ...l, asset }] })).toThrow();
    }
    expect(() => readProject({ ...p, layers: [l, l] })).toThrow();
    expect(() => readProject({ ...p, width: 0 })).toThrow();
  });
  it('undo coalesces a drag, then discards only the stale redo branch', () => {
    const h = new History(blank('A'));
    h.edit(blank('B'), 'drag:one');
    h.edit(blank('C'), 'drag:one');
    h.step(false);
    expect(h.doc.title).toBe('A');
    h.step(true);
    expect(h.doc.title).toBe('C');
    h.step(false);
    h.edit(blank('D'));
    h.step(true);
    expect(h.doc.title).toBe('D');
  });
});

const show = () =>
  render(<CreatorView request={null} onConsumed={() => {}} onEditing={() => {}} />);
const click = (name: string) => fireEvent.click(screen.getByRole('button', { name }));
const api21 = () =>
  (
    window as unknown as {
      __TAURI_INTERNALS__: {
        invoke(cmd: string, args?: Record<string, unknown>): Promise<unknown>;
      };
    }
  ).__TAURI_INTERNALS__;
const input21 = (label: string, value: string) => {
  const el = screen.getByLabelText(label);
  fireEvent.change(el, { target: { value } });
  fireEvent.blur(el);
};
function mockVideos() {
  const src = vi.spyOn(HTMLMediaElement.prototype, 'src', 'set');
  const pause = vi.spyOn(HTMLMediaElement.prototype, 'pause').mockImplementation(() => {});
  const load = vi.spyOn(HTMLMediaElement.prototype, 'load').mockImplementation(() => {});
  return {
    find: (name: string) =>
      src.mock.contexts.find(
        (el): el is HTMLVideoElement => el instanceof HTMLVideoElement && el.src.endsWith(name),
      ),
    firstFrame(video: HTMLVideoElement) {
      Object.defineProperties(video, {
        readyState: { value: 2 },
        videoWidth: { value: 1920 },
        videoHeight: { value: 1080 },
      });
      fireEvent.loadedData(video);
    },
    restore() {
      cleanup();
      src.mockRestore();
      pause.mockRestore();
      load.mockRestore();
    },
  };
}

describe('Creator workflow', () => {
  it.each(['filter', 'collapse'])(
    'limits Shift selection and deletion to rows in the layer list after %s',
    async (mode) => {
      const p = blank('Captions');
      p.groups = { art: 'Scenery' };
      const art = layerOf('image', p, { name: 'Mountain', group: 'art', asset: 'mountain.png' });
      p.layers = [
        layerOf('text', p, { name: 'Caption I' }),
        art,
        layerOf('text', p, { name: 'Caption II' }),
      ];
      const session = { ...fresh(p), saved: true, installDir: '/managed' };
      const ipc = vi.spyOn(api21(), 'invoke');
      const exit = vi.fn();
      try {
        render(<Editor session={session} exit={exit} />);
        if (mode === 'filter') input21('Find layers', 'caption');
        else click('Collapse Scenery');
        expect(screen.queryByRole('button', { name: 'Mountain' })).toBeNull();
        click('Caption II');
        fireEvent.click(screen.getByRole('button', { name: 'Caption I' }), { shiftKey: true });
        fireEvent.keyDown(document.body, { key: 'Delete' });
        expect(readDraft()?.project.layers).toEqual([art]);
        click('Back to projects');
        await waitFor(() => expect(exit).toHaveBeenCalled());
        expect(ipc.mock.calls.find(([cmd]) => cmd === 'creator_save')?.[1]?.project).toMatchObject({
          layers: [art],
        });
        expect(ipc.mock.calls.some(([cmd]) => cmd === 'creator_release_media')).toBe(false);
      } finally {
        ipc.mockRestore();
      }
    },
  );

  it('rejects competing opens during loading and editing, and isolates pending removals', async () => {
    const api = api21(),
      invoke = api.invoke;
    const create = async (title: string, text: string) => {
      const p = blank(title);
      p.layers = [layerOf('text', p, { text })];
      return (await invoke('creator_save', { ...fresh(p), create: true })) as WallpaperItem;
    };
    const a = await create('Mountain', 'Forest');
    const b = await create('Ocean', 'Sunset');
    useAppStore.setState({ wallpapers: [a, b], removingWallpaperIds: [b.wallpaperId] });
    let finish!: () => void;
    const pending = new Promise<void>((resolve) => {
      finish = resolve;
    });
    const ipc = vi.spyOn(api, 'invoke').mockImplementation(async (cmd, args) => {
      if (cmd === 'creator_open' && args?.wallpaperId === a.wallpaperId) await pending;
      return invoke(cmd, args);
    });
    const onOpening = vi.fn(),
      onConsumed = vi.fn(),
      onEditing = vi.fn();
    const gallery = (request: string | null) => (
      <CreatorView {...{ request, onOpening, onConsumed, onEditing }} />
    );
    try {
      const view = render(gallery(null));
      expect(screen.getByRole('button', { name: 'Ocean' }).matches(':disabled')).toBe(true);
      expect(screen.getByRole('button', { name: 'Duplicate Ocean' }).matches(':disabled')).toBe(
        true,
      );
      view.rerender(gallery(b.wallpaperId));
      expect(ipc.mock.calls.some(([c]) => c === 'creator_open')).toBe(false);
      view.rerender(gallery(null));
      act(() => useAppStore.setState({ removingWallpaperIds: [] }));
      click('Mountain');
      expect(onOpening).toHaveBeenLastCalledWith(true);
      view.rerender(gallery(b.wallpaperId));
      view.rerender(gallery(null));
      await act(async () => finish());
      await screen.findByLabelText('Project title');
      expect(onOpening).toHaveBeenLastCalledWith(false);
      view.rerender(gallery(b.wallpaperId));
      input21('Project title', 'Evergreen');
      await screen.findByText('Saved');
      expect(ipc.mock.calls.filter(([c]) => c === 'creator_open')).toHaveLength(1);
      const writes = ipc.mock.calls.filter(([c]) => c === 'creator_save');
      expect(writes).toHaveLength(1);
      expect(writes[0][1]).toMatchObject({
        wallpaperId: a.wallpaperId,
        create: false,
        project: { title: 'Evergreen', layers: [{ text: 'Forest' }] },
      });
      expect(
        await invoke('creator_open', { wallpaperId: b.wallpaperId, copy: false }),
      ).toMatchObject({ project: { title: 'Ocean', layers: [{ text: 'Sunset' }] } });
    } finally {
      finish();
      ipc.mockRestore();
    }
  });

  it.each([true, false])(
    'releases a duplicate completed after unmount (media: %s)',
    async (media) => {
      const p = blank('Duplicate source');
      p.layers = [media ? layerOf('video', p, { asset: 'clip.mp4' }) : layerOf('text', p)];
      const api = api21(),
        invoke = api.invoke;
      const item = (await invoke('creator_save', { ...fresh(p), create: true })) as WallpaperItem;
      useAppStore.setState({ wallpapers: [item] });
      let finish!: () => void;
      const pending = new Promise<void>((resolve) => {
        finish = resolve;
      });
      const copy = fresh(p);
      const ipc = vi.spyOn(api, 'invoke').mockImplementation(async (cmd, args) => {
        if (cmd === 'creator_open') {
          await pending;
          return copy;
        }
        return invoke(cmd, args);
      });
      const onOpening = vi.fn();
      try {
        const gallery = render(
          <CreatorView
            request={null}
            onOpening={onOpening}
            onConsumed={() => {}}
            onEditing={() => {}}
          />,
        );
        click('Duplicate Duplicate source');
        gallery.unmount();
        expect(onOpening).toHaveBeenLastCalledWith(false);
        await act(async () => finish());
        expect(ipc.mock.calls.find(([c]) => c === 'creator_release_media')?.[1]).toEqual({
          wallpaperId: copy.wallpaperId,
          candidates: media ? ['clip.mp4'] : [],
        });
        expect(ipc.mock.calls.some(([c]) => c === 'creator_save')).toBe(false);
      } finally {
        finish();
        ipc.mockRestore();
      }
    },
  );

  it('keeps removed files available for Undo, then checks them after a quit and any draft', async () => {
    const p = blank('Cleanup');
    p.layers = [layerOf('video', p, { asset: 'clip.mp4', name: 'Clip' })];
    const session = { ...fresh(p), installDir: '/mock', saved: true };
    const ipc = vi.spyOn(api21(), 'invoke');
    const videos = mockVideos();
    try {
      const editor = render(<Editor session={session} exit={() => {}} />);
      click('Clip');
      click('Delete layer');
      await screen.findByText('Saved');
      expect(ipc.mock.calls.some(([cmd]) => cmd === 'creator_release_media')).toBe(false);
      click('Undo');
      expect(readDraft()?.project.layers[0].asset).toBe('clip.mp4');
      editor.unmount();
      await drainCreatorMedia();
      expect(ipc.mock.calls.some(([cmd]) => cmd === 'creator_release_media')).toBe(false);
      clearDraft(session.wallpaperId);
      await drainCreatorMedia();
      await drainCreatorMedia();
      const cleanup = ipc.mock.calls.filter(([cmd]) => cmd === 'creator_release_media');
      expect(cleanup).toHaveLength(1);
      expect(cleanup[0][1]).toEqual({ wallpaperId: session.wallpaperId, candidates: ['clip.mp4'] });
    } finally {
      videos.restore();
      ipc.mockRestore();
    }
  });

  it('writes a complete thumbnail while the editor is soloing a hidden layer', async () => {
    const p = blank('Solo');
    p.layers = ['Base', 'Top'].map((text) => layerOf('text', p, { text, name: text }));
    const saved = { ...fresh(p), saved: true };
    const ipc = vi.spyOn(api21(), 'invoke');
    const paint = vi.fn();
    const contexts = vi.mocked(HTMLCanvasElement.prototype.getContext);
    const original = contexts.getMockImplementation()!;
    try {
      contexts.mockImplementation(function (this: HTMLCanvasElement, ...args) {
        const ctx = original.apply(this, args)!;
        return new Proxy(ctx, {
          get: (target, key) =>
            key === 'fillText' && this.width === 512 ? paint : Reflect.get(target, key),
        });
      });
      render(<Editor session={saved} exit={() => {}} />);
      fireEvent.click(screen.getByLabelText('Hide Top'), { altKey: true });
      click('Hide Top');
      await screen.findByText('Saved');
      expect(ipc.mock.calls.find(([cmd]) => cmd === 'creator_save')?.[1]?.preview).toEqual([
        255, 216, 255,
      ]);
      expect(paint.mock.calls.map(([text]) => text)).toEqual(['Base']);
    } finally {
      contexts.mockImplementation(original);
      ipc.mockRestore();
    }
  });
  it('retains a recoverable draft across teardown and clears it only after a native save', async () => {
    const session = { ...fresh(blank('Saved title')), saved: true };
    render(<Editor session={session} exit={() => {}} />);
    input21('Project title', 'New draft');
    expect(readDraft()?.project.title).toBe('New draft');
    cleanup();
    show();
    expect(screen.getByText('New draft')).toBeTruthy();
    click('Recover project');
    await screen.findByText('Saved');
    expect((screen.getByLabelText('Project title') as HTMLInputElement).value).toBe('New draft');
    expect(readDraft()).toBeNull();
    expect(
      useAppStore.getState().wallpapers.find((w) => w.wallpaperId === session.wallpaperId)?.title,
    ).toBe('New draft');
  });
  it('does not reopen a draft outside a managed project', () => {
    writeDraft('local:../imported', blank());
    expect(readDraft()).toBeNull();
  });
  it(
    'keeps undo from filling the last slot while media is being copied',
    { timeout: 15_000 },
    async () => {
      const p = blank('At capacity');
      p.layers = Array.from({ length: 100 }, (_, i) => layerOf('shape', p, { name: 'Item ' + i }));
      const session = { ...fresh(p), saved: true, installDir: '/managed' };
      const api = api21(),
        invoke = api.invoke;
      let finish!: (asset: string) => void;
      const pending = new Promise<string>((resolve) => {
        finish = resolve;
      });
      const ipc = vi.spyOn(api, 'invoke').mockImplementation(async (cmd, args) => {
        if (cmd === 'plugin:dialog|open') return ['new.png'];
        if (cmd === 'creator_add_asset') return pending;
        return invoke(cmd, args);
      });
      try {
        render(<Editor session={session} exit={() => {}} />);
        fireEvent.click(screen.getByTitle('Item 99'));
        fireEvent.keyDown(document.body, { key: 'Delete' });
        fireEvent.click(screen.getByLabelText('Add image'));
        await waitFor(() =>
          expect(ipc.mock.calls.some(([cmd]) => cmd === 'creator_add_asset')).toBe(true),
        );
        const undo = screen.getByLabelText('Undo');
        expect(undo.matches(':disabled')).toBe(true);
        fireEvent.click(undo);
        fireEvent.keyDown(document.body, { key: 'z', ctrlKey: true });
        await act(async () => finish('new.png'));
        const recovered = readProject(readDraft()!.project);
        expect(recovered.layers).toHaveLength(100);
        expect(recovered.layers.at(-1)?.asset).toBe('new.png');
      } finally {
        finish('new.png');
        ipc.mockRestore();
      }
    },
  );
  it('returns the managed directory to an import joining the first save before rerender', async () => {
    const session = fresh(blank('New project'));
    const canvas = { current: null };
    const ipc = vi.spyOn(api21(), 'invoke');
    try {
      const { result } = renderHook(() => useProject(session, canvas, {}));
      const { flush } = result.current;
      const dir = '/mock/' + session.wallpaperId;
      await act(async () => {
        expect(await Promise.all([flush(), flush()])).toEqual([dir, dir]);
      });
      expect(result.current.dir).toBe(dir);
      expect(ipc.mock.calls.filter(([cmd]) => cmd === 'creator_save')).toHaveLength(1);
    } finally {
      ipc.mockRestore();
    }
  });

  it.each(['decoded', 'paused', 'manual', 'timeout'])(
    'gives a new copy time for its first video thumbnail, with flush and timeout fallbacks (%s)',
    async (mode) => {
      const p = blank('Slow clip');
      p.layers = [layerOf('video', p, { asset: 'clip.mp4' })];
      const session = { ...fresh(p), installDir: '/managed' };
      const ipc = vi.spyOn(api21(), 'invoke');
      const videos = mockVideos();
      const writes = () => ipc.mock.calls.filter(([cmd]) => cmd === 'creator_save');
      vi.useFakeTimers();
      try {
        render(<Editor session={session} exit={() => {}} />);
        await act(async () => vi.advanceTimersByTimeAsync(500));
        expect(writes()).toHaveLength(0);
        expect(readDraft()?.project.layers[0].asset).toBe('clip.mp4');
        if (mode === 'decoded') videos.firstFrame(videos.find('clip.mp4')!);
        if (mode === 'paused') {
          const video = videos.find('clip.mp4')!;
          Object.defineProperty(video, 'duration', { value: 1.1 });
          videos.firstFrame(video);
          await act(async () => vi.advanceTimersByTimeAsync(200));
          expect(video.paused).toBe(true);
          expect(video.currentTime).toBeGreaterThan(0);
          expect(video.currentTime).toBeLessThan(0.04);
          expect(writes()).toHaveLength(0);
          expect(document.querySelector('.cr-layer img')).toBeNull();
          fireEvent.seeked(video);
          await act(async () => vi.advanceTimersByTimeAsync(30));
          expect(document.querySelector('.cr-layer img')).toBeTruthy();
        }
        if (mode === 'manual') fireEvent.keyDown(document.body, { key: 's', ctrlKey: true });
        await act(async () => vi.advanceTimersByTimeAsync(mode === 'timeout' ? 3000 : 100));
        expect(writes()).toHaveLength(1);
        expect(writes()[0][1]?.preview).toEqual([255, 216, 255]);
        expect(readDraft()).toBeNull();
        await act(async () => vi.advanceTimersByTimeAsync(3000));
        expect(writes()).toHaveLength(1);
      } finally {
        videos.restore();
        vi.useRealTimers();
        ipc.mockRestore();
      }
    },
  );

  it.each(['error', 'audio only', 'first frame'])(
    'keeps the current clip until a replacement video decodes (%s)',
    async (result) => {
      const p = blank('Motion');
      p.layers = [layerOf('video', p, { name: 'Clip', asset: 'good.mp4' })];
      const session = { ...fresh(p), installDir: '/managed', saved: true };
      const api = api21(),
        invoke = api.invoke;
      const ipc = vi.spyOn(api, 'invoke').mockImplementation(async (cmd, args) => {
        if (cmd === 'plugin:dialog|open') return 'picked.mp4';
        if (cmd === 'creator_add_asset') return 'replaced.mp4';
        return invoke(cmd, args);
      });
      const videos = mockVideos();
      const exit = vi.fn();
      try {
        render(<Editor session={session} exit={exit} />);
        click('Clip');
        click('Replace video…');
        await waitFor(() => expect(videos.find('replaced.mp4')).toBeTruthy());
        const video = videos.find('replaced.mp4')!;
        expect(decodeURIComponent(video.src)).toContain('/managed/assets/replaced.mp4');
        expect(readDraft()).toBeNull();
        if (result === 'error') fireEvent.error(video);
        else if (result === 'first frame') videos.firstFrame(video);
        else fireEvent.loadedData(video);
        await waitFor(() => expect(screen.queryByText('Import…')).toBeNull());
        const valid = result === 'first frame';
        if (valid) expect(readDraft()?.project.layers[0].asset).toBe('replaced.mp4');
        else {
          expect(useFeedback.getState().toasts.at(-1)?.message).toContain('Cannot decode');
          expect(readDraft()).toBeNull();
          expect(screen.getByRole('button', { name: 'Undo' }).hasAttribute('disabled')).toBe(true);
        }
        click('Back to projects');
        await waitFor(() => expect(exit).toHaveBeenCalled());
        const writes = ipc.mock.calls.filter(([cmd]) => cmd === 'creator_save');
        expect(writes).toHaveLength(valid ? 1 : 0);
        if (valid)
          expect(writes[0][1]?.project).toMatchObject({ layers: [{ asset: 'replaced.mp4' }] });
        const releases = ipc.mock.calls.filter(([cmd]) => cmd === 'creator_release_media');
        expect(releases).toHaveLength(1);
        expect(releases[0][1]).toEqual({
          wallpaperId: session.wallpaperId,
          candidates: [valid ? 'good.mp4' : 'replaced.mp4'],
        });
      } finally {
        videos.restore();
        ipc.mockRestore();
        useFeedback.getState().clearAll();
      }
    },
  );

  it('relinks all references only after decoding and disables exporting until resolved', async () => {
    const p = blank('Missing pictures');
    p.layers = ['a', 'a', 'b'].map((name, i) =>
      layerOf('image', p, { asset: name + '.png', locked: i === 1 }),
    );
    const session = { ...fresh(p), installDir: '/managed', saved: true, missing: ['a.png'] };
    const decode = vi
      .fn()
      .mockRejectedValueOnce(Error('Broken image'))
      .mockResolvedValue(undefined);
    // jsdom has no image decoder.
    Object.assign(HTMLImageElement.prototype, { decode });
    const api = api21(),
      invoke = api.invoke;
    const ipc = vi.spyOn(api, 'invoke').mockImplementation(async (cmd, args) => {
      if (cmd === 'plugin:dialog|open') return 'new image.png';
      if (cmd === 'creator_add_asset') return decode.mock.calls.length ? 'linked.png' : 'bad.png';
      return invoke(cmd, args);
    });
    try {
      render(<Editor session={session} exit={() => {}} />);
      expect(
        (screen.getByRole('button', { name: 'Export project' }) as HTMLButtonElement).disabled,
      ).toBe(true);
      click('Relink');
      await waitFor(() =>
        expect(ipc.mock.calls.find(([cmd]) => cmd === 'creator_release_media')?.[1]).toEqual({
          wallpaperId: session.wallpaperId,
          candidates: ['bad.png'],
        }),
      );
      expect(readDraft()).toBeNull();
      expect(useFeedback.getState().toasts.at(-1)?.message).toContain('Cannot decode');
      expect(screen.getByRole('button', { name: 'Export project' }).hasAttribute('disabled')).toBe(
        true,
      );
      click('Relink');
      await waitFor(() => expect(screen.queryByText('Relink')).toBeNull());
      expect(ipc.mock.calls.find(([cmd]) => cmd === 'creator_add_asset')?.[1]?.retained).toEqual([
        'b.png',
      ]);
      expect(readDraft()?.project.layers.map((l) => l.asset)).toEqual([
        'linked.png',
        'linked.png',
        'b.png',
      ]);
      click('Undo');
      expect(screen.getByText('Relink')).toBeTruthy();
      click('Redo');
      fireEvent.keyDown(document.body, { key: 's', ctrlKey: true });
      await screen.findByText('Saved');
      expect(ipc.mock.calls.filter(([c]) => c === 'creator_save')).toHaveLength(1);
    } finally {
      Reflect.deleteProperty(HTMLImageElement.prototype, 'decode');
      useFeedback.getState().clearAll();
      ipc.mockRestore();
    }
  });
  it('keeps copies on a failed save until explicit discard and releases only session imports', async () => {
    const p = blank('Saved before import');
    p.layers = [layerOf('image', p, { asset: 'existing.png' })];
    const session = { ...fresh(p), installDir: '/managed', saved: true };
    const api = api21(),
      invoke = api.invoke,
      exit = vi.fn();
    const ipc = vi.spyOn(api, 'invoke').mockImplementation(async (cmd, args) => {
      if (cmd === 'plugin:dialog|open') return ['new image.png'];
      if (cmd === 'creator_add_asset') return 'new.png';
      if (cmd === 'creator_save') throw Error('Disk full');
      return invoke(cmd, args);
    });
    try {
      render(<Editor session={session} exit={exit} />);
      click('Add image');
      await waitFor(() => expect(readDraft()?.project.layers[1]?.asset).toBe('new.png'));
      const leave = async (discard: boolean) => {
        click('Back to projects');
        await waitFor(() =>
          expect(useFeedback.getState().confirm?.confirmLabel).toBe('Discard changes'),
        );
        const before = ipc.mock.calls.filter(([cmd]) => cmd === 'creator_save').length;
        await act(async () => {
          window.dispatchEvent(new Event('pagehide'));
        });
        expect(ipc.mock.calls.filter(([cmd]) => cmd === 'creator_save')).toHaveLength(before);
        await act(async () => useFeedback.getState().answer(discard));
      };
      await leave(false);
      expect(exit).not.toHaveBeenCalled();
      expect(readDraft()?.project.layers).toHaveLength(2);
      expect(ipc.mock.calls.some(([cmd]) => cmd === 'creator_release_media')).toBe(false);
      await leave(true);
      expect(exit).toHaveBeenCalledOnce();
      expect(readDraft()).toBeNull();
      expect(ipc.mock.calls.find(([cmd]) => cmd === 'creator_release_media')?.[1]).toEqual({
        wallpaperId: session.wallpaperId,
        candidates: ['new.png'],
      });
    } finally {
      useFeedback.getState().clearAll();
      ipc.mockRestore();
    }
  });
  it('offers the host each shared copy just once when discarding a recovery draft', async () => {
    const p = blank('Interrupted import');
    const id = fresh(p).wallpaperId;
    p.layers = [
      layerOf('image', p, { asset: 'shared.png' }),
      layerOf('image', p, { asset: 'shared.png' }),
    ];
    writeDraft(id, p);
    const ipc = vi.spyOn(api21(), 'invoke');
    try {
      show();
      click('Discard edits');
      await act(async () => useFeedback.getState().answer(true));
      expect(readDraft()).toBeNull();
      expect(ipc.mock.calls.find(([cmd]) => cmd === 'creator_release_media')?.[1]).toEqual({
        wallpaperId: id,
        candidates: ['shared.png'],
      });
    } finally {
      useFeedback.getState().clearAll();
      ipc.mockRestore();
    }
  });
  it('detects missing files when media disappears during editing', async () => {
    const p = blank('Lost file');
    p.layers = [layerOf('image', p, { asset: 'lost.png' })];
    const session = { ...fresh(p), installDir: '/managed', saved: true };
    const api = api21(),
      invoke = api.invoke;
    const ipc = vi.spyOn(api, 'invoke').mockImplementation(async (cmd, args) => {
      if (cmd === 'creator_save') throw Error('Cannot read lost.png');
      if (cmd === 'creator_open') return { ...session, missing: ['lost.png'] };
      return invoke(cmd, args);
    });
    try {
      render(<Editor session={session} exit={() => {}} />);
      input21('Project title', 'Now edited');
      fireEvent.keyDown(document.body, { key: 's', ctrlKey: true });
      await screen.findByText('Relink');
      expect(readDraft()?.project.title).toBe('Now edited');
    } finally {
      ipc.mockRestore();
    }
  });
  it('uses the new canvas size for zoom before WebKit delivers a resize notification', () => {
    const session = { ...fresh(blank()), saved: true };
    const { container } = render(<Editor session={session} exit={() => {}} />);
    const stage = container.querySelector<HTMLElement>('.cr-stage')!;
    const art = container.querySelector<HTMLElement>('.cr-art')!;
    // The ResizeObserver stub deliberately never fires. Changing the layout
    // must measure the stage before the next wheel or zoom command.
    let width = 678;
    Object.defineProperties(stage, {
      clientWidth: { get: () => width },
      clientHeight: { value: 480 },
    });
    click('Toggle layers');
    const expanded = parseFloat(art.style.width);
    width = 458;
    click('Toggle layers');
    const fit = parseFloat(art.style.width);
    expect(expanded - fit).toBeCloseTo(220);
    fireEvent.wheel(stage, { deltaY: -100, clientX: 50, clientY: 50 });
    expect(parseFloat(art.style.width)).toBeGreaterThan(fit);
    fireEvent.click(screen.getByRole('combobox', { name: 'Canvas zoom' }));
    fireEvent.click(screen.getByRole('option', { name: '200%' }));
    expect(parseFloat(art.style.width)).toBeCloseTo(2 * fit);
    click('Fit and recenter');
    expect(parseFloat(art.style.width)).toBeCloseTo(fit);
  });

  it('previews the selected display aspect and reports a paused wallpaper accurately', async () => {
    await useAppStore.getState().refreshLive();
    const session = { ...fresh(blank()), saved: true };
    const first = useAppStore.getState().monitors[0];
    useAppStore.setState({
      monitors: [
        {
          ...first,
          width: 1080,
          height: 1920,
          userPaused: true,
          activeWallpaperId: session.wallpaperId,
        },
      ],
    });
    const { container } = render(<Editor session={session} exit={() => {}} />);
    expect(screen.getByText('Applied · paused')).toBeTruthy();
    click('Preview');
    const c = container.querySelector<HTMLCanvasElement>('.cr-art canvas')!;
    expect(c.width / c.height).toBeCloseTo(1080 / 1920);
    click('Exit preview');
    expect(c.width / c.height).toBeCloseTo(1920 / 1080);
  });
  it('drives all three live bands from stereo frames and releases the monitor when switching to a pulse', async () => {
    const p = blank();
    p.layers = [layerOf('shape', p, { audio: 50 })];
    const api = api21(),
      invoke = api.invoke;
    const ipc = vi.spyOn(api, 'invoke').mockImplementation(async (cmd, args) => {
      if (cmd === 'creator_audio_sample')
        return Array.from(
          { length: 128 },
          (_, i) => [0.04, 0.25, 0.64][i % 64 < 8 ? 0 : i % 64 < 32 ? 1 : 2],
        );
      return invoke(cmd, args);
    });
    try {
      render(<Editor session={{ ...fresh(p), saved: true }} exit={() => {}} />);
      click('Shape');
      click('Effects');
      click('Monitor system audio');
      await screen.findByText('Listening to system output');
      for (const [band, value] of Object.entries({ bass: 0.2, mid: 0.5, treble: 0.8 }))
        expect((screen.getByLabelText(band + ' level') as HTMLMeterElement).value).toBeCloseTo(
          value,
        );
      click('Test with a pulse');
      expect(screen.queryByText('Listening to system output')).toBeNull();
      expect(
        ipc.mock.calls.some(([cmd, args]) => cmd === 'creator_audio_sample' && args?.stop === true),
      ).toBe(true);
    } finally {
      ipc.mockRestore();
    }
  });
  it(
    'at the key limit only blocks animated fields that would require a new timestamp',
    { timeout: 15_000 },
    () => {
      const p = blank();
      let shape = layerOf('shape', p, { name: 'Moving shape' });
      for (let i = 0; i < 200; i++) shape = setKey(shape, i * 10, { x: 500 + i }, ['position']);
      p.layers = [shape];
      const { container } = render(
        <Editor session={{ ...fresh(p), saved: true }} exit={() => {}} />,
      );
      // Avoid rediscovering 200 timeline button labels for every input change.
      const control = (name: string) =>
        container.querySelector<HTMLElement>(`[aria-label="${name}"]`)!;
      const enter = (name: string, value: string) => {
        const el = control(name);
        fireEvent.change(el, { target: { value } });
        fireEvent.blur(el);
      };
      fireEvent.click(screen.getByTitle('Moving shape'));
      enter('Time in seconds', '3');
      expect(control('X').matches(':disabled')).toBe(true);
      expect(control('Add keyframe').matches(':disabled')).toBe(true);
      expect(control('Fill canvas').matches(':disabled')).toBe(true);
      for (const field of ['Rotation', 'Height', 'Opacity value']) {
        expect(control(field).matches(':disabled')).toBe(false);
        enter(field, '44');
      }
      const edited = readDraft()?.project.layers[0];
      expect(edited).toMatchObject({
        rotation: 44,
        height: 44,
        opacity: 44,
      });
      expect(edited?.keys).toEqual(shape.keys);
      enter('Time in seconds', '1');
      expect(control('X').matches(':disabled')).toBe(false);
      enter('X', '789');
      expect(readDraft()?.project.layers[0].keys).toHaveLength(200);
      expect(readDraft()?.project.layers[0].keys[100].x).toBe(789);
    },
  );
  it.each([
    ['Delete', { ctrlKey: true }],
    ['Backspace', { metaKey: true }],
  ] as const)(
    'keeps paste and %s on selected keys after entering a precise time',
    async (key, mod) => {
      const p = blank('Keys stay on the timeline');
      p.layers = [setKey(layerOf('shape', p), 2000, { x: 450 }, ['position'])];
      const session = { ...fresh(p), saved: true };
      render(<Editor session={session} exit={() => {}} />);
      click('Shape');
      click('Expand timeline');
      const original = screen.getByLabelText('Shape Position Keyframe at 2.00s');
      fireEvent.click(original);
      fireEvent.keyDown(original, { ...mod, key: 'c' });
      const time = screen.getByLabelText('Time in seconds');
      act(() => time.focus());
      fireEvent.change(time, { target: { value: '3.525' } });
      fireEvent.keyDown(time, { key: 'Enter' });
      fireEvent.keyDown(document.activeElement!, { ...mod, key: 'v' });
      expect(screen.getByLabelText('Shape Position Keyframe at 3.525s')).toBeTruthy();
      fireEvent.keyDown(document.activeElement!, { key });
      expect(readDraft()?.project.layers[0]?.keys.map((k) => k.time)).toEqual([2000]);
      fireEvent.click(original);
      // A toolbar control or a native focus change can leave the document focused.
      fireEvent.keyDown(document.body, { key });
      fireEvent.keyDown(document.body, { key, repeat: true });
      expect(readDraft()?.project.layers).toHaveLength(1);
      expect(readDraft()?.project.layers[0].keys).toHaveLength(0);
      fireEvent.keyDown(document.body, { ...mod, key: 's' });
      await screen.findByText('Saved');
      const saved = (await api21().invoke('creator_open', {
        wallpaperId: session.wallpaperId,
      })) as { project: typeof p };
      expect(saved.project.layers).toHaveLength(1);
      expect(saved.project.layers[0].keys).toHaveLength(0);
      click('Collapse timeline');
      click('Shape');
      fireEvent.keyDown(document.body, { key });
      expect(readDraft()?.project.layers).toHaveLength(0);
    },
  );
  it('keeps the playhead proportional and never deletes stale timeline selections', () => {
    const p = blank();
    p.layers = [
      setKey(layerOf('text', p, { name: 'First' }), 2000),
      setKey(layerOf('text', p, { name: 'Second' }), 3000),
    ];
    render(<Editor session={{ ...fresh(p), saved: true }} exit={() => {}} />);
    click('First');
    click('Expand timeline');
    fireEvent.click(screen.getByLabelText('First Position Keyframe at 2.00s'));
    expect((screen.getByLabelText('Delete keys') as HTMLButtonElement).disabled).toBe(false);
    click('Canvas settings');
    input21('Duration', '60');
    expect((screen.getByLabelText('Time in seconds') as HTMLInputElement).value).toBe('12');
    expect((screen.getByLabelText('Delete keys') as HTMLButtonElement).disabled).toBe(true);
    expect(screen.getByLabelText('First Keyframe at 12.00s')).toBeTruthy();
    expect(screen.queryByText('No layer')).toBeNull();
    expect(document.querySelectorAll('.cr-lane')).toHaveLength(2);
  });
  it.each(['button', 'keyboard'])(
    'snaps the playhead and new key together via %s while playing',
    async (method) => {
      const p = blank();
      p.layers = [layerOf('shape', p)];
      const callbacks = new Map<number, FrameRequestCallback>();
      let id = 0;
      const raf = vi.spyOn(window, 'requestAnimationFrame').mockImplementation((fn) => {
        callbacks.set(++id, fn);
        return id;
      });
      const caf = vi.spyOn(window, 'cancelAnimationFrame').mockImplementation((key) => {
        callbacks.delete(key);
      });
      try {
        render(
          <Editor
            session={{ wallpaperId: 'test', installDir: '', saved: true, project: p }}
            exit={() => {}}
          />,
        );
        click('Shape');
        click('Play');
        for (const ms of [0, 100, 200, 300, 333])
          act(() => {
            const frames = [...callbacks.values()];
            callbacks.clear();
            for (const f of frames) f(ms);
          });
        if (method === 'button') click('Add keyframe');
        else fireEvent.keyDown(document.body, { key: 'k' });
        expect(screen.getByLabelText('Playhead').getAttribute('aria-valuenow')).toBe('330');
        expect(screen.getByLabelText('Keyframe at 0.33s')).toBeTruthy();
        expect(screen.getByRole('button', { name: 'Remove keyframe' })).toBeTruthy();
      } finally {
        raf.mockRestore();
        caf.mockRestore();
      }
    },
  );

  it(
    'creates, animates, exposes a setting, applies, reopens and duplicates a project',
    { timeout: 15_000 },
    async () => {
      await useAppStore.getState().refreshLive();
      show();
      click('New wallpaper');
      fireEvent.change(screen.getByLabelText('Project title'), {
        target: { value: 'Golden hour' },
      });
      click('Add text');
      fireEvent.change(screen.getByLabelText('Text content'), { target: { value: 'Hello' } });
      click('Add keyframe');
      const rail = screen.getByRole('slider', { name: 'Playhead' });
      fireEvent.keyDown(rail, { key: 'End' });
      fireEvent.change(screen.getByLabelText('X'), { target: { value: '1234' } });
      expect(screen.getByLabelText('Keyframe at 10.00s')).toBeTruthy();
      click('Undo');
      expect(screen.queryByLabelText('Keyframe at 10.00s')).toBeNull();
      click('Redo');
      click('Controls');
      fireEvent.click(screen.getByLabelText('Text content'));
      click('Set wallpaper');
      await screen.findByText('Live on desktop');
      const item = useAppStore.getState().wallpapers.find((w) => w.title === 'Golden hour')!;
      expect(Object.values(item.projectJson.general!.properties!)[0].value).toBe('Hello');
      expect(item.title).toBe('Golden hour');
      click('Back to projects');
      fireEvent.click(await screen.findByRole('button', { name: 'Golden hour' }));
      await screen.findByLabelText('Project title');
      click('Text');
      expect((screen.getByLabelText('Text content') as HTMLTextAreaElement).value).toBe('Hello');
      expect(screen.getAllByLabelText(/^Keyframe at/)).toHaveLength(2);
      click('Duplicate layer');
      expect(screen.getByRole('button', { name: 'Text copy' })).toBeTruthy();
      click('Delete layer');
      click('Back to projects');
      fireEvent.click(await screen.findByRole('button', { name: 'Duplicate Golden hour' }));
      await waitFor(() =>
        expect((screen.getByLabelText('Project title') as HTMLInputElement).value).toBe(
          'Golden hour copy',
        ),
      );
      click('Back to projects');
      await screen.findByRole('button', { name: 'Golden hour copy' });
    },
  );
  it('keeps the latest edit when a write is pending and lets the user retry a failed save', async () => {
    const api = (
      window as unknown as {
        __TAURI_INTERNALS__: {
          invoke(cmd: string, args?: Record<string, unknown>): Promise<unknown>;
        };
      }
    ).__TAURI_INTERNALS__;
    const invoke = api.invoke;
    const titles: string[] = [];
    let resume!: () => void;
    const pending = new Promise<void>((resolve) => {
      resume = resolve;
    });
    const ipc = vi.spyOn(api, 'invoke').mockImplementation(async (cmd, args) => {
      if (cmd === 'creator_save') {
        titles.push((args?.project as { title: string }).title);
        if (titles.length === 1) await pending;
        if (titles.length === 2) throw new Error('Disk full');
      }
      return invoke(cmd, args);
    });
    try {
      show();
      click('New wallpaper');
      const title = screen.getByLabelText('Project title');
      fireEvent.change(title, { target: { value: 'Draft' } });
      fireEvent.keyDown(title, { ctrlKey: true, key: 's' });
      await waitFor(() => expect(titles).toEqual(['Draft']));
      fireEvent.change(title, { target: { value: 'Final copy' } });
      fireEvent.keyDown(title, { ctrlKey: true, key: 's' });
      expect(titles).toEqual(['Draft']);
      resume();
      await screen.findByText(/Disk full/);
      expect(screen.queryByText('Saved')).toBeNull();
      click('Retry');
      await screen.findByText('Saved');
      expect(titles).toEqual(['Draft', 'Final copy', 'Final copy']);
      expect(screen.queryByText(/Disk full/)).toBeNull();
      click('Back to projects');
      expect(await screen.findByRole('button', { name: 'Final copy' })).toBeTruthy();
    } finally {
      resume();
      ipc.mockRestore();
    }
  });

  it('explains unsupported web projects before offering a scene copy', async () => {
    await useAppStore.getState().refreshAll();
    show();
    click('Import');
    fireEvent.click(screen.getByRole('button', { name: /Audio Orb Visualizer/ }));
    await screen.findByText('0 editable layers');
    expect(screen.queryByRole('button', { name: 'Open a copy' })).toBeNull();
    click('Library');
    fireEvent.click(screen.getByRole('button', { name: /Neon Rain City/ }));
    fireEvent.click(await screen.findByRole('button', { name: 'Open a copy' }));
    await screen.findByLabelText('Project title');
    click('Back to projects');
    await screen.findByText('Your projects');
    expect(
      useAppStore.getState().wallpapers.filter((w) => w.title === 'Neon Rain City'),
    ).toHaveLength(2);
  });
});
