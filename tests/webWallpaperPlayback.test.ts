import { readFileSync } from 'node:fs';
import { runInNewContext } from 'node:vm';
import { expect, it, vi } from 'vitest';

const preload = readFileSync(new URL('../src-tauri/src/web-wallpaper-playback.js', import.meta.url), 'utf8');

function page(authenticate = true) {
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
  // Realistic native timers: unique handles tracked in a map, clear* removes
  // them, and tests fire the captured native callbacks explicitly — the
  // preload's timer freeze/clear/re-arm logic only means something against
  // handles that behave like the real platform's.
  const timerHandles = new Map<number, { cb: unknown; delay?: number; args: unknown[] }>();
  let nextTimerHandle = 100;
  const armTimer = (cb: unknown, delay: number | undefined, args: unknown[]) => {
    const handle = ++nextTimerHandle;
    timerHandles.set(handle, { cb, delay, args });
    return handle;
  };
  const timeout = vi.fn((handler: unknown, delay?: number, ...args: unknown[]) => armTimer(handler, delay, args));
  const interval = vi.fn((handler: unknown, delay?: number, ...args: unknown[]) => armTimer(handler, delay, args));
  const clearTimeoutNative = vi.fn((handle: number) => { timerHandles.delete(handle); });
  const clearIntervalNative = vi.fn((handle: number) => { timerHandles.delete(handle); });
  // Sandbox Element/AudioContext so creation-while-paused paths are exercised.
  class FakeAnimation {
    playState = 'running';
    playbackRate = 1;
    pause() { this.playState = 'paused'; }
    play() { this.playState = 'running'; }
  }
  class FakeElement {
    animate() { return new FakeAnimation(); }
  }
  class FakeAudioContext {
    state = 'running';
    destination = {};
    suspend = vi.fn(async () => { this.state = 'suspended'; });
    resume = vi.fn(async () => { this.state = 'running'; });
    addEventListener = vi.fn();
    createGain() { return { gain: { value: 1 } }; }
  }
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
    clearTimeout: clearTimeoutNative as (handle: number) => void,
    clearInterval: clearIntervalNative as (handle: number) => void,
    AudioNode,
    AudioContext: FakeAudioContext,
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
  const hostControls = ['__truongpaper_set_paused', '__truongpaper_set_volume', '__truongpaper_apply_web_adjustments'];
  // The sandbox window is a Proxy: the preload defines its host controls
  // non-writable/non-configurable (a wallpaper must not overwrite them),
  // which would make the test facade's token-prepending wrapper illegal
  // under the Proxy invariants. Intercepting defineProperty for just those
  // names keeps them assignable in the sandbox; the real webview is
  // unaffected. The captured raw functions below are still the originals.
  const sandboxWindow = new Proxy(win, {
    defineProperty(target, prop, descriptor) {
      if (typeof prop === 'string' && hostControls.includes(prop)) {
        return Reflect.defineProperty(target, prop, { ...descriptor, configurable: true, writable: true });
      }
      return Reflect.defineProperty(target, prop, descriptor);
    },
    get(target, prop) {
      const value = Reflect.get(target, prop, target);
      if (typeof prop === 'string' && hostControls.includes(prop) && typeof value === 'function') {
        return (...args: unknown[]) => (value as (...a: unknown[]) => void)('test-host-token', ...args);
      }
      return value;
    },
  });
  runInNewContext(preload, { window: sandboxWindow, document, HTMLMediaElement: Media, AudioNode, Element: FakeElement, AudioContext: FakeAudioContext, performance: clock, Date: date });
  // Host controls are token-gated (the wallpaper's own scripts must not be able to
  // unpause/unmute themselves): authenticate like the Rust bridge does, then wrap the
  // controls so existing call sites keep their pre-token signatures. The raw
  // (unwrapped) controls are exposed for the gating test. With
  // authenticate=false the token is never set, leaving the pre-auth state the
  // null-token test pins.
  const hostToken = 'test-host-token';
  const raw: Record<string, (...args: never[]) => void> = {};
  const w = win as unknown as Record<string, unknown>;
  for (const name of hostControls) {
    const orig = w[name];
    if (typeof orig === 'function') {
      raw[name] = orig as (...args: never[]) => void;
    }
  }
  if (authenticate && typeof w.__truongpaper_set_host_token === 'function') {
    (w.__truongpaper_set_host_token as (t: string) => void)(hostToken);
  }
  // Tests drive the controls through the sandbox-window Proxy (which
  // prepends the host token); `raw` above bypasses it with explicit tokens.
  return {
    win: sandboxWindow as unknown as typeof win, playing, idle, animation, reveal, AudioNode, root, clock, wall, date, timeout, interval,
    nativeRequest, nativeCancel, raw, hostToken, timerHandles, clearTimeoutNative, clearIntervalNative,
    FakeElement, FakeAudioContext, FakeAnimation,
    latestTimer() {
      return [...timerHandles.entries()].at(-1) as [number, { cb: unknown; delay?: number; args: unknown[] }] | undefined;
    },
    fireTimerHandle(handle: number) {
      const entry = timerHandles.get(handle);
      if (!entry) return;
      timerHandles.delete(handle);
      (entry.cb as (...a: unknown[]) => void)(...entry.args);
    },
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
  expect(playing.paused).toBe(true); // the playing media itself is frozen, not just its frames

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

it('ignores host controls called without the host token (wallpaper self-unpause attempts)', async () => {
  const p = page();
  const { raw, hostToken, animation, playing, root } = p;
  // Raw controls with no/wrong token must not pause; with the token they must.
  (raw.__truongpaper_set_paused as (t: string, p: boolean) => void)(undefined as never, true);
  expect(animation.playState).toBe('running');
  (raw.__truongpaper_set_paused as (t: string, p: boolean) => void)('wrong-token', true);
  expect(animation.playState).toBe('running');
  (raw.__truongpaper_set_paused as (t: string, p: boolean) => void)(hostToken, true);
  expect(animation.playState).toBe('paused');
  (raw.__truongpaper_set_paused as (t: string, p: boolean) => void)(hostToken, false);

  // The same gating covers volume and picture/speed adjustments.
  await playing.play();
  (raw.__truongpaper_set_volume as (t: string, v: number) => void)('wrong-token', 1);
  expect(playing.outputLevel()).toBe(0); // master volume untouched (still 0)
  (raw.__truongpaper_apply_web_adjustments as (t: string, a: Record<string, number>) => void)('wrong-token', { playbackSpeed: 2, brightness: 0.5 });
  expect(playing.playbackRate).toBe(1);
  expect(root.style.filter).toBeUndefined(); // untouched by the blocked call
  (raw.__truongpaper_set_volume as (t: string, v: number) => void)(hostToken, 0.5);
  expect(playing.outputLevel()).toBeCloseTo(0.5);
  (raw.__truongpaper_apply_web_adjustments as (t: string, a: Record<string, number>) => void)(hostToken, { playbackSpeed: 2 });
  expect(playing.playbackRate).toBe(2);
});

it('ignores host controls called with a null token before any host token is set', () => {
  const { raw, animation, playing } = page(false);
  // Pre-auth the stored token is null: a null-token call must never match it.
  (raw.__truongpaper_set_paused as (t: unknown, p: boolean) => void)(null, true);
  expect(animation.playState).toBe('running');
  (raw.__truongpaper_apply_web_adjustments as (t: unknown, a: Record<string, number>) => void)(null, { playbackSpeed: 2 });
  expect(playing.playbackRate).toBe(1);
});

it('keeps the reveal animation exempt when animationstart fires at rate 2', () => {
  const { win, fire, idle, animation, reveal } = page();
  win.__truongpaper_apply_web_adjustments({ playbackSpeed: 2 });
  expect(animation.playbackRate).toBe(2);
  expect(reveal.playbackRate).toBe(1);
  animation.playbackRate = 1;
  reveal.playbackRate = 1;
  fire('animationstart', idle);
  expect(animation.playbackRate).toBe(2);
  expect(reveal.playbackRate).toBe(1); // exempt, like in apply_web_adjustments
});

it('freezes timers while paused, clearTimeout/clearInterval prevent firing, intervals re-arm', () => {
  const p = page();
  const { win, clearTimeoutNative } = p;
  const tick = vi.fn();
  win.setTimeout(tick, 1000);
  const first = p.latestTimer()!;
  p.fireTimerHandle(first[0]);
  expect(tick).toHaveBeenCalledTimes(1);

  // Pausing with a pending timer clears its native handle; resuming re-arms a fresh one.
  const tick2 = vi.fn();
  win.setTimeout(tick2, 1000);
  const pending = p.latestTimer()!;
  win.__truongpaper_set_paused(true);
  expect(clearTimeoutNative).toHaveBeenCalledWith(pending[0]);
  expect(p.timerHandles.has(pending[0])).toBe(false);
  expect(tick2).not.toHaveBeenCalled();
  win.__truongpaper_set_paused(false);
  const rearmed = p.latestTimer()!;
  expect(rearmed[0]).not.toBe(pending[0]);
  p.fireTimerHandle(rearmed[0]);
  expect(tick2).toHaveBeenCalledTimes(1);

  // clearTimeout removes the entry: even the stale native callback is dropped.
  const tick3 = vi.fn();
  const id3 = win.setTimeout(tick3, 100);
  const armed3 = p.latestTimer()!;
  const staleCb = armed3[1].cb as () => void;
  win.clearTimeout(id3);
  expect(clearTimeoutNative).toHaveBeenCalledWith(armed3[0]);
  staleCb();
  expect(tick3).not.toHaveBeenCalled();

  // Intervals fire repeatedly, re-arming a new native timeout each time.
  const itick = vi.fn();
  const iid = win.setInterval(itick, 50);
  let ih = p.latestTimer()!;
  p.fireTimerHandle(ih[0]);
  expect(itick).toHaveBeenCalledTimes(1);
  ih = p.latestTimer()!;
  p.fireTimerHandle(ih[0]);
  expect(itick).toHaveBeenCalledTimes(2);
  const staleIntervalCb = ih[1].cb as () => void;
  win.clearInterval(iid);
  staleIntervalCb();
  expect(itick).toHaveBeenCalledTimes(2);
});

it('freezes animations and audio contexts created while paused until resume', () => {
  const p = page();
  const { win } = p;
  win.__truongpaper_set_paused(true);
  const element = new p.FakeElement();
  const anim = element.animate();
  expect(anim.playState).toBe('paused');
  const Ctx = (win as unknown as { AudioContext: new () => InstanceType<typeof p.FakeAudioContext> }).AudioContext;
  const ctx = new Ctx();
  expect(ctx.suspend).toHaveBeenCalledTimes(1);
  expect(ctx.state).toBe('suspended');
  win.__truongpaper_set_paused(false);
  expect(anim.playState).toBe('running');
  expect(ctx.resume).toHaveBeenCalledTimes(1);
  expect(ctx.state).toBe('running');
});

it('suspends contexts that connect while paused, bypasses offline rendering, dedupes master gain', () => {
  const { win, AudioNode } = page();
  let gainCreations = 0;
  const master = { gain: { value: 1 } };
  const context = {
    destination: {},
    state: 'running',
    createGain: () => { gainCreations += 1; return master; },
    addEventListener: vi.fn(),
    suspend: vi.fn(async () => {}),
    resume: vi.fn(async () => {}),
  };
  win.__truongpaper_set_volume(0.5);
  win.__truongpaper_set_paused(true);
  const node = new AudioNode(context);
  node.connect(context.destination);
  expect(master.gain.value).toBe(0);
  expect(context.suspend).toHaveBeenCalledTimes(1);
  win.__truongpaper_set_paused(false);
  expect(context.resume).toHaveBeenCalledTimes(1);
  expect(master.gain.value).toBe(0.5);
  // A second node on the same context reuses the one master gain node.
  const node2 = new AudioNode(context);
  node2.connect(context.destination);
  expect(gainCreations).toBe(1);
  expect(AudioNode.nativeConnect).toHaveBeenCalledWith(master);
  // Offline rendering bypasses master routing entirely.
  const offline = {
    destination: {},
    state: 'running',
    startRendering: vi.fn(),
    createGain: vi.fn(() => master),
    addEventListener: vi.fn(),
    suspend: vi.fn(async () => {}),
    resume: vi.fn(async () => {}),
  };
  const offlineNode = new AudioNode(offline);
  expect(offlineNode.connect(offline.destination)).toBe(offline.destination);
  expect(offline.createGain).not.toHaveBeenCalled();
  expect(AudioNode.nativeConnect).toHaveBeenLastCalledWith(offline.destination);
});
