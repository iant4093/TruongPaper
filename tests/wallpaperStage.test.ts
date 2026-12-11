import { readFileSync } from 'node:fs';
import { runInNewContext } from 'node:vm';
import { expect, it, vi } from 'vitest';

const stage = readFileSync(new URL('../src-tauri/src/wallpaper-stage.js', import.meta.url), 'utf8');

function page(opts: { nullRootAtLoad?: boolean; reducedMotion?: boolean; computedOpacity?: string } = {}) {
  const cover = { textContent: '', remove: vi.fn() };
  const root = {
    append: vi.fn(),
    animate: vi.fn(() => ({})),
  };
  const dispatched: string[] = [];
  // location.href assignments are COUNTED (the ready handshake must send
  // exactly once; a plain field cannot distinguish one send from repeats).
  let hrefValue = '';
  let hrefSets = 0;
  const location: Record<string, unknown> = {};
  Object.defineProperty(location, 'href', {
    configurable: true,
    enumerable: true,
    get: () => hrefValue,
    set: (value: string) => { hrefSets += 1; hrefValue = value; },
  });
  const win: Record<string, unknown> = {
    location,
    dispatchEvent: (event: { type: string }) => {
      dispatched.push(event.type);
      return true;
    },
  };
  const document: Record<string, unknown> = {
    documentElement: opts.nullRootAtLoad ? null : root,
    createElement: () => cover,
  };
  // Captured observer instances + callbacks: the conceal-on-<html>-appears
  // retry is unreachable unless a test can fire the registration the stage
  // made while documentElement was null.
  const observers: Array<{ cb: () => void; observe: ReturnType<typeof vi.fn>; disconnect: ReturnType<typeof vi.fn> }> = [];
  class FakeMutationObserver {
    observe = vi.fn();
    disconnect = vi.fn();
    constructor(cb: () => void) {
      observers.push({ cb, observe: this.observe, disconnect: this.disconnect });
    }
  }
  const matchMedia = vi.fn((_query: string) => ({ matches: opts.reducedMotion ?? false }));
  const getComputedStyle = vi.fn((_el: unknown) => ({ opacity: opts.computedOpacity ?? '1' }));
  // Queued (NOT synchronous) frame/timer clocks: the ready handshake is a
  // double-rAF raced against a 200ms fallback — firing both synchronously
  // would collapse that timing and could not prove which path sent, or
  // that only one send happened.
  const rafQueue: Array<(time: number) => void> = [];
  const timers: Array<{ cb: () => void; delay: number | undefined }> = [];
  runInNewContext(stage, {
    window: win,
    document,
    MutationObserver: FakeMutationObserver,
    matchMedia,
    getComputedStyle,
    Event: class {
      constructor(readonly type: string) {}
    },
    requestAnimationFrame: (cb: (time: number) => void) => { rafQueue.push(cb); return rafQueue.length; },
    setTimeout: (cb: () => void, delay?: number) => { timers.push({ cb, delay }); return timers.length; },
  });
  const reveal = win.__truongpaper_reveal as () => void;
  const signalReady = win.__truongpaper_signal_ready as (() => void) | undefined;
  const stepRaf = () => { const cb = rafQueue.shift(); if (cb) cb(0); };
  const fireTimers = () => { for (const timer of timers.splice(0)) timer.cb(); };
  return { cover, root, win, document, matchMedia, getComputedStyle, dispatched, reveal, observers, rafQueue, timers, signalReady, stepRaf, fireTimers, readyHrefSets: () => hrefSets };
}

it('stage reveal latches after a successful reveal (single dispatch, single fade)', () => {
  const p = page();
  p.reveal();
  p.reveal();
  expect(p.root.animate).toHaveBeenCalledTimes(1);
  expect(p.cover.remove).toHaveBeenCalledTimes(1);
  expect(p.dispatched).toEqual(['truongpaper:revealed']);
});

it('round-22: a throwing reveal sequence does not latch — the retry dispatches', () => {
  const p = page();
  // First attempt: root.animate throws (the fallible leg).
  p.root.animate.mockImplementationOnce(() => {
    throw new TypeError('animate unavailable');
  });
  expect(() => p.reveal()).toThrow(/animate unavailable/);
  expect(p.dispatched).toEqual([]); // dispatch skipped by the throw
  // Retry (the host's eval-with-retry): must run the whole reveal,
  // not return silently behind a latch set before the throw.
  p.reveal();
  expect(p.root.animate).toHaveBeenCalledTimes(2);
  expect(p.dispatched).toEqual(['truongpaper:revealed']);
  // And now it IS latched.
  p.reveal();
  expect(p.root.animate).toHaveBeenCalledTimes(2);
  expect(p.dispatched).toEqual(['truongpaper:revealed']);
});

it('round-22: a throwing matchMedia does not latch either', () => {
  const p = page();
  p.matchMedia.mockImplementationOnce(() => {
    throw new Error('matchMedia unavailable');
  });
  expect(() => p.reveal()).toThrow(/matchMedia unavailable/);
  expect(p.dispatched).toEqual([]);
  p.reveal();
  expect(p.dispatched).toEqual(['truongpaper:revealed']);
});

it('round-22: a null root at reveal time throws without latching; reveal succeeds once the root exists', () => {
  const p = page({ nullRootAtLoad: true });
  expect(() => p.reveal()).toThrow();
  expect(p.dispatched).toEqual([]);
  // The parser creates <html>: the retry reveals for real.
  p.document.documentElement = p.root;
  p.reveal();
  expect(p.root.animate).toHaveBeenCalledTimes(1);
  expect(p.dispatched).toEqual(['truongpaper:revealed']);
  p.reveal();
  expect(p.dispatched).toEqual(['truongpaper:revealed']);
});

it('round-25: conceal-on-<html>-appears retry: a null root at load registers an observer that conceals + disconnects when <html> arrives', () => {
  const p = page({ nullRootAtLoad: true });
  // No root yet: nothing appended, and the stage must be watching for it.
  expect(p.root.append).not.toHaveBeenCalled();
  expect(p.observers).toHaveLength(1);
  expect(p.observers[0].observe).toHaveBeenCalledWith(p.document, { childList: true });
  // The parser creates <html>: firing the captured callback conceals onto
  // the new root and stops observing (one-shot retry).
  p.document.documentElement = p.root;
  p.observers[0].cb();
  expect(p.root.append).toHaveBeenCalledTimes(1);
  expect(p.root.append).toHaveBeenCalledWith(p.cover);
  expect(p.observers[0].disconnect).toHaveBeenCalledTimes(1);
});

it('round-25: ready handshake via double-rAF: no send after one frame, sent once after the second, never repeated', () => {
  const p = page();
  expect(p.signalReady).toBeTypeOf('function');
  p.signalReady!();
  // Scheduled, not sent synchronously; one frame is not enough (double-rAF).
  expect(p.win.location).toMatchObject({ href: '' });
  expect(p.readyHrefSets()).toBe(0);
  expect(p.rafQueue).toHaveLength(1);
  expect(p.timers).toEqual([expect.objectContaining({ delay: 200 })]);
  p.stepRaf();
  expect(p.readyHrefSets()).toBe(0);
  expect((p.win.location as { href: string }).href).toBe('');
  // Second frame: the ready navigation fires exactly once, correct href.
  p.stepRaf();
  expect((p.win.location as { href: string }).href).toBe('wpe://localhost/__truongpaper_ready__');
  expect(p.readyHrefSets()).toBe(1);
  // The 200ms fallback timer and any further frames must NOT re-send, and
  // re-calling signal_ready queues nothing (the scheduled latch).
  p.fireTimers();
  p.stepRaf();
  p.stepRaf();
  p.signalReady!();
  p.stepRaf();
  p.fireTimers();
  expect(p.readyHrefSets()).toBe(1);
});

it('round-25: ready handshake 200ms fallback: a throttled frame clock still sends once, and late frames do not re-send', () => {
  const p = page();
  p.signalReady!();
  // No rAF ever runs (covered desktop): the fallback timer sends.
  expect(p.timers.map((t) => t.delay)).toEqual([200]);
  p.fireTimers();
  expect((p.win.location as { href: string }).href).toBe('wpe://localhost/__truongpaper_ready__');
  expect(p.readyHrefSets()).toBe(1);
  // Frames arriving after the fallback must not send a second time.
  p.stepRaf();
  p.stepRaf();
  expect(p.readyHrefSets()).toBe(1);
});

it('round-25: reveal under prefers-reduced-motion skips the fade but still removes the cover and dispatches', () => {
  const p = page({ reducedMotion: true });
  p.reveal();
  expect(p.matchMedia).toHaveBeenCalledWith('(prefers-reduced-motion: reduce)');
  expect(p.root.animate).not.toHaveBeenCalled();
  expect(p.cover.remove).toHaveBeenCalledTimes(1);
  expect(p.dispatched).toEqual(['truongpaper:revealed']);
});

it("round-25: reveal fade animates from 0 to the root's computed opacity with the pinned id/duration/easing", () => {
  const p = page({ computedOpacity: '0.42' });
  p.reveal();
  expect(p.getComputedStyle).toHaveBeenCalledWith(p.root);
  expect(p.matchMedia).toHaveBeenCalledWith('(prefers-reduced-motion: reduce)');
  expect(p.root.animate).toHaveBeenCalledTimes(1);
  expect(p.root.animate).toHaveBeenCalledWith(
    [{ opacity: 0 }, { opacity: '0.42' }],
    { id: 'truongpaper-reveal', duration: 180, easing: 'ease-out' },
  );
});
