import { readFileSync } from 'node:fs';
import { runInNewContext } from 'node:vm';
import { expect, it, vi } from 'vitest';

const stage = readFileSync(new URL('../src-tauri/src/wallpaper-stage.js', import.meta.url), 'utf8');

function page(opts: { nullRootAtLoad?: boolean } = {}) {
  const cover = { textContent: '', remove: vi.fn() };
  const root = {
    append: vi.fn(),
    animate: vi.fn(() => ({})),
  };
  const dispatched: string[] = [];
  const win: Record<string, unknown> = {
    location: { href: '' },
    dispatchEvent: (event: { type: string }) => {
      dispatched.push(event.type);
      return true;
    },
  };
  const document: Record<string, unknown> = {
    documentElement: opts.nullRootAtLoad ? null : root,
    createElement: () => cover,
  };
  class FakeMutationObserver {
    observe = vi.fn();
    disconnect = vi.fn();
    constructor(_cb: unknown) {}
  }
  const matchMedia = vi.fn(() => ({ matches: false }));
  runInNewContext(stage, {
    window: win,
    document,
    MutationObserver: FakeMutationObserver,
    matchMedia,
    getComputedStyle: () => ({ opacity: '1' }),
    Event: class {
      constructor(readonly type: string) {}
    },
    requestAnimationFrame: (cb: () => void) => cb(),
    setTimeout: (cb: () => void) => cb(),
  });
  const reveal = win.__truongpaper_reveal as () => void;
  return { cover, root, win, document, matchMedia, dispatched, reveal };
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
