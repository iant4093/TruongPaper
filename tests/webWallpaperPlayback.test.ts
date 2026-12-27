import { readFileSync } from 'node:fs';
import { runInNewContext } from 'node:vm';
import { expect, it, vi } from 'vitest';

const preload = readFileSync(
  new URL('../src-tauri/src/web-wallpaper-playback.js', import.meta.url),
  'utf8',
);

function page() {
  const pending = new Map<number, (time: number) => void>();
  let next = 0;
  class Media extends EventTarget {
    paused = true;
    ended = false;
    playbackRate = 1;
    private level = 1;
    get volume() {
      return this.level;
    }
    set volume(value) {
      this.level = value;
    }
    outputLevel() {
      return this.level;
    }
    pause() {
      this.paused = true;
    }
    async play() {
      this.paused = false;
    }
  }
  class AudioNode {
    static nativeConnect = vi.fn();
    static nativeDisconnect = vi.fn();
    constructor(
      readonly context: object,
      readonly mediaElement?: Media,
    ) {}
    connect(destination: unknown) {
      AudioNode.nativeConnect(destination);
      return destination;
    }
    disconnect(destination: unknown) {
      AudioNode.nativeDisconnect(destination);
    }
  }
  const playing = new Media();
  const idle = new Media();
  const animation = {
    playState: 'running',
    playbackRate: 1,
    pause() {
      this.playState = 'paused';
    },
    play() {
      this.playState = 'running';
    },
  };
  let timerId = 0;
  const timeout = vi.fn(
    (_handler: (...args: unknown[]) => void, _delay?: number, ..._args: unknown[]) => ++timerId,
  );
  const interval = vi.fn((_handler: () => void, _delay?: number) => ++timerId);
  const win = {
    __truongpaper_frame_time: undefined as number | undefined,
    requestAnimationFrame(callback: (time: number) => void) {
      pending.set(++next, callback);
      return next;
    },
    cancelAnimationFrame(handle: number) {
      pending.delete(handle);
    },
    __truongpaper_set_paused(_paused: boolean) {},
    __truongpaper_set_volume(_volume: number) {},
    __truongpaper_apply_web_adjustments(_adj: Record<string, number>) {},
    setTimeout: timeout as (
      handler: (...args: unknown[]) => void,
      delay?: number,
      ...args: unknown[]
    ) => number,
    setInterval: interval as (handler: () => void, delay?: number) => number,
    clearTimeout: vi.fn() as (id: number) => void,
    clearInterval: vi.fn() as (id: number) => void,
    AudioNode,
  };
  const root = { style: {} as Record<string, string> };
  const document = {
    addEventListener: vi.fn(),
    getAnimations: () => [animation],
    querySelectorAll: () => [playing, idle],
    documentElement: root,
  };
  const clock = {
    t: 0,
    now() {
      return this.t;
    },
  };
  const wall = { t: 1_700_000_000_000 };
  const date = { now: () => wall.t };
  runInNewContext(preload, {
    window: win,
    document,
    HTMLMediaElement: Media,
    AudioNode,
    performance: clock,
    Date: date,
  });
  return {
    win,
    Media,
    playing,
    idle,
    animation,
    AudioNode,
    root,
    clock,
    wall,
    date,
    timeout,
    interval,
    frame(time: number) {
      for (const [id, callback] of [...pending]) {
        if (pending.delete(id)) callback(time);
      }
    },
  };
}

it('applies the current rate to detached Creator videos on first play and resume', async () => {
  const { win, Media } = page();
  win.__truongpaper_apply_web_adjustments({ playbackSpeed: 2 });
  const video = new Media();
  await video.play();
  expect(video.playbackRate).toBe(2);
  win.__truongpaper_apply_web_adjustments({ playbackSpeed: 0.5 });
  expect(video.playbackRate).toBe(0.5);
  win.__truongpaper_set_paused(true);
  video.dispatchEvent(new Event('pause'));
  win.__truongpaper_apply_web_adjustments({ playbackSpeed: 1.5 });
  win.__truongpaper_set_paused(false);
  expect(video.paused).toBe(false);
  expect(video.playbackRate).toBe(1.5);
});

it('freezes canvas frames, animations and playing media, then resumes the same work', async () => {
  const { win, frame, playing, idle, animation } = page();
  const draw = vi.fn();
  const cancelled = vi.fn();
  await playing.play();
  win.requestAnimationFrame(draw);
  const cancelledId = win.requestAnimationFrame(cancelled);
  win.__truongpaper_set_paused(true);
  frame(100);
  expect(draw).not.toHaveBeenCalled();
  expect(animation.playState).toBe('paused');
  expect(playing.paused).toBe(true);

  win.cancelAnimationFrame(cancelledId);
  win.__truongpaper_set_paused(false);
  frame(200);
  expect(draw).toHaveBeenCalledExactlyOnceWith(200);
  expect(cancelled).not.toHaveBeenCalled();
  expect(animation.playState).toBe('running');
  expect(playing.paused).toBe(false);
  expect(idle.paused).toBe(true);
});

it('scales a wallpaper’s own media mix and Web Audio output without changing project levels', async () => {
  const { win, playing, AudioNode } = page();
  const master = { gain: { value: 1 } };
  const context = {
    destination: {},
    createGain: () => master,
    addEventListener: vi.fn(),
    suspend: vi.fn(),
    resume: vi.fn(),
  };
  const node = new AudioNode(context);
  win.__truongpaper_set_volume(0.25);
  playing.volume = 0.6;
  await playing.play();
  expect(playing.volume).toBe(0.6);
  expect(playing.outputLevel()).toBeCloseTo(0.15);
  expect(node.connect(context.destination)).toBe(context.destination);
  expect(AudioNode.nativeConnect).toHaveBeenLastCalledWith(master);
  expect(master.gain.value).toBe(0.25);

  const mediaSource = new AudioNode(context, playing);
  mediaSource.connect(context.destination);
  expect(playing.outputLevel()).toBe(0.6);

  win.__truongpaper_set_volume(0);
  expect(playing.outputLevel()).toBe(0.6); // Web Audio output is muted once, at the master node.
  expect(master.gain.value).toBe(0);
  node.disconnect(context.destination);
  expect(AudioNode.nativeDisconnect).toHaveBeenCalledWith(master);
});

it('applies playback speed to media, animations and the frame clock, and the picture controls to the page', async () => {
  const { win, frame, playing, animation, root, clock } = page();
  await playing.play();
  const draw = vi.fn();
  win.requestAnimationFrame(draw);
  frame(1000);
  expect(draw).toHaveBeenLastCalledWith(1000);

  clock.t = 1000;
  win.__truongpaper_apply_web_adjustments({
    playbackSpeed: 2,
    brightness: 0.2,
    contrast: 1,
    saturation: 1.5,
    hueShift: 0,
    zoom: 1,
    offsetX: 0,
    offsetY: 0,
  });
  expect((playing as unknown as { playbackRate: number }).playbackRate).toBe(2);
  expect(animation.playbackRate).toBe(2);
  expect(root.style.filter).toBe('brightness(1.2) contrast(1) saturate(1.5) hue-rotate(0rad)');
  expect(root.style.transform).toBe('');

  // The page clock keeps running from where it was, at twice the speed.
  win.requestAnimationFrame(draw);
  frame(1500);
  expect(draw).toHaveBeenLastCalledWith(2000);
  expect(win.__truongpaper_frame_time).toBe(1500);

  win.__truongpaper_apply_web_adjustments({
    playbackSpeed: 1,
    brightness: 0,
    contrast: 1,
    saturation: 1,
    hueShift: 0,
    zoom: 1.5,
    offsetX: 0.2,
    offsetY: 0,
  });
  expect(root.style.filter).toBe('');
  expect(root.style.transform).toBe('scale(1.5) translate(10vw, 0vh)');
});

it('runs Date.now, performance.now and timers at the playback speed', () => {
  const { win, clock, wall, date, timeout, interval } = page();
  const start = wall.t;
  clock.t = 100;
  wall.t = start + 100;
  expect(date.now()).toBe(start + 100);
  win.__truongpaper_apply_web_adjustments({ playbackSpeed: 2 });
  clock.t = 600;
  wall.t = start + 600;
  // Both clocks continue from where they were, twice as fast.
  expect(clock.now()).toBe(1100);
  expect(date.now()).toBe(start + 1100);

  const tick = () => {};
  win.setTimeout(tick, 1000);
  win.setInterval(tick, 50);
  win.setTimeout(tick);
  expect(timeout.mock.calls.map((c) => c[1])).toEqual([500, undefined]);
  expect(interval.mock.calls.map((c) => c[1])).toEqual([25]);

  win.__truongpaper_apply_web_adjustments({ playbackSpeed: 0.5 });
  wall.t = start + 1600;
  expect(date.now()).toBe(start + 1600);
});

it('skips interval ticks while paused and runs timeouts that came due on resume', () => {
  const { win, timeout, interval } = page();
  const tick = vi.fn();
  const later = vi.fn();
  const cancelled = vi.fn();
  win.setInterval(tick, 50);
  win.setTimeout(later, 100, 'a');
  const cancelledId = win.setTimeout(cancelled, 100);
  const intervalHandler = interval.mock.calls[0][0];
  const [laterHandler, cancelledHandler] = timeout.mock.calls.map((c) => c[0]);

  win.__truongpaper_set_paused(true);
  intervalHandler();
  laterHandler('a');
  cancelledHandler();
  expect(tick).not.toHaveBeenCalled();
  expect(later).not.toHaveBeenCalled();
  // A waiting timeout the page clears must not run on resume.
  win.clearTimeout(cancelledId);

  win.__truongpaper_set_paused(false);
  intervalHandler();
  expect(tick).toHaveBeenCalledTimes(1);
  const resumed = timeout.mock.calls.slice(2);
  expect(resumed.map((c) => c[1])).toEqual([0]);
  resumed[0][0]();
  expect(later).toHaveBeenCalledExactlyOnceWith('a');
  expect(cancelled).not.toHaveBeenCalled();
});
