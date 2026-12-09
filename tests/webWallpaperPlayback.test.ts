import { readFileSync } from 'node:fs';
import { runInNewContext } from 'node:vm';
import { expect, it, vi } from 'vitest';

const preload = readFileSync(new URL('../src-tauri/src/web-wallpaper-playback.js', import.meta.url), 'utf8');

function page() {
  const pending = new Map<number, (time: number) => void>();
  let next = 0;
  class Media extends EventTarget {
    paused = true;
    ended = false;
    private level = 1;
    private rateLevel = 1;
    get volume() { return this.level; }
    set volume(value) { this.level = value; }
    // The preload reads the prototype descriptor for playbackRate, so the
    // mock must expose a real accessor (not just an own field) for the
    // native-setter branch in syncRate to be exercised.
    get playbackRate() { return this.rateLevel; }
    set playbackRate(value) { this.rateLevel = value; }
    outputLevel() { return this.level; }
    pause() { this.paused = true; }
    async play() { this.paused = false; }
  }
  class AudioNode {
    static nativeConnect = vi.fn();
    static nativeDisconnect = vi.fn();
    constructor(readonly context: object, readonly mediaElement?: Media) {}
    connect(destination: unknown) { AudioNode.nativeConnect(destination); return destination; }
    disconnect(destination: unknown) { AudioNode.nativeDisconnect(destination); }
  }
  const playing = new Media();
  const idle = new Media();
  const animation = {
    id: 'scene-anim',
    playState: 'running',
    playbackRate: 1,
    pause() { this.playState = 'paused'; },
    play() { this.playState = 'running'; },
  };
  const reveal = {
    id: 'truongpaper-reveal',
    playState: 'running',
    playbackRate: 1,
    pause() { this.playState = 'paused'; },
    play() { this.playState = 'running'; },
  };
  const animations = [animation, reveal];
  const timeout = vi.fn((_handler: unknown, _delay?: number, ..._args: unknown[]) => 1);
  const interval = vi.fn((_handler: unknown, _delay?: number, ..._args: unknown[]) => 2);
  // Instrumented native frame functions: the preload binds these at load
  // time, so tests can prove which native handle it cancelled.
  const nativeRequest = (callback: (time: number) => void) => { pending.set(++next, callback); return next; };
  const nativeCancel = vi.fn((handle: number) => { pending.delete(handle); });
  const win = {
    requestAnimationFrame: nativeRequest,
    cancelAnimationFrame: nativeCancel,
    __truongpaper_set_paused(_paused: boolean) {},
    __truongpaper_set_volume(_volume: number) {},
    __truongpaper_apply_web_adjustments(_adj: Record<string, number>) {},
    setTimeout: timeout as (handler: () => void, delay?: number, ...args: unknown[]) => number,
    setInterval: interval as (handler: () => void, delay?: number, ...args: unknown[]) => number,
    AudioNode,
  };
  const root = { style: {} as Record<string, string> };
  // Captured document listeners: tests dispatch real play/animationstart/
  // transitionrun events through the handlers the preload registered.
  const docHandlers = new Map<string, Array<(event: { target: unknown }) => void>>();
  const document = {
    addEventListener: vi.fn((type: string, handler: (event: { target: unknown }) => void) => {
      docHandlers.set(type, [...(docHandlers.get(type) ?? []), handler]);
    }),
    getAnimations: () => animations,
    querySelectorAll: () => [playing, idle],
    documentElement: root,
  };
  const clock = { t: 0, now() { return this.t; } };
  const wall = { t: 1_700_000_000_000 };
  const date = { now: () => wall.t };
  runInNewContext(preload, { window: win, document, HTMLMediaElement: Media, AudioNode, performance: clock, Date: date });
  // Host controls are token-gated (the wallpaper's own scripts must not be able to
  // unpause/unmute themselves): authenticate like the Rust bridge does, then wrap the
  // controls so existing call sites keep their pre-token signatures. The raw
  // (unwrapped) controls are exposed for the gating test.
  const hostToken = 'test-host-token';
  const raw: Record<string, (...args: never[]) => void> = {};
  const w = win as unknown as Record<string, unknown>;
  if (typeof w.__truongpaper_set_host_token === 'function') {
    (w.__truongpaper_set_host_token as (t: string) => void)(hostToken);
  }
  for (const name of ['__truongpaper_set_paused', '__truongpaper_set_volume', '__truongpaper_apply_web_adjustments']) {
    const orig = w[name];
    if (typeof orig === 'function') {
      raw[name] = orig as (...args: never[]) => void;
      w[name] = (...args: unknown[]) => (orig as (...a: unknown[]) => void)(hostToken, ...args);
    }
  }
  return {
    win, playing, idle, animation, reveal, AudioNode, root, clock, wall, date, timeout, interval,
    nativeRequest, nativeCancel, raw, hostToken,
    fire(type: string, target: unknown) {
      for (const handler of docHandlers.get(type) ?? []) handler({ target });
    },
    frame(time: number) {
      for (const [id, callback] of [...pending]) {
        if (pending.delete(id)) callback(time);
      }
    },
  };
}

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

  win.cancelAnimationFrame(cancelledId);
  win.__truongpaper_set_paused(false);
  frame(200);
  expect(draw).toHaveBeenCalledExactlyOnceWith(200);
  expect(cancelled).not.toHaveBeenCalled();
  expect(animation.playState).toBe('running');
  expect(playing.paused).toBe(false);
  expect(idle.paused).toBe(true);
});

it('cancels the native frame handle when a frame is cancelled during playback', () => {
  const { win, frame, nativeRequest, nativeCancel } = page();
  // Consume native handle 1 directly so preload id 1 maps to native handle 2:
  // the assertion below then proves the preload translates ids through its
  // map instead of cancelling its own id natively.
  nativeRequest(() => {});
  const draw = vi.fn();
  const id = win.requestAnimationFrame(draw);
  win.cancelAnimationFrame(id);
  expect(nativeCancel).toHaveBeenCalledExactlyOnceWith(2);
  frame(100);
  expect(draw).not.toHaveBeenCalled();
  // Cancelling again is a no-op (the frame is gone from the preload's map).
  win.cancelAnimationFrame(id);
  expect(nativeCancel).toHaveBeenCalledTimes(1);
});

it('suppresses play() while paused and plays it for real on resume', async () => {
  const { win, idle } = page();
  win.__truongpaper_set_paused(true);
  await idle.play();
  expect(idle.paused).toBe(true); // suppressed: native play never ran
  win.__truongpaper_set_paused(false);
  expect(idle.paused).toBe(false); // the deferred play is honoured on resume
});

it('freezes media and animations that start natively while paused, sparing the reveal', () => {
  const { win, fire, idle, animation, reveal } = page();
  win.__truongpaper_set_paused(true);
  // A media element starts on its own (autoplay / native play bypassing the
  // overridden play()) while paused: the captured 'play' handler re-pauses it.
  idle.paused = false;
  fire('play', idle);
  expect(idle.paused).toBe(true);
  // Animations started while paused are frozen by both event kinds...
  animation.playState = 'running';
  fire('animationstart', idle);
  expect(animation.playState).toBe('paused');
  animation.playState = 'running';
  fire('transitionrun', idle);
  expect(animation.playState).toBe('paused');
  // ...but the host's reveal animation is exempt and keeps running.
  expect(reveal.playState).toBe('running');
  // Playback-rate sync: the tracked media and normal animations take the new
  // rate (via the prototype playbackRate setter); the reveal keeps its own.
  win.__truongpaper_apply_web_adjustments({ playbackSpeed: 2 });
  expect(idle.playbackRate).toBe(2);
  expect(animation.playbackRate).toBe(2);
  expect(reveal.playbackRate).toBe(1);
  win.__truongpaper_set_paused(false);
  expect(reveal.playState).toBe('running');
});

it('scales a wallpaper’s own media mix and Web Audio output without changing project levels', async () => {
  const { win, playing, AudioNode } = page();
  const master = { gain: { value: 1 } };
  const context = {
    destination: {},
    state: 'running',
    createGain: () => master,
    addEventListener: vi.fn(),
    suspend: vi.fn(async () => {}),
    resume: vi.fn(async () => {}),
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

  // Pausing suspends the registered context and zeroes the master gain;
  // resuming restores both.
  win.__truongpaper_set_paused(true);
  expect(context.suspend).toHaveBeenCalledTimes(1);
  expect(master.gain.value).toBe(0);
  win.__truongpaper_set_paused(false);
  expect(context.resume).toHaveBeenCalledTimes(1);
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
  win.__truongpaper_apply_web_adjustments({ playbackSpeed: 2, brightness: 0.2, contrast: 1, saturation: 1.5, hueShift: 0, zoom: 1, offsetX: 0, offsetY: 0 });
  expect(playing.playbackRate).toBe(2);
  expect(animation.playbackRate).toBe(2);
  expect(root.style.filter).toBe('brightness(1.2) contrast(1) saturate(1.5) hue-rotate(0rad)');
  expect(root.style.transform).toBe('');

  // The page clock keeps running from where it was, at twice the speed.
  win.requestAnimationFrame(draw);
  frame(1500);
  expect(draw).toHaveBeenLastCalledWith(2000);

  win.__truongpaper_apply_web_adjustments({ playbackSpeed: 1, brightness: 0, contrast: 1, saturation: 1, hueShift: 0, zoom: 1.5, offsetX: 0.2, offsetY: 0 });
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

  const tick = vi.fn();
  win.setTimeout(tick, 1000);
  win.setInterval(tick, 50);
  win.setTimeout(tick);
  // Timers ride a page-clock scheduler over the real setTimeout: delays are scaled by
  // the rate (1000→500, interval 50→25 re-armed as a timeout, missing delay→0), and the
  // native interval API is not used directly.
  expect(timeout.mock.calls.map((c) => c[1])).toEqual([500, 25, 0]);
  expect(interval.mock.calls).toEqual([]);

  // Extra handler arguments survive scaling: invoking the scheduler callback the
  // preload registered with the native timer runs the wallpaper callback with them.
  const withArgs = vi.fn();
  win.setTimeout(withArgs, 300, 'a', 42);
  expect(timeout.mock.calls.at(-1)![1]).toBe(150);
  (timeout.mock.calls.at(-1)![0] as () => void)();
  expect(withArgs).toHaveBeenCalledExactlyOnceWith('a', 42);

  win.__truongpaper_apply_web_adjustments({ playbackSpeed: 0.5 });
  wall.t = start + 1600;
  expect(date.now()).toBe(start + 1600);
});

it('ignores host controls called without the host token (wallpaper self-unpause attempts)', () => {
  const { raw, hostToken, animation } = page();
  // Raw controls with no/wrong token must not pause; with the token they must.
  (raw.__truongpaper_set_paused as (t: string, p: boolean) => void)(undefined as never, true);
  expect(animation.playState).toBe('running');
  (raw.__truongpaper_set_paused as (t: string, p: boolean) => void)('wrong-token', true);
  expect(animation.playState).toBe('running');
  (raw.__truongpaper_set_paused as (t: string, p: boolean) => void)(hostToken, true);
  expect(animation.playState).toBe('paused');
});
