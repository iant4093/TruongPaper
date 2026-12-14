// @vitest-environment jsdom
// tests/bootDevImport.test.tsx — round-43 #98 boot leg: the DEV-only
// browser-preview import/install in src/main.tsx is guarded — a
// rejection (or synchronous throw) there must never abort boot when
// the app can mount against the (here doubled) IPC. Module-level:
// main.tsx is imported fresh per test after stubbing the dev module.
import { afterEach, describe, expect, it, vi } from 'vitest';

const installSpy = vi.fn((_label?: string): void => { throw new Error('DEV preview install exploded43'); });
vi.mock('../src/dev/mockTauri', () => ({
  installBrowserPreviewMocksIfNeeded: (label?: string) => installSpy(label),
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
// Tray boot leg: TrayApp drives the webview-window focus/hide APIs;
// stub them so the popover shell mounts against the doubled IPC.
vi.mock('@tauri-apps/api/webviewWindow', () => ({
  WebviewWindow: { getByLabel: vi.fn(async () => null) },
  getCurrentWebviewWindow: () => ({
    hide: vi.fn(async () => {}),
    onFocusChanged: vi.fn(async () => () => {}),
  }),
}));
vi.mock('@tauri-apps/plugin-shell', () => ({ open: vi.fn(async () => {}) }));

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

  it('round-44 #98: tray-main boot — a throwing DEV installer (label tray-popover) never aborts tray boot: import resolves, installer called with the tray label, popover shell mounts, no boot-error UI', async () => {
    document.body.innerHTML = '<div id="tray-root"></div>';
    vi.resetModules();
    installSpy.mockClear();
    await import('../src/tray/tray-main');
    await vi.waitFor(() => expect(installSpy).toHaveBeenCalledWith('tray-popover'));
    // The popover shell itself mounted (TrayApp header), proving boot
    // continued past the guarded DEV-install leg to the React render.
    await vi.waitFor(() => expect(document.querySelector('.tray-shell')).toBeTruthy());
    expect(document.body.textContent).toContain('TruongPaper');
    expect(document.body.textContent).not.toContain('tray could not start');
  });
  it('round-51 #95: main boot — the DEV module DYNAMIC IMPORT ITSELF rejects (chunk load failure, installer never runs): boot continues on the doubled IPC, shell mounts, no boot-error UI', async () => {
    document.body.innerHTML = '<div id="root"></div>';
    vi.resetModules();
    installSpy.mockClear();
    vi.doMock('../src/dev/mockTauri', () => { throw new Error('mockTauri chunk exploded51'); });
    try {
      await import('../src/main');
      await vi.waitFor(() => expect(document.querySelector('.studio-shell')).toBeTruthy());
      // The import rejected before any installer call.
      expect(installSpy).not.toHaveBeenCalled();
      expect(document.body.textContent).not.toContain('TruongPaper could not start');
      expect(document.querySelector('[role="alert"]')?.textContent ?? '').not.toContain('could not start');
    } finally {
      vi.doUnmock('../src/dev/mockTauri');
    }
  });

  it('round-51 #95: tray-main boot — the DEV module DYNAMIC IMPORT ITSELF rejects: tray boot continues, popover shell mounts, installer never called with any label, no boot-error UI', async () => {
    document.body.innerHTML = '<div id="tray-root"></div>';
    vi.resetModules();
    installSpy.mockClear();
    vi.doMock('../src/dev/mockTauri', () => { throw new Error('mockTauri chunk exploded51-tray'); });
    try {
      await import('../src/tray/tray-main');
      await vi.waitFor(() => expect(document.querySelector('.tray-shell')).toBeTruthy());
      expect(installSpy).not.toHaveBeenCalled();
      expect(document.body.textContent).toContain('TruongPaper');
      expect(document.body.textContent).not.toContain('tray could not start');
    } finally {
      vi.doUnmock('../src/dev/mockTauri');
    }
  });

});
