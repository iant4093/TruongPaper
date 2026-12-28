// @vitest-environment jsdom
import { afterEach, beforeEach, expect, it, vi } from 'vitest';
import { act, fireEvent, render, screen, within } from '@testing-library/react';
import { emit } from '@tauri-apps/api/event';
import { mockConvertFileSrc, mockIPC, mockWindows } from '@tauri-apps/api/mocks';
import { resetTauriMock } from './tauriMock';
import { App } from '../src/App';
import { FeedbackHost } from '../src/components/Feedback';
import { PlaylistEditor } from '../src/components/PlaylistEditor';
import { AllWallpapersView } from '../src/components/views/AllWallpapersView';
import { MonitorsView } from '../src/components/views/MonitorsView';
import { PhotosApiView } from '../src/components/views/PhotosApiView';
import { SettingsView } from '../src/components/views/SettingsView';
import { SteamWorkshopView } from '../src/components/views/SteamWorkshopView';
import { createMockBackend } from '../src/dev/mockTauri';
import { useFeedback } from '../src/store/feedback';
import { useAppStore } from '../src/store/useAppStore';
import type { Playlist, WallpaperItem, WallpaperSource } from '../src/types/ipc';

const initial = useAppStore.getState();
const button = (name: string | RegExp) => screen.getByRole<HTMLButtonElement>('button', { name });
const click = async (name: string | RegExp) => {
  await act(async () => {
    fireEvent.click(button(name));
  });
};
let commands: Record<string, (args: Record<string, unknown>) => unknown>;
beforeEach(() => {
  commands = {};
  const backend = createMockBackend();
  mockWindows('main');
  mockConvertFileSrc('windows');
  mockIPC(
    (cmd, args) => {
      const payload = (args ?? {}) as Record<string, unknown>;
      return commands[cmd] ? commands[cmd](payload) : backend.handle(cmd, payload);
    },
    { shouldMockEvents: true },
  );
  useAppStore.setState({ ...backend.state(), loaded: true });
});
afterEach(async () => {
  await resetTauriMock();
  localStorage.clear();
  useFeedback.setState({ toasts: [], confirm: null });
  useAppStore.setState(initial, true);
});

it.each([true, false])(
  'keeps delayed restore results and retries only missing IDs (second fails: %s)',
  async (partial) => {
    const stop = await useAppStore.getState().initAppListeners();
    const { wallpapers } = useAppStore.getState();
    const installed: WallpaperItem[] = [];
    const calls: string[] = [];
    let finish!: () => void;
    const firstRefresh = new Promise<void>((resolve) => {
      finish = resolve;
    });
    commands.backup_import = () => ({
      settings: true,
      favorites: 0,
      playlists: 1,
      wallpapers: 0,
      missingWorkshopIds: ['12', '13'],
    });
    commands.library_list_wallpapers = async () => {
      const snapshot = [...wallpapers, ...installed];
      if (calls.length === 1) await firstRefresh;
      return snapshot;
    };
    commands.wallpaper_list_presets = () =>
      Object.fromEntries(
        installed.map(({ wallpaperId }) => [wallpaperId, [{ presetId: wallpaperId }]]),
      );
    commands.steam_download_workshop_item = async ({ urlOrId }) => {
      const workshopId = String(urlOrId);
      calls.push(workshopId);
      if (partial && calls.length === 2) throw new Error('Network unavailable');
      const wallpaperId = 'workshop:' + workshopId;
      installed.push({ ...wallpapers[0], workshopId, wallpaperId });
      await emit('steam-download://progress', {
        workshopId,
        title: workshopId,
        progressPercent: 100,
        state: 'completed',
      });
      return wallpaperId;
    };

    await act(async () => {
      render(
        <>
          <SettingsView />
          <FeedbackHost />
        </>,
      );
    });
    await click(/Restore from backup/);
    expect(within(screen.getByRole('alertdialog')).getByText(/merges playlists/)).toBeTruthy();
    await click('Restore');
    await click('Download missing (2)');
    expect(calls).toEqual(['12', '13']);
    await act(async () => finish());
    expect(useAppStore.getState().wallpapers).toContainEqual(installed[0]);
    expect(useAppStore.getState().presetsByWallpaper['workshop:12']).toBeTruthy();
    if (partial) {
      await click('Download missing (1)');
      expect(calls).toEqual(['12', '13', '13']);
    }
    expect(screen.queryByRole('button', { name: /Download missing/ })).toBeNull();
    expect(useAppStore.getState().wallpapers).toContainEqual(installed[1]);
    expect(useAppStore.getState().presetsByWallpaper['workshop:13']).toBeTruthy();
    stop();
  },
);

it.each(['playlist', 'photo', 'wallpaper'])(
  'keeps a %s selected while an import finishes',
  async (kind) => {
    const state = useAppStore.getState();
    const select = () => {
      if (kind === 'playlist') state.selectPlaylist(state.playlists[0].playlistId);
      else if (kind === 'photo') state.selectPhotoSource();
      else state.selectWallpaper(state.wallpapers[0].wallpaperId);
    };
    select();
    const { selectedWallpaperId, selectedPhotoSource, selectedPlaylistId } = useAppStore.getState();
    const copy = state.importLocalWallpaper('/mock/clip.mp4');
    select(); // Reopening the same details is also a newer choice.
    const item = await copy;
    expect(useAppStore.getState()).toMatchObject({
      selectedWallpaperId,
      selectedPhotoSource,
      selectedPlaylistId,
    });
    expect(useAppStore.getState().wallpapers).toContainEqual(item);
    const newer = await state.importLocalWallpaper('/mock/new.mp4');
    expect(useAppStore.getState()).toMatchObject({
      selectedWallpaperId: newer.wallpaperId,
      selectedPhotoSource: false,
      selectedPlaylistId: null,
    });
  },
);

it('never mixes an imported video’s actions into the playlist popup opened during a copy', async () => {
  let finish!: () => void;
  const video = {
    ...useAppStore.getState().wallpapers[1],
    title: 'Clip',
    wallpaperId: 'local:clip',
  };
  commands['plugin:dialog|open'] = () => '/mock/Clip.mp4';
  commands.library_import_local = () =>
    new Promise((resolve) => {
      finish = () => resolve(video);
    });
  await act(async () => {
    render(<App />);
  });
  await screen.findByRole('button', { name: 'Evening Mix' });
  await click(/Import from computer/);
  await act(async () => {
    fireEvent.click(screen.getByRole('menuitem', { name: 'Video file' }));
  });
  fireEvent.keyDown(button('Evening Mix'), { key: 'i' });
  await act(async () => finish());
  const popup = within(screen.getByRole('dialog', { name: 'Wallpaper details' }));
  expect(popup.getByDisplayValue('Evening Mix')).toBeTruthy();
  expect(popup.queryByRole('button', { name: /Remove from library/ })).toBeNull();
  expect(button('Details for Clip')).toBeTruthy();
});

it('does not open Photography for the system wallpaper', async () => {
  const display = useAppStore.getState().monitors[0];
  commands.monitors_list = () => [{ ...display, activeSource: { kind: 'none' } }];
  await act(async () => {
    render(<App />);
  });
  expect(button('Current wallpaper').disabled).toBe(true);
  await click('Current wallpaper');
  expect(screen.queryByRole('dialog', { name: 'Wallpaper details' })).toBeNull();
  act(() => useAppStore.setState({ monitors: [display] }));
  expect(button('Current wallpaper').disabled).toBe(false);
});

it('only offers rotation on photos and active playlist draws, even with a stale cached photo', async () => {
  const {
    monitors: [monitor],
    wallpapers,
    playlists,
    settings,
  } = useAppStore.getState();
  useAppStore.setState({ settings: { ...settings!, photoDownloadsPerDay: 1 } });
  await act(async () => {
    render(<PhotosApiView />);
  });
  expect(screen.getByText(/up to 3 matching photos/)).toBeTruthy();
  const show = (activeSource: WallpaperSource, activeWallpaperId: string | null) =>
    act(() =>
      useAppStore.setState({ monitors: [{ ...monitor, activeSource, activeWallpaperId }] }),
    );
  const playlist = { kind: 'playlist', playlistId: playlists[0].playlistId } as const;
  const wallpaperId = wallpapers[1].wallpaperId;
  expect(button('Show next').disabled).toBe(false);
  for (const source of [{ kind: 'none' }, { kind: 'workshop', wallpaperId }, playlist] as const) {
    show(source, source.kind === 'none' ? null : wallpaperId);
    expect(screen.queryByRole('button', { name: 'Show next' })).toBeNull();
    expect(screen.queryByRole('button', { name: 'Next photo' })).toBeNull();
  }
  show(playlist, null);
  expect(button('Show next').disabled).toBe(false);
});

it('leaves Windows-only installs manageable without permitting playback by button or keyboard', async () => {
  const program = useAppStore.getState().wallpapers.find((w) => w.windowsOnly)!;
  const apply = vi.fn();
  const details = vi.fn();
  useAppStore.setState({ applyMonitorSource: apply });
  const view = render(<AllWallpapersView onOpenDetails={details} onNavigate={vi.fn()} />);
  const check = () => {
    expect(button('Set as wallpaper: ' + program.title).disabled).toBe(true);
    fireEvent.keyDown(button(program.title), { key: 'Enter' });
    expect(apply).not.toHaveBeenCalled();
    fireEvent.click(button('Details for ' + program.title));
    expect(details).toHaveBeenCalledWith();
  };
  check();
  details.mockClear();
  await act(async () => view.rerender(<SteamWorkshopView onOpenDetails={details} />));
  await click('Installed');
  check();
});

it('filters the display picker and disables copying only while spanning', () => {
  const { monitors, settings, wallpapers } = useAppStore.getState();
  const program = wallpapers.find((w) => w.windowsOnly)!;
  useAppStore.setState({ settings: { ...settings!, multiMonitorMode: 'span' } });
  render(<MonitorsView />);
  const copy = button('Copy source to all displays');
  expect(copy.disabled).toBe(true);
  fireEvent.click(screen.getByRole('combobox', { name: 'Shows on ' + monitors[0].name }));
  expect(screen.queryByRole('option', { name: program.title })).toBeNull();
  expect(screen.getByRole('option', { name: wallpapers[0].title })).toBeTruthy();
  act(() => useAppStore.setState({ settings: { ...settings!, multiMonitorMode: 'independent' } }));
  expect(copy.disabled).toBe(false);
});

it('removes missing and incompatible playlist picks individually without dropping other entries', () => {
  const {
    playlists: [original],
    wallpapers,
  } = useAppStore.getState();
  const program = wallpapers.find((w) => w.windowsOnly)!;
  const missing = { kind: 'workshop', wallpaperId: 'workshop:99' } as const;
  const unsupported = { kind: 'workshop', wallpaperId: program.wallpaperId } as const;
  const draft: Playlist = { ...original, items: [...original.items, unsupported, missing] };
  const change = vi.fn();
  const view = render(<PlaylistEditor value={draft} onChange={change} />);
  expect(screen.queryByRole('button', { name: 'Add ' + program.title })).toBeNull();
  fireEvent.click(button('Remove Workshop #99 from playlist'));
  const updated = { ...original, items: [...original.items, unsupported] };
  expect(change).toHaveBeenLastCalledWith(updated);
  view.rerender(<PlaylistEditor value={updated} onChange={change} />);
  fireEvent.click(button('Remove ' + program.title + ' from playlist'));
  expect(change).toHaveBeenLastCalledWith(original);
  view.rerender(<PlaylistEditor value={original} onChange={change} />);
  expect(screen.queryByRole('button', { name: 'Add ' + program.title })).toBeNull();
  act(() => useAppStore.setState({ wallpapers: [{ ...program, windowsOnly: false }] }));
  expect(button('Add ' + program.title)).toBeTruthy();
});

it('shows the login error with the wallpaper name even when the Library loads last', async () => {
  const { monitors, wallpapers } = useAppStore.getState();
  const { wallpaperId, title } = wallpapers[1];
  let release!: () => void;
  const library = new Promise<void>((done) => {
    release = done;
  });
  const displays = vi.fn(() => [
    {
      ...monitors[0],
      activeSource: { kind: 'workshop', wallpaperId },
      activeWallpaperId: wallpaperId,
      loadError: 'No video frames',
    },
  ]);
  commands.monitors_list = displays;
  commands.library_list_wallpapers = () => library.then(() => wallpapers);
  useAppStore.setState({ loaded: false, monitors: [], wallpapers: [] });
  await act(async () => {
    render(<App />);
  });
  await act(async () => {
    window.dispatchEvent(new Event('focus'));
  });
  const earlyWarning = document.querySelector('.load-error-card')?.textContent;
  const readsAtStart = displays.mock.calls.length;
  await act(async () => release());
  expect(earlyWarning).toBeUndefined();
  expect(readsAtStart).toBe(1);
  expect(document.querySelector('.load-error-card')?.textContent).toContain(title);
  await click('Dismiss');
  await act(async () => {
    window.dispatchEvent(new Event('focus'));
  });
  expect(displays.mock.calls.length).toBeGreaterThan(readsAtStart);
  expect(document.querySelector('.load-error-card')).toBeNull();
  expect(document.querySelector('.now-playing-meta')?.textContent).toContain('Load failed');
});
