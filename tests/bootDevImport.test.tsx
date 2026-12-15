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

  it('round-54 #95: main boot ASYNC-SETTLE ordering — the shell does NOT mount while the DEV installer promise is still pending (boot awaits the settle first); resolving it mounts, and the rejecting twin mounts too (settle either way gates the render)', async () => {
    // Re-register the spy mock (the round-51 legs' doUnmock above unregisters
    // the file-level vi.mock factory for later imports in this file).
    vi.doMock('../src/dev/mockTauri', () => ({
      installBrowserPreviewMocksIfNeeded: (label?: string) => installSpy(label),
      createMockBackend: () => { throw new Error('createMockBackend must not be reached by boot'); },
      buildDemoQrMatrix: () => [],
    }));
    // Resolve twin.
    document.body.innerHTML = '<div id="root"></div>';
    vi.resetModules();
    installSpy.mockClear();
    let releaseInstall!: () => void;
    const installGate = new Promise<void>((resolve) => { releaseInstall = resolve; });
    installSpy.mockImplementationOnce(() => installGate as never);
    await import('../src/main');
    await vi.waitFor(() => expect(installSpy).toHaveBeenCalledTimes(1));
    await new Promise((r) => { setTimeout(r, 20); });
    expect(document.querySelector('.studio-shell')).toBeNull(); // render waits for the installer settle
    releaseInstall();
    await vi.waitFor(() => expect(document.querySelector('.studio-shell')).toBeTruthy());
    // Reject twin (fresh boot): a rejecting installer settle also unblocks.
    document.body.innerHTML = '<div id="root"></div>';
    vi.resetModules();
    installSpy.mockClear();
    let rejectInstall!: (e: unknown) => void;
    const rejectGate = new Promise<void>((_resolve, reject) => { rejectInstall = reject; });
    installSpy.mockImplementationOnce(() => rejectGate as never);
    await import('../src/main');
    await vi.waitFor(() => expect(installSpy).toHaveBeenCalledTimes(1));
    await new Promise((r) => { setTimeout(r, 20); });
    expect(document.querySelector('.studio-shell')).toBeNull();
    rejectInstall(new Error('installer rejected54'));
    await vi.waitFor(() => expect(document.querySelector('.studio-shell')).toBeTruthy());
    expect(document.body.textContent).not.toContain('TruongPaper could not start');
  });

  it('round-54 #95: tray boot ASYNC-SETTLE ordering — the popover does NOT mount while the DEV installer (tray-popover label) is pending; resolving mounts, rejecting mounts too', async () => {
    // Re-register the spy mock (see the main twin above).
    vi.doMock('../src/dev/mockTauri', () => ({
      installBrowserPreviewMocksIfNeeded: (label?: string) => installSpy(label),
      createMockBackend: () => { throw new Error('createMockBackend must not be reached by boot'); },
      buildDemoQrMatrix: () => [],
    }));
    document.body.innerHTML = '<div id="tray-root"></div>';
    vi.resetModules();
    installSpy.mockClear();
    let releaseInstall!: () => void;
    const installGate = new Promise<void>((resolve) => { releaseInstall = resolve; });
    installSpy.mockImplementationOnce(() => installGate as never);
    await import('../src/tray/tray-main');
    await vi.waitFor(() => expect(installSpy).toHaveBeenCalledWith('tray-popover'));
    await new Promise((r) => { setTimeout(r, 20); });
    expect(document.querySelector('.tray-shell')).toBeNull(); // render waits for the settle
    releaseInstall();
    await vi.waitFor(() => expect(document.querySelector('.tray-shell')).toBeTruthy());
    // Reject twin.
    document.body.innerHTML = '<div id="tray-root"></div>';
    vi.resetModules();
    installSpy.mockClear();
    let rejectInstall!: (e: unknown) => void;
    const rejectGate = new Promise<void>((_resolve, reject) => { rejectInstall = reject; });
    installSpy.mockImplementationOnce(() => rejectGate as never);
    await import('../src/tray/tray-main');
    await vi.waitFor(() => expect(installSpy).toHaveBeenCalledWith('tray-popover'));
    await new Promise((r) => { setTimeout(r, 20); });
    expect(document.querySelector('.tray-shell')).toBeNull();
    rejectInstall(new Error('tray installer rejected54'));
    await vi.waitFor(() => expect(document.querySelector('.tray-shell')).toBeTruthy());
    expect(document.body.textContent).not.toContain('tray could not start');
  });

  it('round-55 #95: main boot ROOT-REMOVED-while-pending ordering — removing #root during the gated installer settle paints NO error UI and mounts nothing while pending; after the settle, boot fails at the missing root and the last-resort error paints into <body> (never a white screen, never a shell)', async () => {
    vi.doMock('../src/dev/mockTauri', () => ({
      installBrowserPreviewMocksIfNeeded: (label?: string) => installSpy(label),
      createMockBackend: () => { throw new Error('createMockBackend must not be reached by boot'); },
      buildDemoQrMatrix: () => [],
    }));
    document.body.innerHTML = '<div id="root"></div>';
    vi.resetModules();
    installSpy.mockClear();
    let releaseInstall!: () => void;
    const installGate = new Promise<void>((resolve) => { releaseInstall = resolve; });
    installSpy.mockImplementationOnce(() => installGate as never);
    await import('../src/main');
    await vi.waitFor(() => expect(installSpy).toHaveBeenCalledTimes(1));
    document.getElementById('root')?.remove();
    await new Promise((r) => { setTimeout(r, 20); });
    // While pending: no mount attempt, no error paint — the settle gates both.
    expect(document.querySelector('.studio-shell')).toBeNull();
    expect(document.body.textContent).not.toContain('could not start');
    releaseInstall();
    await vi.waitFor(() => expect(document.body.textContent).toContain('TruongPaper could not start'));
    expect(document.querySelector('.studio-shell')).toBeNull();
    expect(document.body.textContent).toContain('The app root element is missing.');
  });

  it('round-55 #95: tray boot ROOT-REMOVED-while-pending ordering — the popover mounts nothing and paints no error while the installer is pending; after the settle the missing tray-root fails closed into the tray boot-error UI', async () => {
    vi.doMock('../src/dev/mockTauri', () => ({
      installBrowserPreviewMocksIfNeeded: (label?: string) => installSpy(label),
      createMockBackend: () => { throw new Error('createMockBackend must not be reached by boot'); },
      buildDemoQrMatrix: () => [],
    }));
    document.body.innerHTML = '<div id="tray-root"></div>';
    vi.resetModules();
    installSpy.mockClear();
    let releaseInstall!: () => void;
    const installGate = new Promise<void>((resolve) => { releaseInstall = resolve; });
    installSpy.mockImplementationOnce(() => installGate as never);
    await import('../src/tray/tray-main');
    await vi.waitFor(() => expect(installSpy).toHaveBeenCalledWith('tray-popover'));
    document.getElementById('tray-root')?.remove();
    await new Promise((r) => { setTimeout(r, 20); });
    expect(document.querySelector('.tray-shell')).toBeNull();
    expect(document.body.textContent).not.toContain('could not start');
    releaseInstall();
    await vi.waitFor(() => expect(document.body.textContent).toContain('TruongPaper tray could not start'));
    expect(document.querySelector('.tray-shell')).toBeNull();
    expect(document.body.textContent).toContain('The tray root element is missing.');
  });

});
