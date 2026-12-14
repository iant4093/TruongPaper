// @vitest-environment jsdom
// tests/appCaptionRouting.test.tsx — App-level window-variant routing per
// platform. App's routing constants (`nativeMacTitlebar` / `windowsCaption`)
// are evaluated ONCE at module import from navigator.platform, so this file
// never statically imports App: each test stubs the platform, resets the
// module registry, and dynamically imports a fresh App — the only way the
// per-OS routing can be pinned from the outside.
import { afterEach, beforeAll, describe, expect, it, vi } from 'vitest';
import { act, cleanup, render, screen } from '@testing-library/react';
import { installBrowserPreviewMocksIfNeeded } from '../src/dev/mockTauri';

const originalPlatform = navigator.platform;
const stubPlatform = (value: string) => {
  Object.defineProperty(navigator, 'platform', { value, configurable: true });
};

beforeAll(() => {
  vi.spyOn(HTMLCanvasElement.prototype, 'getContext').mockImplementation(
    () =>
      new Proxy({}, { get: (_t, prop) => (prop === 'createRadialGradient' ? () => ({ addColorStop() {} }) : () => {}) }) as never
  );
  installBrowserPreviewMocksIfNeeded();
});

afterEach(() => {
  cleanup();
  stubPlatform(originalPlatform);
});

/** Stub the OS, then import a FRESH App module evaluated under that stub. */
async function renderAppForPlatform(platform: string) {
  stubPlatform(platform);
  vi.resetModules();
  const { App } = await import('../src/App');
  let view: ReturnType<typeof render>;
  await act(async () => { view = render(<App />); });
  // Rendered far enough to route: the display picker in the titlebar.
  expect(await screen.findByRole('combobox', { name: 'Active display' })).toBeTruthy();
  return view!;
}

describe('App window-variant routing (per-platform module constants)', () => {
  it('Windows: windows-caption shell, caption buttons in the titlebar, no sidebar traffic lights', async () => {
    const view = await renderAppForPlatform('Win32');
    const shell = view.container.querySelector('.studio-shell')!;
    expect(shell.classList.contains('windows-caption')).toBe(true);
    expect(shell.classList.contains('native-titlebar')).toBe(false);
    // The Windows caption cluster lives in the workspace titlebar…
    const captionButtons = view.container.querySelector('.workspace-titlebar .caption-buttons');
    expect(captionButtons).toBeTruthy();
    expect(captionButtons!.querySelectorAll('button')).toHaveLength(3);
    // …and the sidebar titlebar (traffic-light home) is not rendered at all.
    expect(view.container.querySelector('.sidebar-titlebar')).toBeNull();
  });

  it('macOS: native-titlebar shell, neither custom variant rendered', async () => {
    const view = await renderAppForPlatform('MacIntel');
    const shell = view.container.querySelector('.studio-shell')!;
    expect(shell.classList.contains('native-titlebar')).toBe(true);
    expect(shell.classList.contains('windows-caption')).toBe(false);
    // No Windows caption cluster anywhere…
    expect(view.container.querySelector('.caption-buttons')).toBeNull();
    // …and the sidebar titlebar renders EMPTY (macOS draws its own native
    // traffic lights in the overlay titlebar; WindowControls is omitted).
    const sidebarTitlebar = view.container.querySelector('.sidebar-titlebar')!;
    expect(sidebarTitlebar).toBeTruthy();
    expect(sidebarTitlebar.querySelectorAll('button')).toHaveLength(0);
  });

  it('round-43 #96: navigator.platform getter THROWS at import — module evaluation degrades to neither-variant instead of aborting the import', async () => {
    Object.defineProperty(navigator, 'platform', {
      configurable: true,
      get() { throw new Error('platform getter exploded (round-43)'); },
    });
    vi.resetModules();
    let AppModule: typeof import('../src/App') | undefined;
    await expect(import('../src/App')).resolves.toBeDefined();
    AppModule = await import('../src/App');
    const { App } = AppModule;
    let view: ReturnType<typeof render>;
    await act(async () => { view = render(<App />); });
    expect(await screen.findByRole('combobox', { name: 'Active display' })).toBeTruthy();
    const shell = view!.container.querySelector('.studio-shell')!;
    expect(shell.classList.contains('windows-caption')).toBe(false);
    expect(shell.classList.contains('native-titlebar')).toBe(false);
    expect(view!.container.querySelector('.caption-buttons')).toBeNull();
    // Degraded-to-'' platform behaves like the Linux leg: traffic lights.
    const sidebarTitlebar = view!.container.querySelector('.sidebar-titlebar')!;
    expect(sidebarTitlebar.querySelectorAll('button')).toHaveLength(3);
  });

  it('round-46 #96: per-read-VARYING platform getter — App decides BOTH variants from its SINGLE module-eval read (read #1 = Win32 → windows-caption only, never paired with a later Mac read)', async () => {
    // Read accounting at import: App statically imports only the
    // Library view (Settings/Monitors/etc. are lazy), so App's own
    // moduleEvalPlatform() is the FIRST platform read of the import.
    // The getter returns Win32 ONLY on read #1 (App's single read) and
    // MacIntel on every later read. A re-reading App (separate reads for
    // the Mac verdict and the Windows verdict) would pair read #1's Win
    // with read #2's Mac → windowsCaption = !mac(false) && /Win/(Mac)
    // = false → NEITHER variant; the single-read prod decides both
    // from Win32 → windows-caption shell with caption buttons.
    let reads = 0;
    Object.defineProperty(navigator, 'platform', {
      configurable: true,
      get() { reads += 1; return reads === 1 ? 'Win32' : 'MacIntel'; },
    });
    vi.resetModules();
    const { App } = await import('../src/App');
    let view: ReturnType<typeof render>;
    await act(async () => { view = render(<App />); });
    expect(await screen.findByRole('combobox', { name: 'Active display' })).toBeTruthy();
    const shell = view!.container.querySelector('.studio-shell')!;
    expect(shell.classList.contains('windows-caption')).toBe(true);
    expect(shell.classList.contains('native-titlebar')).toBe(false);
    expect(view!.container.querySelector('.workspace-titlebar .caption-buttons')).toBeTruthy();
    expect(view!.container.querySelector('.sidebar-titlebar')).toBeNull();
    // Exactly ONE platform read happened in total (App's single
    // module-eval read): a second App read hidden behind a render-time
    // call site would show up here too.
    expect(reads).toBe(1);
  });

  it('round-47 #96: NON-STRING platform reads (42 / null / undefined / Win32-toString object / [Win32]) — typeof guard degrades to "" (neither variant, traffic lights); a String()-coercing mutant would wrongly route windows-caption', async () => {
    const hostileValues: unknown[] = [
      42,
      null,
      undefined,
      { toString: () => 'Win32' },
      ['Win32'],
      { platform: 'Win32' },
    ];
    for (const hostile of hostileValues) {
      Object.defineProperty(navigator, 'platform', { value: hostile, configurable: true });
      vi.resetModules();
      const { App } = await import('../src/App');
      let view: ReturnType<typeof render>;
      await act(async () => { view = render(<App />); });
      expect(await screen.findByRole('combobox', { name: 'Active display' }), String(hostile)).toBeTruthy();
      const shell = view!.container.querySelector('.studio-shell')!;
      expect(shell.classList.contains('windows-caption'), String(hostile)).toBe(false);
      expect(shell.classList.contains('native-titlebar'), String(hostile)).toBe(false);
      expect(view!.container.querySelector('.caption-buttons'), String(hostile)).toBeNull();
      const sidebarTitlebar = view!.container.querySelector('.sidebar-titlebar')!;
      expect(sidebarTitlebar.querySelectorAll('button')).toHaveLength(3);
      cleanup();
    }
  });

  it('Linux: no shell variant classes, traffic lights in the sidebar titlebar', async () => {
    const view = await renderAppForPlatform('Linux x86_64');
    const shell = view.container.querySelector('.studio-shell')!;
    expect(shell.classList.contains('windows-caption')).toBe(false);
    expect(shell.classList.contains('native-titlebar')).toBe(false);
    expect(view.container.querySelector('.caption-buttons')).toBeNull();
    const sidebarTitlebar = view.container.querySelector('.sidebar-titlebar')!;
    expect(sidebarTitlebar).toBeTruthy();
    // The three traffic lights (close/minimize/maximize dots).
    expect(sidebarTitlebar.querySelectorAll('button')).toHaveLength(3);
    expect(sidebarTitlebar.querySelector('[aria-label="Minimize window"]')).toBeTruthy();
  });
});
