// @vitest-environment jsdom
// tests/setup.test.tsx — pins the actual vitest jsdom globals for storage
// (see tests/setup.ts: the old re-exposure shim was dead code because
// vitest already populates both from the jsdom window).
import { afterEach, describe, expect, it } from 'vitest';
import { clearMocks } from '@tauri-apps/api/mocks';
import { invoke } from '@tauri-apps/api/core';
import { getCurrentWindow } from '@tauri-apps/api/window';
import { emit, emitTo, listen } from '@tauri-apps/api/event';
import {
  installBrowserPreviewMocksIfNeeded,
  resetBrowserPreviewMocks,
} from '../src/dev/mockTauri';
import { photoPreviewSrc, toAssetUrl, wallpaperPreviewSrc } from '../src/lib/format';

afterEach(() => {
  localStorage.clear();
  sessionStorage.clear();
});

describe('vitest jsdom storage globals', () => {
  it('global localStorage IS the jsdom window localStorage and works', () => {
    // Round-30 #26: identity vs window.localStorage is tautological here
    // (vitest's populateGlobal copies the jsdom window's globals onto
    // globalThis by design, so the equality holds even for a swapped-in
    // plain storage). The distinguishing pin is the jsdom Storage class:
    // a Node-side storage (or plain object) is not an instance of it.
    expect(window.Storage).toBeTypeOf('function');
    expect(localStorage).toBeInstanceOf(window.Storage);
    expect(globalThis.localStorage).toBeInstanceOf(window.Storage);
    localStorage.setItem('probe-key', 'probe-value');
    expect(window.localStorage.getItem('probe-key')).toBe('probe-value');
    expect(localStorage.getItem('probe-key')).toBe('probe-value');
  });

  it('global sessionStorage IS the jsdom window sessionStorage and works', () => {
    // Round-30 #26: same non-tautological pin as localStorage above.
    expect(sessionStorage).toBeInstanceOf(window.Storage);
    expect(globalThis.sessionStorage).toBeInstanceOf(window.Storage);
    sessionStorage.setItem('probe-key', 'probe-value');
    expect(window.sessionStorage.getItem('probe-key')).toBe('probe-value');
    expect(sessionStorage.getItem('probe-key')).toBe('probe-value');
  });
});

describe('round-42 #98 browser-preview installer reset', () => {
  afterEach(() => {
    // Leave a working 'main'-label install behind (the singleton every
    // other suite's beforeAll installs) rather than cleared internals.
    try { resetBrowserPreviewMocks(); } catch { /* storage legs above do not depend on it */ }
  });

  it('clearMocks then reinstall works: invoke is usable again after a raw clearMocks + install', async () => {
    installBrowserPreviewMocksIfNeeded();
    const before = await invoke<{ fpsCap: unknown }>('settings_get');
    expect(before.fpsCap).toBe(60); // seed default
    // Mutate the singleton backend, then raw-clear the Tauri mocks:
    // clearMocks deletes internals.invoke, so a naive
    // `if ('__TAURI_INTERNALS__' in window) return` installer would
    // strand invoke unusable forever.
    await invoke('settings_update', { settings: { fpsCap: 120 } });
    expect((await invoke<{ fpsCap: unknown }>('settings_get')).fpsCap).toBe(120);
    clearMocks();
    const internals = (window as unknown as { __TAURI_INTERNALS__?: { invoke?: unknown } }).__TAURI_INTERNALS__;
    expect(typeof internals?.invoke).not.toBe('function');
    // Reinstall falls through (invoke missing) and works.
    installBrowserPreviewMocksIfNeeded();
    const after = await invoke<{ fpsCap: unknown }>('settings_get');
    expect(after).toBeTruthy();
    expect(typeof after).toBe('object');
    // Round-43 #95: the reinstall is a FRESH singleton (seed restored —
    // the pre-clear mutation does NOT survive a raw clearMocks) under
    // the default 'main' label, with convertFileSrc restored too.
    expect(after.fpsCap).toBe(60);
    expect(getCurrentWindow().label).toBe('main');
    const internalsAfter = (window as unknown as { __TAURI_INTERNALS__?: { convertFileSrc?: unknown } }).__TAURI_INTERNALS__;
    expect(typeof internalsAfter?.convertFileSrc).toBe('function');
  });

  it('round-43 #98: installer label-switch — installBrowserPreviewMocksIfNeeded("tray-popover") over a live main install switches the window label WITHOUT resetting the backend singleton', async () => {
    installBrowserPreviewMocksIfNeeded();
    await invoke('settings_update', { settings: { fpsCap: 120 } });
    expect((await invoke<{ fpsCap: unknown }>('settings_get')).fpsCap).toBe(120);
    expect(getCurrentWindow().label).toBe('main');
    // Label switch on the LIVE install (invoke present): windows are
    // repaired to the new label, but the IPC singleton (and its
    // mutated settings) must survive — only resetBrowserPreviewMocks
    // may mint a fresh backend.
    installBrowserPreviewMocksIfNeeded('tray-popover');
    expect(getCurrentWindow().label).toBe('tray-popover');
    expect((await invoke<{ fpsCap: unknown }>('settings_get')).fpsCap).toBe(120);
    // And back: default label wins again on the next install call,
    // still without a backend reset.
    installBrowserPreviewMocksIfNeeded();
    expect(getCurrentWindow().label).toBe('main');
    expect((await invoke<{ fpsCap: unknown }>('settings_get')).fpsCap).toBe(120);
  });

  it('round-44 #98: callback-field partial install — a live invoke whose callback field was deleted/non-function/throwing/with a bogus registry forces a FRESH reinstall (seed restored, fields usable again)', async () => {
    const internalsOf = () => (window as unknown as {
      __TAURI_INTERNALS__: Record<string, unknown>;
    }).__TAURI_INTERNALS__;
    // Each breakage: seed a marker (fpsCap 120), break ONE callback
    // field, reinstall. A live-singleton return would keep the marker
    // (and the broken field, so event delivery through it stays dead);
    // the correct behavior is the full reinstall: fresh backend (seed
    // fpsCap 60) with every callback field usable again.
    const breakages: Array<{ label: string; breakIt: (internals: Record<string, unknown>) => void }> = [
      { label: 'runCallback deleted', breakIt: (i) => { delete i.runCallback; } },
      { label: 'transformCallback deleted', breakIt: (i) => { delete i.transformCallback; } },
      { label: 'unregisterCallback replaced non-function', breakIt: (i) => { i.unregisterCallback = 'nope'; } },
      { label: 'callbacks registry set to a non-object', breakIt: (i) => { i.callbacks = 42; } },
    ];
    for (const { label, breakIt } of breakages) {
      installBrowserPreviewMocksIfNeeded();
      await invoke('settings_update', { settings: { fpsCap: 120 } });
      expect((await invoke<{ fpsCap: unknown }>('settings_get')).fpsCap, label).toBe(120);
      breakIt(internalsOf());
      // The reinstall itself must not throw on a throwing getter.
      expect(() => installBrowserPreviewMocksIfNeeded(), label).not.toThrow();
      const internals = internalsOf();
      expect(typeof internals.transformCallback, label).toBe('function');
      expect(typeof internals.runCallback, label).toBe('function');
      expect(typeof internals.unregisterCallback, label).toBe('function');
      expect(internals.callbacks, label).not.toBe(42);
      // Fresh singleton: the marker mutation is gone, label is main,
      // and invoke + event delivery work again through the new fields.
      expect((await invoke<{ fpsCap: unknown }>('settings_get')).fpsCap, label).toBe(60);
      expect(getCurrentWindow().label, label).toBe('main');
      let delivered = 0;
      const un = await listen('round44-callback-repair', () => { delivered += 1; });
      try {
        await emit('round44-callback-repair', { n: 1 });
        expect(delivered, label).toBe(1);
      } finally {
        un();
      }
    }
  });

  it('round-44 #98: callback-field THROWING GETTER — reads as missing, so reinstall must not throw and must restore a usable field', async () => {
    // PROD-OWNED FAILURE (round-44): currently FAILS — the full
    // reinstall path calls mockIPC, which ASSIGNS `runCallback` onto
    // the existing internals object; a getter-only field makes that
    // assignment throw TypeError out of installBrowserPreviewMocksIfNeeded,
    // even though the guarded read correctly detected the field as
    // missing. Pinned to the intended behavior (prod comment at the
    // callbacksPresent probe): throwing getter = missing = reinstall.
    installBrowserPreviewMocksIfNeeded();
    await invoke('settings_update', { settings: { fpsCap: 120 } });
    const internals = (window as unknown as { __TAURI_INTERNALS__: Record<string, unknown> }).__TAURI_INTERNALS__;
    Object.defineProperty(internals, 'runCallback', {
      configurable: true,
      get() { throw new Error('runCallback getter exploded (round-44)'); },
    });
    expect(() => installBrowserPreviewMocksIfNeeded()).not.toThrow();
    const after = (window as unknown as { __TAURI_INTERNALS__: Record<string, unknown> }).__TAURI_INTERNALS__;
    expect(typeof after.runCallback).toBe('function');
    expect((await invoke<{ fpsCap: unknown }>('settings_get')).fpsCap).toBe(60);
  });

  it('round-44 #98: convertFileSrc-only partial install repairs WITHOUT a backend reset (marker survives, convert restored)', async () => {
    // The twin of the callback-field legs: a missing convertFileSrc with
    // a COMPLETE callback registry is the cheap repair path — the live
    // singleton (and its mutated settings) must survive, only the one
    // field is restored. A full-reinstall mutant would reset fpsCap.
    installBrowserPreviewMocksIfNeeded();
    await invoke('settings_update', { settings: { fpsCap: 120 } });
    const internals = (window as unknown as { __TAURI_INTERNALS__: Record<string, unknown> }).__TAURI_INTERNALS__;
    delete internals.convertFileSrc;
    expect(typeof internals.convertFileSrc).not.toBe('function');
    installBrowserPreviewMocksIfNeeded();
    const after = (window as unknown as { __TAURI_INTERNALS__: Record<string, unknown> }).__TAURI_INTERNALS__;
    expect(typeof after.convertFileSrc).toBe('function');
    expect((await invoke<{ fpsCap: unknown }>('settings_get')).fpsCap).toBe(120);
  });

  it('resetBrowserPreviewMocks installs a FRESH singleton (seed state restored) under the default main label', async () => {
    installBrowserPreviewMocksIfNeeded();
    await invoke('settings_update', { settings: { fpsCap: 120 } });
    expect((await invoke<{ fpsCap: unknown }>('settings_get')).fpsCap).toBe(120);
    resetBrowserPreviewMocks();
    // Fresh backend: the mutation is gone (seed fpsCap 60 again).
    expect((await invoke<{ fpsCap: unknown }>('settings_get')).fpsCap).toBe(60);
    expect(getCurrentWindow().label).toBe('main');
  });

  it('installer currentLabel tray leg: resetBrowserPreviewMocks("tray-popover") makes tray-popover the current window label', async () => {
    resetBrowserPreviewMocks('tray-popover');
    expect(getCurrentWindow().label).toBe('tray-popover');
    // Commands still dispatch under the tray label.
    const settings = await invoke<{ fpsCap: unknown }>('settings_get');
    expect(settings.fpsCap).toBe(60);
    // And back: the default label wins again on reset.
    resetBrowserPreviewMocks();
    expect(getCurrentWindow().label).toBe('main');
  });

  it('round-43 #98: event payload clone isolation — a mutating listener cannot leak into another listener, the emitter payload, or the backend', async () => {
    installBrowserPreviewMocksIfNeeded();
    const seenBySecond: unknown[] = [];
    const un1 = await listen<{ nested: { count: number }; top: string }>('round43-clone-event', (e) => {
      e.payload.nested.count = 999;
      e.payload.top = 'MUTATED-BY-LISTENER-1';
    });
    const un2 = await listen<{ nested: { count: number }; top: string }>('round43-clone-event', (e) => {
      seenBySecond.push(structuredClone(e.payload));
    });
    try {
      const payload = { nested: { count: 1 }, top: 'orig' };
      await emit('round43-clone-event', payload);
      // Per-listener clone: listener 2 sees the pristine payload and
      // the emitter's own object is untouched.
      expect(seenBySecond).toEqual([{ nested: { count: 1 }, top: 'orig' }]);
      expect(payload).toEqual({ nested: { count: 1 }, top: 'orig' });
      // Backend-emitted payloads too: mutating the delivered
      // settings://changed payload must not poison stored settings.
      let sawChanged = false;
      const un3 = await listen<{ fpsCap: number }>('settings://changed', (e) => {
        sawChanged = true;
        e.payload.fpsCap = 999;
      });
      try {
        await invoke('settings_update', { settings: { fpsCap: 120 } });
        expect(sawChanged).toBe(true);
        expect((await invoke<{ fpsCap: unknown }>('settings_get')).fpsCap).toBe(120);
      } finally {
        un3();
      }
    } finally {
      un1();
      un2();
    }
  });

  it('round-43 #98: emitTo/listen target filtering — targeted emits reach only the matching label; broadcasts reach every listener', async () => {
    installBrowserPreviewMocksIfNeeded();
    const mainSeen: number[] = [];
    const traySeen: number[] = [];
    const listenTargeted = listen as unknown as (
      event: string,
      cb: (e: { payload: { n: number } }) => void,
      options?: { target: string },
    ) => Promise<() => void>;
    const unMain = await listenTargeted('round43-target-event', (e) => { mainSeen.push(e.payload.n); }, { target: 'main' });
    const unTray = await listenTargeted('round43-target-event', (e) => { traySeen.push(e.payload.n); }, { target: 'tray-popover' });
    try {
      await emitTo('tray-popover', 'round43-target-event', { n: 1 });
      expect(traySeen).toEqual([1]);
      expect(mainSeen).toEqual([]);
      await emitTo('main', 'round43-target-event', { n: 2 });
      expect(mainSeen).toEqual([2]);
      expect(traySeen).toEqual([1]);
      // Broadcast (plugin:event|emit) ignores listener targets.
      await emit('round43-target-event', { n: 3 });
      expect(mainSeen).toEqual([2, 3]);
      expect(traySeen).toEqual([1, 3]);
      // A target nobody listens on delivers nowhere.
      await emitTo('no-such-window', 'round43-target-event', { n: 4 });
      expect(mainSeen).toEqual([2, 3]);
      expect(traySeen).toEqual([1, 3]);
    } finally {
      unMain();
      unTray();
    }
  });

  it('convertFileSrc installed leg: format.ts protocol branches execute against the installed mock convertFileSrc', () => {
    installBrowserPreviewMocksIfNeeded();
    const internals = (window as unknown as { __TAURI_INTERNALS__?: { convertFileSrc?: unknown } }).__TAURI_INTERNALS__;
    expect(typeof internals?.convertFileSrc).toBe('function');
    // toAssetUrl: a local path goes through the installed convertFileSrc
    // (asset protocol) instead of falling through to the raw path.
    const asset = toAssetUrl('/Users/me/wallpaper.jpg');
    expect(asset).not.toBe('/Users/me/wallpaper.jpg');
    expect(asset).toContain('asset');
    expect(asset).toContain(encodeURIComponent('/Users/me/wallpaper.jpg'));
    // Remote/data URLs pass through untouched (no conversion).
    expect(toAssetUrl('https://example.com/x.jpg')).toBe('https://example.com/x.jpg');
    // wallpaperPreviewSrc: local preview paths take the
    // wallpaper-preview protocol branch with the ?v=bytes stamp.
    const wp = wallpaperPreviewSrc({ wallpaperId: 'workshop:42', previewPath: '/local/preview.jpg', bytes: 1234 });
    expect(wp).toContain('wallpaper-preview');
    expect(wp).toContain('?v=1234');
    // photoPreviewSrc: the photo-preview branch likewise.
    const pp = photoPreviewSrc({ id: 'photo-9', filePath: '/local/photo.jpg', downloadedAt: 777 } as never);
    expect(pp).toContain('photo-preview');
    expect(pp).toContain('?v=777');
  });
});
