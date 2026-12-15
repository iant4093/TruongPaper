// @vitest-environment jsdom
// tests/trayStudio.test.tsx — round-56 #96 Tray "Studio" button legs:
// bring the main studio window forward (unminimize/show/setFocus, each
// its own guarded leg) then dismiss the popover (hide), with per-op
// failure isolation and the getByLabel rejection surfacing as the
// action error.
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { act, cleanup, fireEvent, render, within } from '@testing-library/react';

const h = vi.hoisted(() => ({
  ops: [] as string[],
  getByLabel: vi.fn(async (_label: string): Promise<unknown> => null),
  hide: vi.fn(async (): Promise<void> => {}),
}));

vi.mock('@tauri-apps/api/webviewWindow', () => ({
  WebviewWindow: { getByLabel: (label: string) => h.getByLabel(label) },
  getCurrentWebviewWindow: () => ({
    hide: () => h.hide(),
    onFocusChanged: vi.fn(async () => () => {}),
  }),
}));
vi.mock('@tauri-apps/plugin-shell', () => ({ open: vi.fn(async () => {}) }));

const invokeMock = vi.fn();
vi.mock('@tauri-apps/api/core', () => ({
  invoke: (cmd: string, args?: unknown) => invokeMock(cmd, args),
  convertFileSrc: (p: string) => p,
}));
vi.mock('@tauri-apps/api/event', () => ({
  listen: vi.fn(async () => () => {}),
  emit: vi.fn(async () => undefined),
}));

import { TrayApp } from '../src/tray/TrayApp';
import { useAppStore } from '../src/store/useAppStore';

const initial = useAppStore.getState();
const photo = {
  id: 'photo-studio56', albumSlug: 'bald-mountain-11-1', albumUrl: '',
  filePath: '/tmp/studio56.jpg', width: 6000, height: 4000, bytes: 100,
  featured: false, isFavorite: false, downloadedAt: 0, lastShownAt: null,
};
const status = {
  filterMode: 'all', featuredOnly: false, unusedQueue: [], favoritePhotos: [],
  currentPhotoByMonitor: { 'DISPLAY-1': photo },
  cachedBytes: 100, maxCacheBytes: 1, historyCount: 0, blacklistCount: 0,
  isRefilling: false, rateLimitRemaining: 100, offline: false, showingCachedOnly: false,
};
const responses: Record<string, unknown> = {
  photo_get_status: status,
  monitors_list: [{
    monitorId: 'DISPLAY-1', name: 'Monitor 1', width: 1920, height: 1080,
    scaleFactor: 1, refreshRateHz: 60, isPrimary: true, isPortrait: false,
    userPaused: false, activeSource: { kind: 'photo_api' }, activeWallpaperId: null,
  }],
  library_list_wallpapers: [],
  settings_get: { transitionType: 'crossfade' },
};

beforeEach(() => {
  h.ops.length = 0;
  h.getByLabel.mockReset();
  h.getByLabel.mockResolvedValue(null);
  h.hide.mockReset();
  h.hide.mockImplementation(async () => { h.ops.push('hide'); });
  invokeMock.mockReset();
  invokeMock.mockImplementation(async (cmd: string) => responses[cmd] ?? null);
  useAppStore.setState(initial, true);
});
afterEach(() => {
  cleanup();
  useAppStore.setState(initial, true);
});

const renderTray = async () => {
  const tray = await act(async () => render(<TrayApp />));
  const trayUi = within(tray.container);
  await trayUi.findByRole('button', { name: 'Studio' });
  return { tray, trayUi };
};
const studioWindow = (over: Record<string, unknown> = {}) => ({
  unminimize: vi.fn(async () => { h.ops.push('unminimize'); }),
  show: vi.fn(async () => { h.ops.push('show'); }),
  setFocus: vi.fn(async () => { h.ops.push('setFocus'); }),
  ...over,
});

describe('round-56 #96 Tray Studio button', () => {
  it('happy leg: unminimize → show → setFocus in order, then hide dismisses the popover; no action error', async () => {
    const studio = studioWindow();
    h.getByLabel.mockResolvedValue(studio);
    const { tray, trayUi } = await renderTray();
    await act(async () => { fireEvent.click(trayUi.getByRole('button', { name: 'Studio' })); });
    await vi.waitFor(() => expect(h.ops).toEqual(['unminimize', 'show', 'setFocus', 'hide']));
    expect(h.getByLabel).toHaveBeenCalledWith('main');
    expect(studio.unminimize).toHaveBeenCalledTimes(1);
    expect(studio.show).toHaveBeenCalledTimes(1);
    expect(studio.setFocus).toHaveBeenCalledTimes(1);
    expect(h.hide).toHaveBeenCalledTimes(1);
    expect(tray.container.querySelector('.tray-wallpaper-error')).toBeNull();
  });

  it('per-op failure isolation: show() REJECTING and setFocus() SYNC-THROWING neither skip the remaining ops nor the hide, and surface NO action error (best-effort bring-to-front)', async () => {
    const studio = studioWindow({
      show: vi.fn(async () => { h.ops.push('show'); throw new Error('show exploded56'); }),
      setFocus: vi.fn(() => { h.ops.push('setFocus'); throw new Error('focus exploded56'); }),
    });
    h.getByLabel.mockResolvedValue(studio);
    const { tray, trayUi } = await renderTray();
    await act(async () => { fireEvent.click(trayUi.getByRole('button', { name: 'Studio' })); });
    await vi.waitFor(() => expect(h.ops).toEqual(['unminimize', 'show', 'setFocus', 'hide']));
    expect(tray.container.querySelector('.tray-wallpaper-error')).toBeNull();
  });

  it('getByLabel REJECTION leg: the failure surfaces as the action error and the popover is NOT hidden (no window ops attempted)', async () => {
    h.getByLabel.mockRejectedValue(new Error('window lookup exploded56'));
    const { tray, trayUi } = await renderTray();
    await act(async () => { fireEvent.click(trayUi.getByRole('button', { name: 'Studio' })); });
    await vi.waitFor(() => expect(tray.container.querySelector('.tray-wallpaper-error')?.textContent).toContain('window lookup exploded56'));
    expect(h.ops).toEqual([]); // hide never attempted
    expect(h.hide).not.toHaveBeenCalled();
  });

  it('null studio leg: no main window exists — no bring-to-front ops, but the popover still hides itself, with no action error', async () => {
    h.getByLabel.mockResolvedValue(null);
    const { tray, trayUi } = await renderTray();
    await act(async () => { fireEvent.click(trayUi.getByRole('button', { name: 'Studio' })); });
    await vi.waitFor(() => expect(h.ops).toEqual(['hide']));
    expect(h.hide).toHaveBeenCalledTimes(1);
    expect(tray.container.querySelector('.tray-wallpaper-error')).toBeNull();
  });
});
