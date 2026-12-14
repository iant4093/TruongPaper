// @vitest-environment jsdom
// tests/settingsPlatformImport.test.tsx — round-45 #92 settings
// platform FRESH-IMPORT leg. Twin of the round-44 render-time leg in
// views.test.tsx (which installs the throwing getter AFTER
// SettingsView is already imported, so only render-time reads
// re-fire): the module-level
// `const HOTKEY_SHIFT = /Win/.test(navigator.platform)` read must
// throw at IMPORT time on a fresh module registry. A mutant reading
// the platform lazily (render-only) would import cleanly here.
//
// This leg lives in its OWN mock-free file on purpose: with the
// browser-preview mocks installed (views.test.tsx's beforeAll), the
// vitest runner surfaces a module-evaluation throw as an unhandled
// error attributed to the test that no try/catch or rejection handler
// can intercept (verified empirically in scratch files). Without the
// installed mocks the same import settles through the rejection arm.
import { afterEach, expect, it, vi } from 'vitest';
import { App } from '../src/App';

afterEach(() => {
  delete (navigator as unknown as Record<string, unknown>).platform;
});

it('round-45 #92: fresh module import under a throwing navigator.platform REJECTS at the module-level HOTKEY_SHIFT read', async () => {
  expect(typeof App).toBe('function');
  Object.defineProperty(navigator, 'platform', {
    configurable: true,
    get() { throw new Error('platform getter exploded45'); },
  });
  vi.resetModules();
  const settled: string[] = [];
  await import('../src/components/views/SettingsView')
    .then(() => { settled.push('resolved'); }, (err: Error) => { settled.push(`rejected:${err?.message ?? String(err)}`); });
  delete (navigator as unknown as Record<string, unknown>).platform;
  expect(settled.join('|')).toContain('platform getter exploded45');
});

it('round-45 #92: healed platform — the fresh import resolves and exports the view', async () => {
  expect(typeof App).toBe('function');
  vi.resetModules();
  const fresh = await import('../src/components/views/SettingsView');
  expect(typeof fresh.SettingsView).toBe('function');
  expect(typeof fresh.GpuPicker).toBe('function');
});
