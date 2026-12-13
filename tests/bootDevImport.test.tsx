// @vitest-environment jsdom
// tests/bootDevImport.test.tsx — round-43 #98 boot leg: the DEV-only
// browser-preview import/install in src/main.tsx is guarded — a
// rejection (or synchronous throw) there must never abort boot when
// the app can mount against the (here doubled) IPC. Module-level:
// main.tsx is imported fresh per test after stubbing the dev module.
import { afterEach, describe, expect, it, vi } from 'vitest';

const installSpy = vi.fn((): void => { throw new Error('DEV preview install exploded43'); });
vi.mock('../src/dev/mockTauri', () => ({
  installBrowserPreviewMocksIfNeeded: () => installSpy(),
  createMockBackend: () => { throw new Error('createMockBackend must not be reached by boot'); },
  buildDemoQrMatrix: () => [],
}));

vi.mock('@tauri-apps/api/core', () => ({
  invoke: vi.fn(async () => null),
  convertFileSrc: (p: string) => p,
}));
vi.mock('@tauri-apps/api/event', () => ({
  listen: vi.fn(async () => () => {}),
  emit: vi.fn(async () => undefined),
}));

afterEach(() => {
  document.body.innerHTML = '';
  vi.resetModules();
});

describe('boot (src/main.tsx) DEV-import rejection', () => {
  it('round-43 #98: installBrowserPreviewMocksIfNeeded THROWS — boot catches it, mounts the shell, and never paints the boot-error UI', async () => {
    document.body.innerHTML = '<div id="root"></div>';
    vi.resetModules();
    // The module import itself must resolve (boot() is fire-and-forget
    // with its own catch; the DEV leg inside it is separately guarded).
    await import('../src/main');
    // boot() reaches the DEV import asynchronously (its first await).
    await vi.waitFor(() => expect(installSpy).toHaveBeenCalledTimes(1));
    await vi.waitFor(() => expect(document.querySelector('.studio-shell')).toBeTruthy());
    expect(document.body.textContent).not.toContain('TruongPaper could not start');
    expect(document.querySelector('[role="alert"]')?.textContent ?? '').not.toContain('could not start');
  });
});
