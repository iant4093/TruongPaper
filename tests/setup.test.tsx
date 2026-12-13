// @vitest-environment jsdom
// tests/setup.test.tsx — pins the actual vitest jsdom globals for storage
// (see tests/setup.ts: the old re-exposure shim was dead code because
// vitest already populates both from the jsdom window).
import { afterEach, describe, expect, it } from 'vitest';
import { clearMocks } from '@tauri-apps/api/mocks';
import { invoke } from '@tauri-apps/api/core';
import { getCurrentWindow } from '@tauri-apps/api/window';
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
