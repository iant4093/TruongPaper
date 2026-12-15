// @vitest-environment jsdom
// tests/setup.test.tsx — pins the actual vitest jsdom globals for storage
// (see tests/setup.ts: the old re-exposure shim was dead code because
// vitest already populates both from the jsdom window).
import { afterEach, describe, expect, it, vi } from 'vitest';
import { clearMocks } from '@tauri-apps/api/mocks';
import { invoke } from '@tauri-apps/api/core';
import { getCurrentWindow } from '@tauri-apps/api/window';
import { getCurrentWebview } from '@tauri-apps/api/webview';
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

  it('round-50 #98: label-switch PROBE — split/mismatched metadata (currentWindow=main, currentWebview=tray-popover) installed with tray-popover repairs EVERY label leg to tray-popover in one install while the invoke singleton + mutated backend survive; switching back repairs every leg to main the same way (a first-leg-wins probe would leave the webview leg stale)', async () => {
    installBrowserPreviewMocksIfNeeded();
    await invoke('settings_update', { settings: { fpsCap: 120 } });
    expect((await invoke<{ fpsCap: unknown }>('settings_get')).fpsCap).toBe(120);
    const internals = (window as unknown as {
      __TAURI_INTERNALS__: {
        invoke: unknown;
        metadata: {
          currentWindow: { label: string };
          currentWebview: { label: string; windowLabel: string };
        };
      };
    }).__TAURI_INTERNALS__;
    const invokeBefore = internals.invoke;
    // Tamper ONLY the webview legs: the install is now split/mismatched
    // (window says main, webview says tray-popover). A probe that trusts
    // the first leg it reads would misjudge this as a live main install.
    internals.metadata.currentWebview.label = 'tray-popover';
    internals.metadata.currentWebview.windowLabel = 'tray-popover';
    expect(internals.metadata.currentWindow.label).toBe('main');
    installBrowserPreviewMocksIfNeeded('tray-popover');
    expect(getCurrentWindow().label).toBe('tray-popover');
    expect(getCurrentWebview().label).toBe('tray-popover');
    expect(internals.invoke).toBe(invokeBefore);
    expect((await invoke<{ fpsCap: unknown }>('settings_get')).fpsCap).toBe(120);
    installBrowserPreviewMocksIfNeeded();
    expect(getCurrentWindow().label).toBe('main');
    expect(getCurrentWebview().label).toBe('main');
    expect(internals.invoke).toBe(invokeBefore);
    expect((await invoke<{ fpsCap: unknown }>('settings_get')).fpsCap).toBe(120);
  });

  it('round-51 #98: per-read-CHANGING holder probe — a __TAURI_INTERNALS__ getter returning a FRESH holder object on every read can never verify live (identity re-read mismatches), so install escalates to a wholesale reinstall: afterwards consecutive holder reads are IDENTICAL, invoke works on a fresh seed, and labels are main', async () => {
    installBrowserPreviewMocksIfNeeded();
    await invoke('settings_update', { settings: { fpsCap: 120 } });
    expect((await invoke<{ fpsCap: unknown }>('settings_get')).fpsCap).toBe(120);
    const realHolder = (window as unknown as { __TAURI_INTERNALS__: Record<string, unknown> }).__TAURI_INTERNALS__;
    let reads = 0;
    Object.defineProperty(window, '__TAURI_INTERNALS__', {
      configurable: true, enumerable: true,
      get() { reads += 1; return { ...realHolder }; },
    });
    // Sanity: per-read-changing (two reads, two identities).
    const w = window as unknown as { __TAURI_INTERNALS__: unknown };
    expect(w.__TAURI_INTERNALS__).not.toBe(w.__TAURI_INTERNALS__);
    expect(() => installBrowserPreviewMocksIfNeeded()).not.toThrow();
    // Wholesale replace landed: the holder is STABLE across reads now.
    const after1 = w.__TAURI_INTERNALS__;
    const after2 = w.__TAURI_INTERNALS__;
    expect(after1).toBe(after2);
    expect(reads).toBeGreaterThanOrEqual(2);
    // Fresh seed (marker gone) + labels repaired.
    expect((await invoke<{ fpsCap: unknown }>('settings_get')).fpsCap).toBe(60);
    expect(getCurrentWindow().label).toBe('main');
    expect(getCurrentWebview().label).toBe('main');
  });

  it('round-51 #98: probe NULL-LABEL repair — metadata with BOTH label legs nulled fails the label probe, so install repairs EVERY label leg back to main on the LIVE singleton (marker survives: a null label is a label-switch repair, NOT a wholesale reinstall)', async () => {
    installBrowserPreviewMocksIfNeeded();
    await invoke('settings_update', { settings: { fpsCap: 120 } });
    expect((await invoke<{ fpsCap: unknown }>('settings_get')).fpsCap).toBe(120);
    const internals = (window as unknown as {
      __TAURI_INTERNALS__: {
        metadata: {
          currentWindow: { label: string | null };
          currentWebview: { label: string | null; windowLabel: string | null };
        };
      };
    }).__TAURI_INTERNALS__;
    internals.metadata.currentWindow.label = null;
    internals.metadata.currentWebview.label = null;
    internals.metadata.currentWebview.windowLabel = null;
    expect(() => installBrowserPreviewMocksIfNeeded()).not.toThrow();
    expect(getCurrentWindow().label).toBe('main');
    expect(getCurrentWebview().label).toBe('main');
    // Cheap label repair: the live backend singleton (and its marker survives).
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

  it('round-45 #96: reserved-char EXACT asset encoding — toAssetUrl returns the exact single-encoded asset URL (hardcoded literal, no double-encoding)', () => {
    installBrowserPreviewMocksIfNeeded();
    // encodeURIComponent('/a b/c?d&e#f%g+h.jpg') spelled out literally:
    // a double-encode mutant (%2520…) or a raw pass-through fails equality.
    expect(toAssetUrl('/a b/c?d&e#f%g+h.jpg'))
      .toBe('asset://localhost/%2Fa%20b%2Fc%3Fd%26e%23f%25g%2Bh.jpg');
    expect(toAssetUrl('/café/日本.jpg'))
      .toBe('asset://localhost/%2Fcaf%C3%A9%2F%E6%97%A5%E6%9C%AC.jpg');
  });

  it('round-45 #98: event-internals unregisterListener deletion — install REPAIRS it (marker survives, listen/emit/unlisten work end-to-end)', async () => {
    installBrowserPreviewMocksIfNeeded();
    await invoke('settings_update', { settings: { fpsCap: 120 } });
    expect((await invoke<{ fpsCap: unknown }>('settings_get')).fpsCap).toBe(120);
    const eventInternalsOf = () => (window as unknown as {
      __TAURI_EVENT_PLUGIN_INTERNALS__: Record<string, unknown>;
    }).__TAURI_EVENT_PLUGIN_INTERNALS__;
    expect(typeof eventInternalsOf().unregisterListener).toBe('function');
    delete eventInternalsOf().unregisterListener;
    expect(typeof eventInternalsOf().unregisterListener).not.toBe('function');
    expect(() => installBrowserPreviewMocksIfNeeded()).not.toThrow();
    // Repair, not reinstall: the seeded marker survives (the cheap
    // windows/convert repair class), and unregisterListener is back.
    expect(typeof eventInternalsOf().unregisterListener).toBe('function');
    expect((await invoke<{ fpsCap: unknown }>('settings_get')).fpsCap).toBe(120);
    // Unlisten goes through __TAURI_EVENT_PLUGIN_INTERNALS__.unregisterListener
    // (event.js): with the field deleted it threw TypeError; repaired, the
    // full listen → emit → unlisten → emit cycle works.
    let delivered = 0;
    const un = await listen('round45-unregister-repair', () => { delivered += 1; });
    try {
      await emit('round45-unregister-repair', {});
      expect(delivered).toBe(1);
      expect(() => un()).not.toThrow();
      await emit('round45-unregister-repair', {});
      expect(delivered).toBe(1);
    } finally {
      try { un(); } catch { /* already unlistened */ }
    }
  });

  it('round-54 #98: mockTauri event unregister RE-PROBE — after unlisten the handler is fully gone (emit silent); a fresh listen on the same event + callback receives EXACTLY once (no zombie duplicate from the first registration); double-unlisten is safe', async () => {
    installBrowserPreviewMocksIfNeeded();
    const seen: number[] = [];
    const cb = (e: { payload: { n: number } }) => { seen.push(e.payload.n); };
    const un1 = await listen('round54-unregister-reprobe', cb);
    await emit('round54-unregister-reprobe', { n: 1 });
    expect(seen).toEqual([1]);
    un1();
    await emit('round54-unregister-reprobe', { n: 2 });
    expect(seen).toEqual([1]); // unregistered: silent
    const un2 = await listen('round54-unregister-reprobe', cb);
    try {
      await emit('round54-unregister-reprobe', { n: 3 });
      expect(seen).toEqual([1, 3]); // exactly once — the first registration is really gone
      expect(() => un2()).not.toThrow();
      expect(() => un2()).not.toThrow(); // double-unlisten: safe no-op
      await emit('round54-unregister-reprobe', { n: 4 });
      expect(seen).toEqual([1, 3]);
    } finally {
      try { un2(); } catch { /* already unlistened */ }
    }
  });

  it('round-45 #98: metadata split-object legs — only currentWindow / only currentWebview / windowLabel-only metadata all REPAIR (marker survives, both window+webview labels read)', async () => {
    const metadataOf = () => (window as unknown as {
      __TAURI_INTERNALS__: { metadata: Record<string, unknown> };
    }).__TAURI_INTERNALS__.metadata as Record<string, { label?: unknown; windowLabel?: unknown } | undefined>;
    const legs: Array<{ label: string; breakIt: (metadata: Record<string, { label?: unknown; windowLabel?: unknown } | undefined>) => void }> = [
      { label: 'only currentWindow', breakIt: (md) => { delete md.currentWebview; } },
      { label: 'only currentWebview', breakIt: (md) => { delete md.currentWindow; } },
      { label: 'windowLabel-only (no label anywhere)', breakIt: (md) => { delete md.currentWindow; md.currentWebview = { windowLabel: 'main' }; } },
    ];
    for (const { label, breakIt } of legs) {
      installBrowserPreviewMocksIfNeeded();
      await invoke('settings_update', { settings: { fpsCap: 120 } });
      expect((await invoke<{ fpsCap: unknown }>('settings_get')).fpsCap, label).toBe(120);
      breakIt(metadataOf());
      expect(() => installBrowserPreviewMocksIfNeeded(), label).not.toThrow();
      // Repair (mockWindows class), not reinstall: marker survives.
      expect((await invoke<{ fpsCap: unknown }>('settings_get')).fpsCap, `${label}: marker survives`).toBe(120);
      // Complete metadata restored: BOTH currentWindow and currentWebview
      // (label + windowLabel) read the current label.
      expect(getCurrentWindow().label, label).toBe('main');
      expect(getCurrentWebview().label, label).toBe('main');
      expect(metadataOf().currentWindow?.label, label).toBe('main');
      expect(metadataOf().currentWebview?.label, label).toBe('main');
      expect(metadataOf().currentWebview?.windowLabel, label).toBe('main');
    }
  });

  it('round-45 #98: inert callback legs — noop transformCallback/runCallback and array callbacks force a FRESH reinstall (seed restored, delivery works)', async () => {
    const internalsOf = () => (window as unknown as {
      __TAURI_INTERNALS__: Record<string, unknown>;
    }).__TAURI_INTERNALS__;
    // A noop is typeof 'function', so the presence probe alone passes it
    // (and an array passes the registry object check) — but event
    // delivery through inert fields is dead. Correct behavior treats
    // inert fields as missing: full reinstall, fresh backend.
    const inertBreakages: Array<{ label: string; breakIt: (i: Record<string, unknown>) => void }> = [
      { label: 'noop transformCallback', breakIt: (i) => { i.transformCallback = () => undefined; } },
      { label: 'noop runCallback', breakIt: (i) => { i.runCallback = () => undefined; } },
      { label: 'array callbacks registry', breakIt: (i) => { i.callbacks = []; } },
    ];
    let legIndex = 0;
    for (const { label, breakIt } of inertBreakages) {
      legIndex += 1;
      // Indexed event name: the labels contain spaces, which the mock
      // event plugin now rejects (plugin:event|listen validation).
      const eventName = `round45-inert-${legIndex}`;
      installBrowserPreviewMocksIfNeeded();
      await invoke('settings_update', { settings: { fpsCap: 120 } });
      expect((await invoke<{ fpsCap: unknown }>('settings_get')).fpsCap, label).toBe(120);
      breakIt(internalsOf());
      expect(() => installBrowserPreviewMocksIfNeeded(), label).not.toThrow();
      const internals = internalsOf();
      expect(internals.callbacks instanceof Map, `${label}: registry is a Map again`).toBe(true);
      // Fresh singleton: marker gone, delivery through the new fields works.
      expect((await invoke<{ fpsCap: unknown }>('settings_get')).fpsCap, `${label}: fresh seed`).toBe(60);
      let delivered = 0;
      const un = await listen(eventName, () => { delivered += 1; });
      try {
        await emit(eventName, {});
        expect(delivered, label).toBe(1);
      } finally {
        un();
      }
    }
  });

  it('round-45 #98/#95: WINDOW-level throwing __TAURI_INTERNALS__ getter — installer must not throw and must land a usable fresh install', async () => {
    installBrowserPreviewMocksIfNeeded();
    expect((await invoke<{ fpsCap: unknown }>('settings_get')).fpsCap).toBe(60);
    // Hostile window-level accessor (single home for the #95 twin):
    // even READING window.__TAURI_INTERNALS__ throws. The probe catches
    // it (invoke missing), but the wholesale-replace leg must then
    // redefine the field instead of assigning through mockWindows'
    // mockInternals (getter-only assignment throws out of install).
    Object.defineProperty(window, '__TAURI_INTERNALS__', {
      configurable: true,
      enumerable: true,
      get() { throw new Error('window internals getter exploded (round-45)'); },
    });
    expect(() => (window as unknown as { __TAURI_INTERNALS__: unknown }).__TAURI_INTERNALS__).toThrow(/window internals getter exploded/);
    expect(() => installBrowserPreviewMocksIfNeeded()).not.toThrow();
    const internals = (window as unknown as { __TAURI_INTERNALS__: Record<string, unknown> }).__TAURI_INTERNALS__;
    expect(typeof internals.invoke).toBe('function');
    expect(typeof internals.transformCallback).toBe('function');
    expect((await invoke<{ fpsCap: unknown }>('settings_get')).fpsCap).toBe(60);
    expect(getCurrentWindow().label).toBe('main');
    let delivered = 0;
    const un = await listen('round45-window-getter', () => { delivered += 1; });
    try {
      await emit('round45-window-getter', {});
      expect(delivered).toBe(1);
    } finally {
      un();
    }
  });

  it('round-46 #98: EVENT-internals throwing getter + frozen holder install legs — window getter-only holder and frozen holder both repair without throwing (marker survives, unlisten works)', async () => {
    const eventHolderOf = () => (window as unknown as {
      __TAURI_EVENT_PLUGIN_INTERNALS__: Record<string, unknown>;
    }).__TAURI_EVENT_PLUGIN_INTERNALS__;
    const exerciseUnlisten = async (label: string) => {
      let delivered = 0;
      const un = await listen(`round46-event-${label}`, () => { delivered += 1; });
      try {
        await emit(`round46-event-${label}`, {});
        expect(delivered, label).toBe(1);
        expect(() => un(), label).not.toThrow();
        await emit(`round46-event-${label}`, {});
        expect(delivered, label).toBe(1);
      } finally {
        try { un(); } catch { /* already unlistened */ }
      }
    };
    // Leg A — window-level getter-only __TAURI_EVENT_PLUGIN_INTERNALS__
    // (configurable accessor whose getter throws): the repair reads the
    // holder under guard (undefined), then defineProperty-swaps the
    // window field wholesale. Cheap repair class: marker survives.
    {
      installBrowserPreviewMocksIfNeeded();
      await invoke('settings_update', { settings: { fpsCap: 120 } });
      expect((await invoke<{ fpsCap: unknown }>('settings_get')).fpsCap).toBe(120);
      Object.defineProperty(window, '__TAURI_EVENT_PLUGIN_INTERNALS__', {
        configurable: true, enumerable: true,
        get() { throw new Error('event internals window getter exploded46'); },
      });
      expect(() => installBrowserPreviewMocksIfNeeded()).not.toThrow();
      expect((await invoke<{ fpsCap: unknown }>('settings_get')).fpsCap).toBe(120); // marker survives: no reinstall
      expect(typeof eventHolderOf().unregisterListener).toBe('function');
      await exerciseUnlisten('getter');
    }
    // Leg B — FROZEN holder (unregisterListener deleted, then frozen):
    // assignment and property redefinition on the holder both refuse;
    // the repair wholesale-replaces the window holder instead. Marker
    // still survives (no backend reinstall).
    {
      installBrowserPreviewMocksIfNeeded();
      await invoke('settings_update', { settings: { fpsCap: 120 } });
      const holder = eventHolderOf();
      delete holder.unregisterListener;
      Object.freeze(holder);
      expect(typeof holder.unregisterListener).not.toBe('function');
      expect(() => installBrowserPreviewMocksIfNeeded()).not.toThrow();
      expect((await invoke<{ fpsCap: unknown }>('settings_get')).fpsCap).toBe(120);
      expect(typeof eventHolderOf().unregisterListener).toBe('function');
      expect(eventHolderOf()).not.toBe(holder); // wholesale-replaced holder
      await exerciseUnlisten('frozen');
    }
    // Leg C — getter-only unregisterListener FIELD on a live holder
    // (configurable accessor, throwing get): assignment refuses, the
    // defineProperty fallback on the holder swaps the field. Marker
    // survives.
    {
      installBrowserPreviewMocksIfNeeded();
      await invoke('settings_update', { settings: { fpsCap: 120 } });
      Object.defineProperty(eventHolderOf(), 'unregisterListener', {
        configurable: true, enumerable: true,
        get() { throw new Error('unregisterListener getter exploded46'); },
      });
      expect(() => installBrowserPreviewMocksIfNeeded()).not.toThrow();
      expect((await invoke<{ fpsCap: unknown }>('settings_get')).fpsCap).toBe(120);
      expect(typeof eventHolderOf().unregisterListener).toBe('function');
      await exerciseUnlisten('getteronly');
    }
  });

  it('round-46 #98: metadata/convert getter-only repair + ESCALATION legs — configurable getter-only fields repair cheaply (marker survives); non-configurable getter-only fields escalate to a fresh reinstall (seed restored)', async () => {
    const internalsOf = () => (window as unknown as {
      __TAURI_INTERNALS__: Record<string, unknown> & {
        metadata?: { currentWindow?: { label?: unknown }; currentWebview?: { label?: unknown; windowLabel?: unknown } };
      };
    }).__TAURI_INTERNALS__;
    // Leg A — metadata getter-only (CONFIGURABLE, returns mismatched
    // labels): mockWindows' assignment cannot land, the defineProperty
    // fallback on the live holder swaps complete metadata. Marker survives.
    {
      installBrowserPreviewMocksIfNeeded();
      await invoke('settings_update', { settings: { fpsCap: 120 } });
      Object.defineProperty(internalsOf(), 'metadata', {
        configurable: true, enumerable: true,
        get() { return { currentWindow: { label: 'main' }, currentWebview: { label: 'tray-popover', windowLabel: 'tray-popover' } }; },
      });
      expect(() => installBrowserPreviewMocksIfNeeded()).not.toThrow();
      expect((await invoke<{ fpsCap: unknown }>('settings_get')).fpsCap).toBe(120);
      expect(getCurrentWindow().label).toBe('main');
      expect(getCurrentWebview().label).toBe('main');
      expect(internalsOf().metadata?.currentWebview?.windowLabel).toBe('main');
    }
    // Leg B — metadata getter-only NON-configurable (mismatched labels):
    // neither assignment nor redefinition can land → ESCALATE to the
    // wholesale reinstall: fresh seed, usable metadata.
    {
      installBrowserPreviewMocksIfNeeded();
      await invoke('settings_update', { settings: { fpsCap: 120 } });
      Object.defineProperty(internalsOf(), 'metadata', {
        configurable: false, enumerable: true,
        get() { return { currentWindow: { label: 'main' }, currentWebview: { label: 'tray-popover', windowLabel: 'tray-popover' } }; },
      });
      expect(() => installBrowserPreviewMocksIfNeeded()).not.toThrow();
      expect((await invoke<{ fpsCap: unknown }>('settings_get')).fpsCap).toBe(60); // fresh singleton: escalated
      expect(getCurrentWindow().label).toBe('main');
      expect(getCurrentWebview().label).toBe('main');
    }
    // Leg C — convertFileSrc getter-only CONFIGURABLE returning the
    // inert identity: assignment in mockConvertFileSrc cannot land,
    // the defineProperty fallback installs the macos conversion.
    // Marker survives, conversion works.
    {
      installBrowserPreviewMocksIfNeeded();
      await invoke('settings_update', { settings: { fpsCap: 120 } });
      Object.defineProperty(internalsOf(), 'convertFileSrc', {
        configurable: true, enumerable: true,
        get() { return (p: string) => p; },
      });
      expect(() => installBrowserPreviewMocksIfNeeded()).not.toThrow();
      expect((await invoke<{ fpsCap: unknown }>('settings_get')).fpsCap).toBe(120);
      expect(toAssetUrl('/mock-probe.jpg')).toContain(encodeURIComponent('/mock-probe.jpg'));
      expect(toAssetUrl('/mock-probe.jpg')).not.toBe('/mock-probe.jpg');
    }
    // Leg D — convertFileSrc getter-only NON-configurable (identity):
    // behavioral verify still fails after both repair attempts →
    // ESCALATE to reinstall (fresh seed, working conversion).
    {
      installBrowserPreviewMocksIfNeeded();
      await invoke('settings_update', { settings: { fpsCap: 120 } });
      Object.defineProperty(internalsOf(), 'convertFileSrc', {
        configurable: false, enumerable: true,
        get() { return (p: string) => p; },
      });
      expect(() => installBrowserPreviewMocksIfNeeded()).not.toThrow();
      expect((await invoke<{ fpsCap: unknown }>('settings_get')).fpsCap).toBe(60);
      expect(toAssetUrl('/mock-probe.jpg')).not.toBe('/mock-probe.jpg');
      expect(toAssetUrl('/mock-probe.jpg')).toContain(encodeURIComponent('/mock-probe.jpg'));
    }
  });

  it('round-46 #98: MISMATCHED label fields repair legs — all-present-but-disagreeing metadata labels (window vs webview vs windowLabel) repair to the current label with the marker surviving', async () => {
    const metadataOf = () => (window as unknown as {
      __TAURI_INTERNALS__: { metadata: Record<string, { label?: unknown; windowLabel?: unknown } | undefined> };
    }).__TAURI_INTERNALS__.metadata as Record<string, { label?: unknown; windowLabel?: unknown } | undefined>;
    const mismatches: Array<{ label: string; breakIt: (md: Record<string, { label?: unknown; windowLabel?: unknown } | undefined>) => void }> = [
      { label: 'webview label disagrees', breakIt: (md) => { (md.currentWebview as { label: string }).label = 'tray-popover'; } },
      { label: 'windowLabel disagrees', breakIt: (md) => { (md.currentWebview as { windowLabel: string }).windowLabel = 'tray-popover'; } },
      { label: 'window label disagrees', breakIt: (md) => { (md.currentWindow as { label: string }).label = 'tray-popover'; } },
    ];
    for (const { label, breakIt } of mismatches) {
      installBrowserPreviewMocksIfNeeded();
      await invoke('settings_update', { settings: { fpsCap: 120 } });
      expect((await invoke<{ fpsCap: unknown }>('settings_get')).fpsCap, label).toBe(120);
      breakIt(metadataOf());
      expect(() => installBrowserPreviewMocksIfNeeded(), label).not.toThrow();
      // Repair (mockWindows class), not reinstall: marker survives and
      // ALL THREE label fields agree on the current label again.
      expect((await invoke<{ fpsCap: unknown }>('settings_get')).fpsCap, `${label}: marker survives`).toBe(120);
      expect(getCurrentWindow().label, label).toBe('main');
      expect(getCurrentWebview().label, label).toBe('main');
      expect(metadataOf().currentWindow?.label, label).toBe('main');
      expect(metadataOf().currentWebview?.label, label).toBe('main');
      expect(metadataOf().currentWebview?.windowLabel, label).toBe('main');
    }
  });

  it('round-46 #98: unregisterCallback ACTUAL-unregister probe leg — inert/throwing unregisterCallback reads as missing (fresh reinstall, seed restored, delivery works)', async () => {
    const internalsOf = () => (window as unknown as {
      __TAURI_INTERNALS__: Record<string, unknown>;
    }).__TAURI_INTERNALS__;
    const legs: Array<{ label: string; breakIt: (i: Record<string, unknown>) => void }> = [
      // typeof 'function' passes, but the probe id is never removed:
      // the behavioral probe (register → size+1 → unregister → size
      // back) must read this as missing. A typeof-only probe would keep
      // the dead registry live and leak every probe/listen id.
      { label: 'inert unregisterCallback', breakIt: (i) => { i.unregisterCallback = () => undefined; } },
      { label: 'throwing unregisterCallback', breakIt: (i) => { i.unregisterCallback = () => { throw new Error('unregisterCallback exploded46'); }; } },
    ];
    let legIndex = 0;
    for (const { label, breakIt } of legs) {
      legIndex += 1;
      const eventName = `round46-unregisterCallback-${legIndex}`;
      installBrowserPreviewMocksIfNeeded();
      await invoke('settings_update', { settings: { fpsCap: 120 } });
      expect((await invoke<{ fpsCap: unknown }>('settings_get')).fpsCap, label).toBe(120);
      breakIt(internalsOf());
      expect(() => installBrowserPreviewMocksIfNeeded(), label).not.toThrow();
      // Fresh reinstall: marker gone, registry usable, delivery works.
      expect((await invoke<{ fpsCap: unknown }>('settings_get')).fpsCap, `${label}: fresh seed`).toBe(60);
      let delivered = 0;
      const un = await listen(eventName, () => { delivered += 1; });
      try {
        await emit(eventName, {});
        expect(delivered, label).toBe(1);
        expect(() => un(), label).not.toThrow();
      } finally {
        try { un(); } catch { /* already unlistened */ }
      }
    }
  });

  it('round-46 #98: unregisterListener INERT repair leg — noop/throwing unregisterListener (typeof passes, behavior dead) is repaired WITHOUT a backend reset (marker survives, unlisten works)', async () => {
    const eventHolderOf = () => (window as unknown as {
      __TAURI_EVENT_PLUGIN_INTERNALS__: Record<string, unknown>;
    }).__TAURI_EVENT_PLUGIN_INTERNALS__;
    const legs: Array<{ label: string; breakIt: (h: Record<string, unknown>) => void }> = [
      { label: 'noop unregisterListener', breakIt: (h) => { h.unregisterListener = () => undefined; } },
      { label: 'throwing unregisterListener', breakIt: (h) => { h.unregisterListener = () => { throw new Error('unregisterListener exploded46'); }; } },
    ];
    let legIndex = 0;
    for (const { label, breakIt } of legs) {
      legIndex += 1;
      const eventName = `round46-unregisterListener-${legIndex}`;
      installBrowserPreviewMocksIfNeeded();
      await invoke('settings_update', { settings: { fpsCap: 120 } });
      expect((await invoke<{ fpsCap: unknown }>('settings_get')).fpsCap, label).toBe(120);
      breakIt(eventHolderOf());
      expect(() => installBrowserPreviewMocksIfNeeded(), label).not.toThrow();
      // Cheap repair class (like the deleted-field leg): marker
      // survives, and unlisten actually unregisters again.
      expect((await invoke<{ fpsCap: unknown }>('settings_get')).fpsCap, `${label}: marker survives`).toBe(120);
      let delivered = 0;
      const un = await listen(eventName, () => { delivered += 1; });
      try {
        await emit(eventName, {});
        expect(delivered, label).toBe(1);
        expect(() => un(), label).not.toThrow();
        await emit(eventName, {});
        expect(delivered, label).toBe(1);
      } finally {
        try { un(); } catch { /* already unlistened */ }
      }
    }
  });

  it('round-47 #98: EVENT holder PER-READ-FRESH getter — repair must re-read the WINDOW holder (identity stable + unregisterListener present on EVERY read), marker survives, unlisten works', async () => {
    const eventHolderOf = () => (window as unknown as {
      __TAURI_EVENT_PLUGIN_INTERNALS__: Record<string, unknown>;
    }).__TAURI_EVENT_PLUGIN_INTERNALS__;
    installBrowserPreviewMocksIfNeeded();
    await invoke('settings_update', { settings: { fpsCap: 120 } });
    expect((await invoke<{ fpsCap: unknown }>('settings_get')).fpsCap).toBe(120);
    // Hostile window accessor returning a FRESH {} per read: assigning
    // unregisterListener onto ONE captured fresh holder "repairs" that
    // throwaway object — the next read is a new object without the field.
    // Correct repair verifies by RE-READING the window holder and falls
    // back to the wholesale defineProperty swap, so every later read
    // returns the SAME repaired holder.
    Object.defineProperty(window, '__TAURI_EVENT_PLUGIN_INTERNALS__', {
      configurable: true, enumerable: true,
      get() { return {}; },
    });
    const freshA = eventHolderOf();
    const freshB = eventHolderOf();
    expect(freshA).not.toBe(freshB); // precondition: per-read-fresh really holds
    expect(typeof freshA.unregisterListener).not.toBe('function');
    expect(() => installBrowserPreviewMocksIfNeeded()).not.toThrow();
    // Cheap repair class (no backend reset): the seeded marker survives.
    expect((await invoke<{ fpsCap: unknown }>('settings_get')).fpsCap).toBe(120);
    const repairedA = eventHolderOf();
    const repairedB = eventHolderOf();
    expect(repairedA).toBe(repairedB); // identity stable across reads
    expect(typeof repairedA.unregisterListener).toBe('function');
    expect(typeof repairedB.unregisterListener).toBe('function');
    let delivered = 0;
    const un = await listen('round47-event-fresh', () => { delivered += 1; });
    try {
      await emit('round47-event-fresh', {});
      expect(delivered).toBe(1);
      expect(() => un()).not.toThrow();
      await emit('round47-event-fresh', {});
      expect(delivered).toBe(1);
    } finally {
      try { un(); } catch { /* already unlistened */ }
    }
  });

  it('round-46 #98: noop/throwing invoke + inert convertFileSrc probe legs — a sync-noop or sync-throwing invoke and an identity/throwing convertFileSrc are read as missing by the BEHAVIORAL probes (invoke forces fresh reinstall; convert repairs cheaply)', async () => {
    const internalsOf = () => (window as unknown as {
      __TAURI_INTERNALS__: Record<string, unknown>;
    }).__TAURI_INTERNALS__;
    // Invoke legs: the behavioral probe requires a THENABLE result.
    const invokeBreakages: Array<{ label: string; breakIt: (i: Record<string, unknown>) => void }> = [
      { label: 'sync noop invoke', breakIt: (i) => { i.invoke = () => undefined; } },
      { label: 'sync throwing invoke', breakIt: (i) => { i.invoke = () => { throw new Error('invoke exploded46'); }; } },
      { label: 'invoke returns non-thenable object', breakIt: (i) => { i.invoke = () => ({}); } },
    ];
    for (const { label, breakIt } of invokeBreakages) {
      installBrowserPreviewMocksIfNeeded();
      await invoke('settings_update', { settings: { fpsCap: 120 } });
      expect((await invoke<{ fpsCap: unknown }>('settings_get')).fpsCap, label).toBe(120);
      breakIt(internalsOf());
      expect(() => installBrowserPreviewMocksIfNeeded(), label).not.toThrow();
      // Dead invoke = missing invoke: full reinstall, fresh seed.
      expect((await invoke<{ fpsCap: unknown }>('settings_get')).fpsCap, `${label}: fresh seed`).toBe(60);
    }
    // Convert legs: behavioral probe requires the encoded conversion.
    const convertBreakages: Array<{ label: string; breakIt: (i: Record<string, unknown>) => void }> = [
      { label: 'identity convertFileSrc', breakIt: (i) => { i.convertFileSrc = (p: string) => p; } },
      { label: 'throwing convertFileSrc', breakIt: (i) => { i.convertFileSrc = () => { throw new Error('convert exploded46'); }; } },
      { label: 'constant convertFileSrc', breakIt: (i) => { i.convertFileSrc = () => 'bogus'; } },
    ];
    for (const { label, breakIt } of convertBreakages) {
      installBrowserPreviewMocksIfNeeded();
      await invoke('settings_update', { settings: { fpsCap: 120 } });
      expect((await invoke<{ fpsCap: unknown }>('settings_get')).fpsCap, label).toBe(120);
      breakIt(internalsOf());
      expect(() => installBrowserPreviewMocksIfNeeded(), label).not.toThrow();
      // Convert-only breakage with live invoke+callbacks: cheap repair,
      // marker survives, conversion behavioral again.
      expect((await invoke<{ fpsCap: unknown }>('settings_get')).fpsCap, `${label}: marker survives`).toBe(120);
      expect(toAssetUrl('/mock-probe.jpg'), label).not.toBe('/mock-probe.jpg');
      expect(toAssetUrl('/mock-probe.jpg'), label).toContain(encodeURIComponent('/mock-probe.jpg'));
    }
  });

  it('round-48 #98: DATA-DROPPING runCallback probe — a runCallback that DELIVERS but corrupts the payload is read as missing (fresh reinstall, delivery works)', async () => {
    const internalsOf = () => (window as unknown as {
      __TAURI_INTERNALS__: Record<string, unknown>;
    }).__TAURI_INTERNALS__;
    installBrowserPreviewMocksIfNeeded();
    await invoke('settings_update', { settings: { fpsCap: 120 } });
    expect((await invoke<{ fpsCap: unknown }>('settings_get')).fpsCap).toBe(120);
    // The callback probe registers a sentinel and requires
    // runCallback to deliver THAT EXACT value: a field that invokes
    // the callback with wrong/no data passes a ran-only check but
    // fails data-delivery — events would silently lose payloads.
    const internals = internalsOf();
    internals.runCallback = (id: unknown) => {
      const cb = (internals.callbacks as Map<unknown, (d: unknown) => void>).get(id);
      cb?.('wrong-data-48');
    };
    expect(() => installBrowserPreviewMocksIfNeeded()).not.toThrow();
    // Dead callback pair = missing: full reinstall, fresh seed.
    expect((await invoke<{ fpsCap: unknown }>('settings_get')).fpsCap).toBe(60);
    let delivered: unknown = null;
    const un = await listen('round48-data-drop', (e: { payload: unknown }) => { delivered = e.payload; });
    try {
      await emit('round48-data-drop', { probe: 'payload-48' });
      expect(delivered).toEqual({ probe: 'payload-48' });
    } finally {
      un();
    }
  });

  it('round-48 #98: ASYNC-REJECTING invoke probe — a thenable invoke that rejects forces reinstall on probe settle (promise resolves, dead invoke never re-probed)', async () => {
    const internalsOf = () => (window as unknown as {
      __TAURI_INTERNALS__: Record<string, unknown>;
    }).__TAURI_INTERNALS__;
    installBrowserPreviewMocksIfNeeded();
    await invoke('settings_update', { settings: { fpsCap: 120 } });
    expect((await invoke<{ fpsCap: unknown }>('settings_get')).fpsCap).toBe(120);
    let deadCalls = 0;
    const deadInvoke = async (): Promise<never> => {
      deadCalls += 1;
      throw new Error('async invoke dead48');
    };
    internalsOf().invoke = deadInvoke;
    // The sync install trusts the thenable provisionally; the
    // returned promise settles the probe: the rejection marks the
    // invoke dead and reinstalls BEFORE the promise resolves (and
    // the promise itself never rejects).
    await expect(installBrowserPreviewMocksIfNeeded()).resolves.toBeUndefined();
    expect((await invoke<{ fpsCap: unknown }>('settings_get')).fpsCap).toBe(60);
    const deadCallsAfterProbe = deadCalls;
    expect(deadCallsAfterProbe).toBeGreaterThanOrEqual(1);
    // A later installer call must not re-probe the dead function.
    await installBrowserPreviewMocksIfNeeded();
    expect(deadCalls).toBe(deadCallsAfterProbe);
    expect((await invoke<{ fpsCap: unknown }>('settings_get')).fpsCap).toBe(60);
  });

  it('round-49 #98: RESOLVED-UNDEFINED invoke probe — a thenable resolving undefined/empty/non-string is a DEAD invoke exactly like a rejection (reinstall before the install promise resolves, dead fn never re-probed)', async () => {
    const internalsOf = () => (window as unknown as {
      __TAURI_INTERNALS__: Record<string, unknown>;
    }).__TAURI_INTERNALS__;
    for (const deadValue of [undefined, '', 42, null] as const) {
      installBrowserPreviewMocksIfNeeded();
      await invoke('settings_update', { settings: { fpsCap: 120 } });
      expect((await invoke<{ fpsCap: unknown }>('settings_get')).fpsCap, String(deadValue)).toBe(120);
      let deadCalls = 0;
      const deadInvoke = async (): Promise<unknown> => {
        deadCalls += 1;
        return deadValue;
      };
      internalsOf().invoke = deadInvoke;
      // The version command resolves a non-empty string on every
      // live provider: undefined/empty/non-string resolutions can
      // only come from a dead invoke, so the probe must fail and
      // reinstall BEFORE the returned promise resolves.
      await expect(installBrowserPreviewMocksIfNeeded(), String(deadValue)).resolves.toBeUndefined();
      expect((await invoke<{ fpsCap: unknown }>('settings_get')).fpsCap, String(deadValue)).toBe(60);
      const deadCallsAfterProbe = deadCalls;
      expect(deadCallsAfterProbe, String(deadValue)).toBeGreaterThanOrEqual(1);
      await installBrowserPreviewMocksIfNeeded();
      expect(deadCalls, String(deadValue)).toBe(deadCallsAfterProbe);
    }
  });

  it('round-49 #98: TIMEOUT invoke probe — a never-settling probe invoke is declared dead at the probe timeout and reinstalls (install promise resolves, dead fn never re-probed)', async () => {
    const internalsOf = () => (window as unknown as {
      __TAURI_INTERNALS__: Record<string, unknown>;
    }).__TAURI_INTERNALS__;
    installBrowserPreviewMocksIfNeeded();
    await invoke('settings_update', { settings: { fpsCap: 120 } });
    expect((await invoke<{ fpsCap: unknown }>('settings_get')).fpsCap).toBe(120);
    let deadCalls = 0;
    const neverSettlingInvoke = (): Promise<never> => {
      deadCalls += 1;
      return new Promise<never>(() => {});
    };
    internalsOf().invoke = neverSettlingInvoke;
    vi.useFakeTimers();
    try {
      const installing = installBrowserPreviewMocksIfNeeded();
      let settled = false;
      void installing.then(() => { settled = true; });
      // 1ms short of the 500ms probe timeout: still pending (the
      // provisional keep-alive must not reinstall early).
      await vi.advanceTimersByTimeAsync(499);
      expect(settled).toBe(false);
      // Past the timeout the probe fails: dead-marked + reinstall,
      // and the install promise RESOLVES (never hangs on the dead fn).
      await vi.advanceTimersByTimeAsync(1);
      await expect(installing).resolves.toBeUndefined();
      expect(settled).toBe(true);
    } finally {
      vi.useRealTimers();
    }
    expect((await invoke<{ fpsCap: unknown }>('settings_get')).fpsCap).toBe(60);
    expect(deadCalls).toBe(1);
    await installBrowserPreviewMocksIfNeeded();
    expect(deadCalls).toBe(1); // never re-probed after the timeout death
    expect((await invoke<{ fpsCap: unknown }>('settings_get')).fpsCap).toBe(60);
  });

  it('round-49 #98: resetBrowserPreviewMocks AWAITABLE — returns the installer promise (awaiting it lands the fresh singleton + probe verdict, seed restored)', async () => {
    installBrowserPreviewMocksIfNeeded();
    await invoke('settings_update', { settings: { fpsCap: 120 } });
    expect((await invoke<{ fpsCap: unknown }>('settings_get')).fpsCap).toBe(120);
    const resetting = resetBrowserPreviewMocks();
    expect(resetting).toBeInstanceOf(Promise);
    await expect(resetting).resolves.toBeUndefined();
    // After the awaited reset the fresh singleton is fully live:
    // seed state, main label, usable invoke + callback fields.
    expect((await invoke<{ fpsCap: unknown }>('settings_get')).fpsCap).toBe(60);
    expect(getCurrentWindow().label).toBe('main');
    const internals = (window as unknown as { __TAURI_INTERNALS__: Record<string, unknown> }).__TAURI_INTERNALS__;
    expect(typeof internals.invoke).toBe('function');
    expect(typeof internals.runCallback).toBe('function');
  });

  it('round-48 #98 LAST LEG: NON-CONFIGURABLE window internals fields — wholesale replace refuses, per-field repair lands a usable install on the EXISTING holders (no throw escapes)', async () => {
    // LAST in file: the window fields defined here stay
    // non-configurable for the rest of this file's jsdom realm.
    installBrowserPreviewMocksIfNeeded();
    await invoke('settings_update', { settings: { fpsCap: 120 } });
    expect((await invoke<{ fpsCap: unknown }>('settings_get')).fpsCap).toBe(120);
    const internalsHolder: Record<string, unknown> = {};
    const eventHolder: Record<string, unknown> = {};
    Object.defineProperty(window, '__TAURI_INTERNALS__', {
      value: internalsHolder, writable: false, configurable: false, enumerable: true,
    });
    Object.defineProperty(window, '__TAURI_EVENT_PLUGIN_INTERNALS__', {
      value: eventHolder, writable: false, configurable: false, enumerable: true,
    });
    expect(() => installBrowserPreviewMocksIfNeeded()).not.toThrow();
    // The holders are the SAME objects (wholesale replace refused);
    // every field that can land was repaired directly onto them.
    expect((window as unknown as { __TAURI_INTERNALS__: unknown }).__TAURI_INTERNALS__).toBe(internalsHolder);
    expect((window as unknown as { __TAURI_EVENT_PLUGIN_INTERNALS__: unknown }).__TAURI_EVENT_PLUGIN_INTERNALS__).toBe(eventHolder);
    expect(typeof internalsHolder.invoke).toBe('function');
    expect(typeof internalsHolder.runCallback).toBe('function');
    expect(typeof eventHolder.unregisterListener).toBe('function');
    // Fresh backend on the repaired invoke; conversion repaired too.
    expect((await invoke<{ fpsCap: unknown }>('settings_get')).fpsCap).toBe(60);
    expect(toAssetUrl('/mock-probe.jpg')).toContain(encodeURIComponent('/mock-probe.jpg'));
    expect(getCurrentWindow().label).toBe('main');
    let delivered = 0;
    const un = await listen('round48-nc-window', () => { delivered += 1; });
    try {
      await emit('round48-nc-window', {});
      expect(delivered).toBe(1);
      expect(() => un()).not.toThrow();
      await emit('round48-nc-window', {});
      expect(delivered).toBe(1);
    } finally {
      try { un(); } catch { /* already unlistened */ }
    }
  });
});
