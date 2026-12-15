// @vitest-environment jsdom
// tests/views.test.tsx — every studio view and the tray popover render against the
// browser-preview mock backend (real @tauri-apps/api modules + mockIPC).
import { afterEach, beforeAll, describe, expect, it, vi } from 'vitest';
import { act, cleanup, fireEvent, render, screen, within } from '@testing-library/react';
import { invoke } from '@tauri-apps/api/core';
import { emit } from '@tauri-apps/api/event';
import { installBrowserPreviewMocksIfNeeded } from '../src/dev/mockTauri';
import { App, STUDIO_TABS } from '../src/App';
import { TrayApp } from '../src/tray/TrayApp';
import { useAppStore } from '../src/store/useAppStore';
import { useFeedback } from '../src/store/feedback';
import { setSettingsBusy } from '../src/components/settingsBusy';
import { setPlaylistsBusy } from '../src/components/playlistsBusy';

const tileEls = () => Array.from(document.querySelectorAll<HTMLElement>('[data-grid-select]'));

/** Run finally-restore ops INDEPENDENTLY: each op in its own try (own act),
 *  so a rejecting restore neither skips the remaining restores nor masks
 *  (replaces) the original test failure — restore errors are swallowed
 *  here and the finally completes normally, letting any original error
 *  propagate unchanged. */
const restoreEachInOwnTry = async (ops: Array<() => Promise<void>>) => {
  for (const op of ops) {
    try { await act(async () => { await op(); }); } catch { /* keep restoring the rest; never mask */ }
  }
};

const HEADINGS: Record<string, RegExp> = {
  all: /^Library$/,
  photos: /^Ian Truong Photography$/,
  workshop: /^Workshop$/,
  playlists: /^Playlists$/,
  monitors: /^Displays$/,
  settings: /^Settings$/,
};

/** A body-content marker per tab: the heading alone is not proof the view rendered. */
const BODY_MARKERS: Record<string, () => Promise<unknown>> = {
  all: () => screen.findByRole('textbox', { name: 'Search library' }),
  photos: () => screen.findByRole('combobox', { name: 'Change photo every' }),
  workshop: () => screen.findByRole('searchbox', { name: 'Search Steam Workshop' }),
  playlists: () => screen.findByRole('button', { name: 'New playlist' }),
  monitors: () => screen.findByRole('combobox', { name: /Shows on Monitor 1/ }),
  settings: () => screen.findByRole('button', { name: /Save backup/ }),
};

const initial = useAppStore.getState();

beforeAll(() => {
  // jsdom has no 2D canvas; the ambient backlight & QR canvas just need a no-op context.
  vi.spyOn(HTMLCanvasElement.prototype, 'getContext').mockImplementation(
    () =>
      new Proxy({}, { get: (_t, prop) => (prop === 'createRadialGradient' ? () => ({ addColorStop() {} }) : () => {}) }) as never
  );
  installBrowserPreviewMocksIfNeeded();
});

afterEach(() => {
  cleanup();
  localStorage.clear();
  // Round-38 #14: clear confirmQueue too — a queued confirm must not leak.
  useFeedback.setState({ toasts: [], confirm: null, confirmQueue: [] });
  useAppStore.setState(initial, true);
  // Round-42 #92: reset BOTH busy registries — a gated batch left by a
  // failed leg (settings backup/import/download, playlist save/import/
  // delete) must not hold its flags across tests and disable later legs.
  setSettingsBusy({ backupAction: null, downloadingMissing: false, installing: false, savingCount: 0 });
  setPlaylistsBusy({ savingDraft: false, importingPlaylists: false, deletingPlaylist: false });
});

describe('Main studio window', () => {
  it('renders every sidebar view with mock data and no TODO stubs', async () => {
    await act(async () => {
      render(<App />);
    });
    // Mock data loaded in the display selector.
    expect(await screen.findByRole('combobox', { name: 'Active display' })).toBeTruthy();

    const nav = screen.getByRole('navigation', { name: 'Studio views' });
    // Round-27 #4: the initial tab is already 'all' (Library), so the loop's
    // first Library click would be pre-satisfied and prove no navigation.
    // Leave Library first so the loop's first leg is a real return navigation.
    await act(async () => {
      fireEvent.click(within(nav).getByRole('button', { name: 'Photography' }));
    });
    await screen.findByRole('heading', { level: 2, name: HEADINGS.photos }, { timeout: 10000 });
    for (const [key, label] of STUDIO_TABS) {
      await act(async () => {
        fireEvent.click(within(nav).getByRole('button', { name: label }));
      });
      const heading = await screen.findByRole('heading', { level: 2, name: HEADINGS[key] }, { timeout: 10000 });
      expect(heading).toBeTruthy();
      // Body content, not just the header: each tab must render its own controls/data.
      expect(await BODY_MARKERS[key]()).toBeTruthy();
      const discoverSearch = screen.queryByRole('searchbox', { name: 'Search Steam Workshop' });
      expect(!!discoverSearch).toBe(key === 'workshop');
      // The old second link field must be gone everywhere.
      expect(screen.queryByRole('textbox', { name: 'Steam Workshop link or item ID' })).toBeNull();
      expect(document.body.textContent ?? '').not.toMatch(/TODO|FIXME|Not implemented/i);
    }
  }, 15000);

  it('round-44 #96: throwing navigator.platform — Settings/Monitors/Photography DEGRADE to the per-view boundary (shell + nav survive, Library unaffected, heal recovers)', async () => {
    await act(async () => { render(<App />); });
    await screen.findByRole('combobox', { name: 'Active display' });
    const nav = screen.getByRole('navigation', { name: 'Studio views' });
    const installThrowingPlatform = () => {
      Object.defineProperty(navigator, 'platform', {
        configurable: true,
        get() { throw new Error('platform getter exploded44'); },
      });
    };
    const healPlatform = () => {
      delete (navigator as unknown as Record<string, unknown>).platform;
    };
    try {
      for (const [label, heading] of [
        ['Settings', /^Settings$/],
        ['Displays', /^Displays$/],
        ['Photography', /^Ian Truong Photography$/],
      ] as const) {
        installThrowingPlatform();
        expect(() => { void navigator.platform; }, label).toThrow('platform getter exploded44');
        await act(async () => { fireEvent.click(within(nav).getByRole('button', { name: label })); });
        // The lazy view's render-time platform read throws INSIDE its
        // per-view ErrorBoundary: the alert fallback shows the guarded
        // message and the Studio shell (nav) survives around it.
        const alert = await screen.findByRole('alert');
        expect(alert.textContent, label).toContain('platform getter exploded44');
        expect(screen.getByRole('navigation', { name: 'Studio views' }), `${label}: shell survives`).toBeTruthy();
        // The healthy Library view is unaffected by the throwing
        // getter (it never reads platform at render).
        await act(async () => { fireEvent.click(within(nav).getByRole('button', { name: 'Library' })); });
        expect(await screen.findByRole('textbox', { name: 'Search library' }), `${label}: Library unaffected`).toBeTruthy();
        healPlatform();
        // After healing, the same tab renders for real again (fresh
        // boundary per tab key).
        await act(async () => { fireEvent.click(within(nav).getByRole('button', { name: label })); });
        expect(await screen.findByRole('heading', { level: 2, name: heading }), `${label}: recovered after heal`).toBeTruthy();
        await act(async () => { fireEvent.click(within(nav).getByRole('button', { name: 'Library' })); });
        await screen.findByRole('textbox', { name: 'Search library' });
      }
    } finally {
      healPlatform();
    }
  });

  it('shows the Property Inspector for a selected Wallpaper Engine item', async () => {
    await act(async () => {
      render(<App />);
    });
    const nav = screen.getByRole('navigation', { name: 'Studio views' });
    await act(async () => {
      fireEvent.click(within(nav).getByRole('button', { name: 'Workshop' }));
    });
    await screen.findByRole('heading', { level: 2, name: HEADINGS.workshop }, { timeout: 2000 });
    await act(async () => { fireEvent.click(screen.getByRole('button', { name: 'Installed' })); });
    await act(async () => { fireEvent.click(screen.getByRole('button', { name: 'Details for Neon Rain City' })); });
    // Round-27 #3: the drawer is ALWAYS mounted inside an aria-hidden,
    // inert slot while closed, so a bare getByText matches the hidden
    // closed drawer and a click that only SELECTS (onOpenDetails dropped)
    // would pass. Require the OPEN drawer: role lookup (absent while
    // aria-hidden/inert), slot aria-hidden=false + no inert, queries scoped
    // within the visible drawer container.
    const drawer = await screen.findByRole('complementary', { name: 'Wallpaper details' });
    const slot = drawer.closest('.inspector-slot')!;
    expect(slot).toBeTruthy();
    expect(slot.getAttribute('aria-hidden')).toBe('false');
    expect(slot.hasAttribute('inert')).toBe(false);
    const withinDrawer = within(drawer);
    expect(await withinDrawer.findByText('Wallpaper properties')).toBeTruthy();
    expect(withinDrawer.getByText('Scheme Color')).toBeTruthy();
    expect(withinDrawer.getByText('Rain Speed')).toBeTruthy();
  });

  it('opens the current wallpaper from the top button and other wallpapers only from their i button', async () => {
    await act(async () => { render(<App />); });
    await screen.findByRole('button', { name: 'Details for Neon Rain City' });
    expect(screen.queryByRole('complementary', { name: 'Wallpaper details' })).toBeNull();
    await act(async () => { fireEvent.change(screen.getByRole('textbox', { name: 'Search library' }), { target: { value: 'Neon' } }); });
    expect(screen.queryByRole('button', { name: 'Details for Lo-fi Train Window' })).toBeNull();
    // Clicking a tile does nothing: the highlight stays on the wallpaper that is on screen.
    const tile = tileEls().find((t) => t.getAttribute('aria-label')?.startsWith('Neon Rain City'))!;
    const before = useAppStore.getState();
    const selectionBefore = {
      activeSource: before.monitors[0]?.activeSource,
      selectedWallpaperId: before.selectedWallpaperId,
      selectedPhotoSource: before.selectedPhotoSource,
      selectedPlaylistId: before.selectedPlaylistId,
    };
    await act(async () => { fireEvent.click(tile); });
    expect(screen.queryByRole('complementary', { name: 'Wallpaper details' })).toBeNull();
    // ...and the click changes neither what is showing nor the selection.
    const after = useAppStore.getState();
    expect(after.monitors[0]?.activeSource).toEqual(selectionBefore.activeSource);
    expect(after.selectedWallpaperId).toBe(selectionBefore.selectedWallpaperId);
    expect(after.selectedPhotoSource).toBe(selectionBefore.selectedPhotoSource);
    expect(after.selectedPlaylistId).toBe(selectionBefore.selectedPlaylistId);
    // Round-30 #7: the top 'Current wallpaper' button leg from the CLOSED
    // drawer state (the drawer is closed right now — asserted above, and
    // the tile click changed nothing). Clicking it must OPEN the current
    // wallpaper's details on its own; the old leg pre-opened via the
    // i-button first, so a dead top-button onClick (or one that only
    // toggles a pre-opened drawer) would have passed.
    const topClosed = () => screen.getByRole('button', { name: /^(Current wallpaper|Hide details)$/ });
    expect(screen.queryByRole('complementary', { name: 'Wallpaper details' })).toBeNull();
    expect(topClosed().textContent).toBe('Current wallpaper');
    await act(async () => { fireEvent.click(topClosed()); });
    expect(screen.getByRole('complementary', { name: 'Wallpaper details' })).toBeTruthy();
    expect(topClosed().textContent).toBe('Hide details');
    await act(async () => { fireEvent.click(topClosed()); });
    expect(screen.queryByRole('complementary', { name: 'Wallpaper details' })).toBeNull();
    expect(topClosed().textContent).toBe('Current wallpaper');
    // The i button opens that wallpaper; the top button then offers the current one.
    await act(async () => { fireEvent.click(screen.getByRole('button', { name: 'Details for Neon Rain City' })); });
    expect(screen.getByRole('complementary', { name: 'Wallpaper details' })).toBeTruthy();
    const top = () => screen.getByRole('button', { name: /^(Current wallpaper|Hide details)$/ });
    await act(async () => { fireEvent.click(top()); });
    expect(top().textContent).toBe('Hide details');
    await act(async () => { fireEvent.click(top()); });
    expect(screen.queryByRole('complementary', { name: 'Wallpaper details' })).toBeNull();
    expect(top().textContent).toBe('Current wallpaper');
  });

  it('saves scene framing from the wallpaper details without changing Photography fit', async () => {
    await act(async () => { render(<App />); });
    await act(async () => { fireEvent.click(await screen.findByRole('button', { name: 'Details for Neon Rain City' })); });
    const { wallpapers, settings, updateSettings } = useAppStore.getState();
    const scene = wallpapers.find((wallpaper) => wallpaper.title === 'Neon Rain City')!;
    const photoFit = settings!.defaultFitMode;
    const fit = screen.getByRole('combobox', { name: 'Scene fit mode' });
    try {
      // Round-35 seed guard, round-38 #8 backend-side form: SEEDED
      // Photography default AND scene framing are both seeded to a literal
      // 'fill' (!= the 'fit_black' pick below) and verified BACKEND-side
      // (settings_get / library_list_wallpapers) before the pick — a
      // merely local assert on the captured scene/default could pass
      // vacuously when the shared backend already held 'fit_black' (the
      // scene pick and the photo default reporting the same value), and
      // the saved fit_black assert then proves no CHANGE. Both seeds are
      // restored in the finally.
      await act(async () => { await updateSettings({ defaultFitMode: 'fill' }); });
      await vi.waitFor(async () => {
        const seededSettings = await invoke<{ defaultFitMode: string }>('settings_get');
        expect(seededSettings.defaultFitMode).toBe('fill');
      });
      await act(async () => { await useAppStore.getState().updateWallpaperAdjustments(scene.wallpaperId, { ...scene.adjustments, fitMode: 'fill' }); });
      await vi.waitFor(async () => {
        const seededSaved = await invoke<Array<{ wallpaperId: string; adjustments: { fitMode?: string } }>>('library_list_wallpapers');
        expect(seededSaved.find((wallpaper) => wallpaper.wallpaperId === scene.wallpaperId)?.adjustments.fitMode).toBe('fill');
      });
      fireEvent.click(fit);
      await act(async () => { fireEvent.click(screen.getByRole('option', { name: 'Fit, black bars' })); });
      expect(fit.textContent).toBe('Fit, black bars');
      const saved = await invoke<typeof wallpapers>('library_list_wallpapers');
      expect(saved.find((wallpaper) => wallpaper.wallpaperId === scene.wallpaperId)?.adjustments.fitMode).toBe('fit_black');
      // The scene pick changed the SCENE framing only: the (seeded)
      // Photography default stands at 'fill', not fit_black.
      expect(useAppStore.getState().settings!.defaultFitMode).toBe('fill');
    } finally {
      // Round-36 #10: EACH restore in its own try (via the helper) and read
      // FRESH from getState() — a rejecting adjustments restore must not
      // skip the settings restore (shared-backend leak) nor mask the
      // original failure with its own error.
      await restoreEachInOwnTry([
        async () => { await useAppStore.getState().updateWallpaperAdjustments(scene.wallpaperId, scene.adjustments); },
        async () => { await useAppStore.getState().updateSettings({ defaultFitMode: photoFit }); },
      ]);
      // Round-44 #92: VERIFIED restore — the swallowing restoreEach
      // above must have actually landed BOTH writes backend-side
      // (settings default + scene adjustments), or fail loudly here
      // instead of leaking the test's fit_black into later tests.
      await vi.waitFor(async () => {
        const savedSettings = await invoke<{ defaultFitMode: string }>('settings_get');
        expect(savedSettings.defaultFitMode).toBe(photoFit);
        const saved = await invoke<Array<{ wallpaperId: string; adjustments: { fitMode?: string } }>>('library_list_wallpapers');
        expect(saved.find((w) => w.wallpaperId === scene.wallpaperId)?.adjustments.fitMode).toBe(scene.adjustments.fitMode);
      });
    }
  });

  it('round-36 #10: finally-restore independence leg — adjustments restore REJECTS: settings restore still runs and the ORIGINAL error is not masked', async () => {
    await act(async () => { render(<App />); });
    await act(async () => { fireEvent.click(await screen.findByRole('button', { name: 'Details for Neon Rain City' })); });
    const scene = useAppStore.getState().wallpapers.find((w) => w.title === 'Neon Rain City')!;
    const photoFitOriginal = useAppStore.getState().settings!.defaultFitMode;
    const realAdjustments = useAppStore.getState().updateWallpaperAdjustments;
    const realSettings = useAppStore.getState().updateSettings;
    try {
      // Seed a DISTINCT photo default + scene fit, so both restores are
      // observable changes (not vacuous same-value writes). Round-37 #5:
      // the seeded defaultFitMode must differ from the ATTEMPT (restore)
      // value photoFitOriginal — seeding a fixed 'fill' was vacuous when
      // the backend default already WAS 'fill' (the post-restore backend
      // assert then passed even if the restore never landed). Same for
      // the seeded scene fit vs the scene's original fit. Both seeds are
      // verified BACKEND-side before the attempt, so the post-restore
      // backend asserts below prove a real change landed.
      const seededFit = photoFitOriginal === 'fit_black' ? 'fill' : 'fit_black';
      const seededSceneFit = scene.adjustments.fitMode === 'fit_black' ? 'fill' : 'fit_black';
      expect(seededFit).not.toBe(photoFitOriginal);
      expect(seededSceneFit).not.toBe(scene.adjustments.fitMode);
      await act(async () => { await realSettings({ defaultFitMode: seededFit }); });
      await act(async () => { await realAdjustments(scene.wallpaperId, { ...scene.adjustments, fitMode: seededSceneFit }); });
      await vi.waitFor(async () => {
        const savedSettingsSeed = await invoke<{ defaultFitMode: string }>('settings_get');
        expect(savedSettingsSeed.defaultFitMode).toBe(seededFit);
        const saved = await invoke<Array<{ wallpaperId: string; adjustments: { fitMode?: string } }>>('library_list_wallpapers');
        expect(saved.find((w) => w.wallpaperId === scene.wallpaperId)?.adjustments.fitMode).toBe(seededSceneFit);
      });
      const settingsRestoreArgs: unknown[] = [];
      // Stub ONLY the adjustments restore to reject; settings restore is a
      // recording wrapper over the real action. Round-37 #7: the bare
      // setState (with the App mounted) goes through act() — a naked
      // store write outside act triggers React's not-wrapped warning and
      // can interleave with the mounted tree's updates.
      await act(async () => {
        useAppStore.setState({
          updateWallpaperAdjustments: async () => { throw new Error('adjustments restore exploded'); },
          updateSettings: async (partial) => { settingsRestoreArgs.push(partial); return realSettings(partial); },
        });
      });
      // Original failure inside try; finally restores via the SAME helper
      // production test cleanup uses.
      const attempt = (async () => {
        try {
          throw new Error('original scene failure');
        } finally {
          await restoreEachInOwnTry([
            async () => { await useAppStore.getState().updateWallpaperAdjustments(scene.wallpaperId, scene.adjustments); },
            async () => { await useAppStore.getState().updateSettings({ defaultFitMode: photoFitOriginal }); },
          ]);
        }
      })();
      // The ORIGINAL error surfaces — the adjustments restore rejection
      // did not mask/replace it.
      await expect(attempt).rejects.toThrow('original scene failure');
      // …and the settings restore STILL ran (recorded + landed backend-side)
      // despite the adjustments rejection ahead of it.
      expect(settingsRestoreArgs).toEqual([{ defaultFitMode: photoFitOriginal }]);
      const savedSettings = await invoke<{ defaultFitMode: string }>('settings_get');
      expect(savedSettings.defaultFitMode).toBe(photoFitOriginal);
      // The stubbed adjustments restore itself indeed never landed (the
      // scene still holds the DISTINCT seeded fit, not the original).
      const savedScene = await invoke<Array<{ wallpaperId: string; adjustments: { fitMode?: string } }>>('library_list_wallpapers');
      expect(savedScene.find((w) => w.wallpaperId === scene.wallpaperId)?.adjustments.fitMode).toBe(seededSceneFit);
    } finally {
      // Round-48 #92: stub restore in its OWN try — a throwing
      // setState here must not skip the real restores + verify below.
      try {
        await act(async () => {
          useAppStore.setState({ updateWallpaperAdjustments: realAdjustments, updateSettings: realSettings });
        });
      } catch { /* keep cleaning up */ }
      await restoreEachInOwnTry([
        async () => { await realAdjustments(scene.wallpaperId, scene.adjustments); },
        async () => { await realSettings({ defaultFitMode: photoFitOriginal }); },
      ]);
      // Round-46 #92: OUTER-finally backend verify — the inner attempt's
      // settings restore is asserted in the body above, but THIS outer
      // finally's real restores (scene adjustments + photo default) were
      // unverified: a swallowed failure here would leak the DISTINCT
      // seeded fits into later tests behind the catch.
      await vi.waitFor(async () => {
        const savedSettings = await invoke<{ defaultFitMode: string }>('settings_get');
        expect(savedSettings.defaultFitMode).toBe(photoFitOriginal);
        const savedScene = await invoke<Array<{ wallpaperId: string; adjustments: { fitMode?: string } }>>('library_list_wallpapers');
        expect(savedScene.find((w) => w.wallpaperId === scene.wallpaperId)?.adjustments.fitMode).toBe(scene.adjustments.fitMode);
      });
      // Round-55 #92: wrapper-restore identity — both stubbed actions (the
      // rejecting adjustments stub and the recording updateSettings
      // wrapper) must be back to the REAL fns by identity, verified last
      // so a swallowed restore cannot strand them into later tests.
      expect(useAppStore.getState().updateWallpaperAdjustments).toBe(realAdjustments);
      expect(useAppStore.getState().updateSettings).toBe(realSettings);
    }
  });

  it('changes photo settings right in the Photography details drawer', async () => {
    await act(async () => { render(<App />); });
    const fitBefore = useAppStore.getState().settings!.defaultFitMode;
    const sourcesBefore = useAppStore.getState().monitors.map((monitor) => monitor.activeSource);
    await act(async () => { fireEvent.click(screen.getByRole('button', { name: 'Details for Ian Truong Photography' })); });
    const details = within(screen.getByRole('complementary', { name: 'Wallpaper details' }));
    expect(details.getByRole('heading', { name: 'Ian Truong Photography' })).toBeTruthy();
    // The common photo settings are right in the drawer.
    expect(details.getByRole('combobox', { name: 'Change photo every' })).toBeTruthy();
    // Drive the drawer's Change-photo-every combobox itself (merely
    // locating it let a dead onChange pass): assert the picked interval
    // lands both locally AND in the backend (settings_get), then restore.
    const rotationBefore = useAppStore.getState().settings!.rotationIntervalSeconds;
    const [nextRotation, nextRotationLabel] = rotationBefore === 3600 ? [900, '15 min'] as const : [3600, '1 hour'] as const;
    try {
      fireEvent.click(details.getByRole('combobox', { name: 'Change photo every' }));
      await act(async () => { fireEvent.click(screen.getByRole('option', { name: nextRotationLabel })); });
      await vi.waitFor(() => expect(useAppStore.getState().settings!.rotationIntervalSeconds).toBe(nextRotation));
      await vi.waitFor(async () => {
        const saved = await invoke<{ rotationIntervalSeconds: number }>('settings_get');
        expect(saved.rotationIntervalSeconds).toBe(nextRotation);
      });
    } finally {
      // Round-38 #8: per-op own-try restore via the helper.
      // Round-42 #92: the restore is VERIFIED backend-side — a swallowed
      // restore failure here would leak the picked interval into later
      // tests. Hard-assert settings_get after the restore (no .catch).
      await restoreEachInOwnTry([
        async () => { await useAppStore.getState().updateSettings({ rotationIntervalSeconds: rotationBefore }); },
      ]);
      await vi.waitFor(async () => {
        const saved = await invoke<{ rotationIntervalSeconds: number }>('settings_get');
        expect(saved.rotationIntervalSeconds).toBe(rotationBefore);
      });
    }
    const fit = details.getByRole('combobox', { name: 'Photo fit' });
    const [value, label] = fitBefore === 'fit_black' ? ['fill', 'Fill screen (crop)'] : ['fit_black', 'Fit, black bars'];
    fireEvent.click(fit);
    try {
      await act(async () => { fireEvent.click(screen.getByRole('option', { name: label })); });
      expect(useAppStore.getState().settings!.defaultFitMode).toBe(value);
      // Backend leg (cf. the Photography-page fit pin below): the drawer
      // patch must reach the backend, not merely flip local state.
      await vi.waitFor(async () => {
        const saved = await invoke<{ defaultFitMode: string }>('settings_get');
        expect(saved.defaultFitMode).toBe(value);
      });
      expect(useAppStore.getState().monitors.map((monitor) => monitor.activeSource)).toEqual(sourcesBefore);
    } finally {
      await restoreEachInOwnTry([
        async () => { await useAppStore.getState().updateSettings({ defaultFitMode: fitBefore }); },
      ]);
      // Round-43 #92: VERIFY the drawer photo-fit restore landed
      // backend-side (twin of the rotation verify above) — a swallowed
      // restore failure would leak the picked fit into later tests.
      await vi.waitFor(async () => {
        const saved = await invoke<{ defaultFitMode: string }>('settings_get');
        expect(saved.defaultFitMode).toBe(fitBefore);
      });
    }
  });

  it('keeps photo and display settings in exactly one place', async () => {
    await act(async () => { render(<App />); });
    const nav = screen.getByRole('navigation', { name: 'Studio views' });
    await act(async () => { fireEvent.click(within(nav).getByRole('button', { name: 'Displays' })); });
    await screen.findByRole('heading', { level: 2, name: HEADINGS.monitors });
    // Round-40 #5: wait for the Monitors-view BODY marker (its per-monitor
    // sections rendered), not just the heading — the absence asserts
    // below would otherwise pass vacuously during a heading-only render
    // before the body controls mount.
    expect(await BODY_MARKERS.monitors()).toBeTruthy();
    // The orientation control's actual label is 'Match display orientation'
    // (the previous /Orientation Matching/ regex matched nothing anywhere,
    // so this null passed vacuously). On Displays it must be ABSENT…
    expect(screen.queryByText(/Match display orientation/)).toBeNull();
    expect(screen.queryAllByRole('checkbox', { name: /Match display orientation/ })).toHaveLength(0);
    expect(screen.queryByRole('combobox', { name: 'Photo fit' })).toBeNull();
    const onDisplays = screen.queryAllByRole('checkbox', { name: /Match display orientation/ }).length;
    await act(async () => { fireEvent.click(within(nav).getByRole('button', { name: 'Photography' })); });
    expect(await screen.findByRole('combobox', { name: 'Photo fit' })).toBeTruthy();
    // Round-40 #5 (twin): the Photography BODY marker too, before the
    // exactly-one count below.
    expect(await BODY_MARKERS.photos()).toBeTruthy();
    // …and on Photography it exists EXACTLY once — exactly-one across BOTH
    // views (a duplicate copy left behind in Displays would fail the sum).
    const onPhotography = screen.getAllByRole('checkbox', { name: /Match display orientation/ }).length;
    expect(onPhotography).toBe(1);
    expect(onDisplays + onPhotography).toBe(1);
    // Drive the Photography-page Photo fit combobox itself (its onChange at
    // PhotosApiView.tsx:831 patches { defaultFitMode }): merely locating it
    // would let a dead onChange pass. Assert the patch key/value landed both
    // locally and in the backend, then restore the original fit.
    const fitBefore = useAppStore.getState().settings!.defaultFitMode;
    const [nextFit, nextLabel] = fitBefore === 'fit_black' ? ['fill', 'Fill screen (crop)'] as const : ['fit_black', 'Fit, black bars'] as const;
    try {
      const fit = screen.getByRole('combobox', { name: 'Photo fit' });
      fireEvent.click(fit);
      await act(async () => { fireEvent.click(screen.getByRole('option', { name: nextLabel })); });
      await vi.waitFor(() => expect(useAppStore.getState().settings!.defaultFitMode).toBe(nextFit));
      await vi.waitFor(async () => {
        const saved = await invoke<{ defaultFitMode: string }>('settings_get');
        expect(saved.defaultFitMode).toBe(nextFit);
      });
    } finally {
      await restoreEachInOwnTry([
        async () => { await useAppStore.getState().updateSettings({ defaultFitMode: fitBefore }); },
      ]);
      // Round-42 #92: verify the fit restore landed backend-side.
      await vi.waitFor(async () => {
        const saved = await invoke<{ defaultFitMode: string }>('settings_get');
        expect(saved.defaultFitMode).toBe(fitBefore);
      });
    }
    // Drive the Match-display-orientation checkbox itself (counting it
    // alone let a dead onChange pass): toggling must flip
    // skipMismatchedOrientation locally AND in the backend, then restore.
    const skipBefore = useAppStore.getState().settings!.skipMismatchedOrientation ?? true;
    const nextSkip = !skipBefore;
    try {
      const toggle = screen.getByRole('checkbox', { name: /Match display orientation/ }) as HTMLInputElement;
      expect(toggle.checked).toBe(skipBefore);
      await act(async () => { fireEvent.click(toggle); });
      await vi.waitFor(() => expect(useAppStore.getState().settings!.skipMismatchedOrientation).toBe(nextSkip));
      await vi.waitFor(async () => {
        const saved = await invoke<{ skipMismatchedOrientation: boolean }>('settings_get');
        expect(saved.skipMismatchedOrientation).toBe(nextSkip);
      });
    } finally {
      await restoreEachInOwnTry([
        async () => { await useAppStore.getState().updateSettings({ skipMismatchedOrientation: skipBefore }); },
      ]);
      // Round-42 #92: verify the orientation restore landed backend-side
      // (and locally) — no swallowing .catch on the verification.
      await vi.waitFor(async () => {
        const saved = await invoke<{ skipMismatchedOrientation: boolean }>('settings_get');
        expect(saved.skipMismatchedOrientation).toBe(skipBefore);
        expect(useAppStore.getState().settings!.skipMismatchedOrientation).toBe(skipBefore);
      });
    }
  });

  it('round-40 #37: SettingsView loadFailed + null settings shows Retry, and clicking it refreshes (settings land, body renders)', async () => {
    await act(async () => { render(<App />); });
    await screen.findByRole('button', { name: 'Details for Lo-fi Train Window' });
    const nav = screen.getByRole('navigation', { name: 'Studio views' });
    // Seed the failed-load shape: settings null + loadFailed true (the
    // zero-refs leg: NO existing test ever rendered this branch, so a
    // dead Retry button passed the whole suite). The mock backend is
    // healthy, so refreshAll must land real settings.
    await act(async () => {
      useAppStore.setState({ settings: null, loadFailed: true });
    });
    await act(async () => { fireEvent.click(within(nav).getByRole('button', { name: 'Settings' })); });
    await screen.findByRole('heading', { level: 2, name: HEADINGS.settings });
    expect(screen.getByText(/Could not load your settings/)).toBeTruthy();
    const retryBtn = screen.getByRole('button', { name: 'Retry' });
    expect(retryBtn).toBeTruthy();
    await act(async () => { fireEvent.click(retryBtn); });
    // The click must actually refresh: settings land from the backend,
    // loadFailed clears, and the real Settings body renders (not merely
    // the Retry branch disappearing behind a local state flip).
    await vi.waitFor(() => expect(useAppStore.getState().settings).not.toBeNull());
    expect(useAppStore.getState().loadFailed).toBe(false);
    expect(await BODY_MARKERS.settings()).toBeTruthy();
    expect(screen.queryByRole('button', { name: 'Retry' })).toBeNull();
    // Round-41 #28: RETRY-FAILED twin — clicking Retry when the load
    // rejects AGAIN must leave Retry (not a Loading strand): settings
    // stay null, loadFailed stays true, the error + Retry remain, and
    // no "Loading settings…" text strands the view. Stub refreshAll to
    // the failed-load shape (recorded, asserted after the click) — the
    // same store-action stubbing pattern this file uses elsewhere.
    const realRefreshAll = useAppStore.getState().refreshAll;
    let failedRetryAttempts = 0;
    try {
      await act(async () => { useAppStore.setState({ settings: null, loadFailed: true }); });
      await act(async () => {
        useAppStore.setState({
          refreshAll: async () => {
            failedRetryAttempts += 1;
            useAppStore.setState({ settings: null, loadFailed: true });
            throw new Error('settings load exploded again');
          },
        });
      });
      await act(async () => { fireEvent.click(screen.getByRole('button', { name: 'Retry' })); });
      await vi.waitFor(() => expect(failedRetryAttempts).toBe(1));
      expect(screen.getByRole('button', { name: 'Retry' })).toBeTruthy();
      expect(screen.getByText(/Could not load your settings/)).toBeTruthy();
      expect(screen.queryByText(/Loading settings/)).toBeNull();
      expect(useAppStore.getState().settings).toBeNull();
      expect(useAppStore.getState().loadFailed).toBe(true);
    } finally {
      await restoreEachInOwnTry([
        async () => { useAppStore.setState({ refreshAll: realRefreshAll }); },
      ]);
      // Round-48 #92: identity-verify the stub restore (the helper
      // swallows restore failures; a stranded stub would fail the
      // recovery leg below confusingly instead of here).
      expect(useAppStore.getState().refreshAll).toBe(realRefreshAll);
    }
    // Recovery: with the real refreshAll restored, Retry succeeds — the
    // failed twin above did not strand the view.
    await act(async () => { fireEvent.click(screen.getByRole('button', { name: 'Retry' })); });
    await vi.waitFor(() => expect(useAppStore.getState().settings).not.toBeNull());
    expect(useAppStore.getState().loadFailed).toBe(false);
    expect(screen.queryByRole('button', { name: 'Retry' })).toBeNull();
  });

  it('shows the offline queue only in Photography and filters Library by installed wallpaper types', async () => {
    await act(async () => { render(<App />); });
    await screen.findByRole('button', { name: 'Details for Lo-fi Train Window' });
    const { photoStatus, wallpapers } = useAppStore.getState();
    const queuedPhoto = photoStatus!.unusedQueue[0];
    // Round-40 #6: seed + VERIFY skipMismatchedOrientation backend-side
    // before the offline leg: the portrait exclusion below
    // (`portrait only` absent in Photography) only proves the
    // orientation filter when the backend-stored flag is actually true —
    // a leaked `false` from an earlier test would make that pin fail (or
    // float) independently of the leg under test. The settings_get
    // re-read proves the seeded value landed in the shared backend.
    await act(async () => { await useAppStore.getState().updateSettings({ skipMismatchedOrientation: true }); });
    await vi.waitFor(async () => {
      const saved = await invoke<{ skipMismatchedOrientation: boolean }>('settings_get');
      expect(saved.skipMismatchedOrientation).toBe(true);
    });
    expect(useAppStore.getState().settings!.skipMismatchedOrientation).toBe(true);
    await act(async () => {
      useAppStore.setState({
        wallpapers: wallpapers.filter((wallpaper) => wallpaper.type === 'video'),
        photoStatus: {
          ...photoStatus!,
          unusedQueue: [
            ...Array.from({ length: 8 }, (_, i) => ({ ...queuedPhoto, id: `offline-${i}`, albumSlug: 'offline-landscape', width: 6000, height: 4000 })),
            { ...queuedPhoto, id: 'portrait-offline', width: 4000, height: 6000, albumSlug: 'portrait-only' },
          ],
        },
      });
    });
    expect(screen.queryByText(/photos ready offline/)).toBeNull();
    expect(screen.queryByRole('img', { name: /offline.landscape/ })).toBeNull();
    expect(screen.getByRole('button', { name: 'Videos' })).toBeTruthy();
    expect(screen.queryByRole('button', { name: 'Scenes' })).toBeNull();
    expect(screen.queryByRole('button', { name: 'Web' })).toBeNull();

    // Chip PRESENCE (above, from the pre-filtered store) is not the filter
    // itself: restore the full library and DRIVE the Videos/Scenes chips,
    // asserting the grid predicate — every visible tile's type matches the
    // clicked chip, and the other type's tiles are gone.
    await act(async () => { useAppStore.setState({ wallpapers }); });
    const visibleTypes = () => tileEls().map((tile) => {
      const label = tile.getAttribute('aria-label') ?? '';
      return wallpapers.find((w) => label.startsWith(w.title))?.type ?? `unknown:${label}`;
    });
    await act(async () => { fireEvent.click(screen.getByRole('button', { name: 'Videos' })); });
    // Round-38 #7: wait for the TYPE predicate itself (non-empty AND every
    // visible tile is a video) — a bare length>0 wait satisfied instantly
    // on the pre-filter grid, leaving the every-type assert below racing
    // the filter landing.
    await vi.waitFor(() => {
      const types = visibleTypes();
      expect(types.length).toBeGreaterThan(0);
      expect(types.every((type) => type === 'video')).toBe(true);
    });
    expect(visibleTypes().every((type) => type === 'video')).toBe(true);
    expect(screen.getByRole('button', { name: 'Details for Lo-fi Train Window' })).toBeTruthy();
    expect(screen.queryByRole('button', { name: 'Details for Neon Rain City' })).toBeNull();
    await act(async () => { fireEvent.click(screen.getByRole('button', { name: 'Scenes' })); });
    await vi.waitFor(() => {
      const types = visibleTypes();
      expect(types.length).toBeGreaterThan(0);
      expect(types.every((type) => type === 'scene')).toBe(true);
    });
    expect(visibleTypes().every((type) => type === 'scene')).toBe(true);
    expect(screen.getByRole('button', { name: 'Details for Neon Rain City' })).toBeTruthy();
    expect(screen.queryByRole('button', { name: 'Details for Lo-fi Train Window' })).toBeNull();
    // Round-37 #6: the Web chip POSITIVE leg — Web was only asserted ABSENT
    // above (pre-filtered video-only store). In the FULL library the mock
    // carries a web wallpaper (Audio Orb Visualizer), so the Web button
    // must EXIST and DRIVING it must filter the grid to web tiles only.
    expect(wallpapers.some((w) => w.type === 'web')).toBe(true);
    expect(screen.getByRole('button', { name: 'Web' })).toBeTruthy();
    await act(async () => { fireEvent.click(screen.getByRole('button', { name: 'Web' })); });
    await vi.waitFor(() => {
      const types = visibleTypes();
      expect(types.length).toBeGreaterThan(0);
      expect(types.every((type) => type === 'web')).toBe(true);
    });
    expect(visibleTypes().every((type) => type === 'web')).toBe(true);
    expect(screen.getByRole('button', { name: 'Details for Audio Orb Visualizer' })).toBeTruthy();
    expect(screen.queryByRole('button', { name: 'Details for Neon Rain City' })).toBeNull();
    expect(screen.queryByRole('button', { name: 'Details for Lo-fi Train Window' })).toBeNull();
    // Round-41 #8: the Applications chip POSITIVE leg — mirror of the Web
    // leg above (previously Applications was only asserted present as a
    // tile under All, so a dead Applications chip/filter would pass).
    // In the FULL library the mock carries an application wallpaper
    // (Desktop Aquarium (EXE)), so the Applications button must EXIST and
    // DRIVING it must filter the grid to application tiles only.
    expect(wallpapers.some((w) => w.type === 'application')).toBe(true);
    expect(screen.getByRole('button', { name: 'Applications' })).toBeTruthy();
    await act(async () => { fireEvent.click(screen.getByRole('button', { name: 'Applications' })); });
    await vi.waitFor(() => {
      const types = visibleTypes();
      expect(types.length).toBeGreaterThan(0);
      expect(types.every((type) => type === 'application')).toBe(true);
    });
    expect(visibleTypes().every((type) => type === 'application')).toBe(true);
    expect(screen.getByRole('button', { name: 'Details for Desktop Aquarium (EXE)' })).toBeTruthy();
    expect(screen.queryByRole('button', { name: 'Details for Audio Orb Visualizer' })).toBeNull();
    expect(screen.queryByRole('button', { name: 'Details for Lo-fi Train Window' })).toBeNull();
    // Back to All so the Photography offline leg below starts unfiltered.
    // Round-27 #5: Lo-fi alone only proves we LEFT Scenes (Lo-fi is also
    // under Videos) — Neon (a scene, absent under Videos per :282 above)
    // present under All proves All ≠ Videos.
    await act(async () => { fireEvent.click(screen.getByRole('button', { name: 'All' })); });
    await vi.waitFor(() => {
      expect(screen.getByRole('button', { name: 'Details for Lo-fi Train Window' })).toBeTruthy();
      expect(screen.getByRole('button', { name: 'Details for Neon Rain City' })).toBeTruthy();
      // Round-40 #7: the WEB and APPLICATION tiles must be back under
      // All too (the video/scene pair above would also pass under a
      // narrowed "All" that silently dropped web/application types).
      expect(wallpapers.some((w) => w.type === 'web')).toBe(true);
      expect(wallpapers.some((w) => w.type === 'application')).toBe(true);
      expect(screen.getByRole('button', { name: 'Details for Audio Orb Visualizer' })).toBeTruthy();
      expect(screen.getByRole('button', { name: 'Details for Desktop Aquarium (EXE)' })).toBeTruthy();
    });

    fireEvent.click(screen.getByRole('button', { name: 'Photography' }));
    expect(await screen.findByText('8 photos ready offline')).toBeTruthy();
    expect(screen.getAllByRole('img', { name: 'offline landscape' })).toHaveLength(8);
    expect(screen.queryByRole('img', { name: 'portrait only' })).toBeNull();
    // Round-41 #9: orientation-flag FALSE twin — seed
    // skipMismatchedOrientation=false BACKEND-verified, then the portrait
    // member of the SAME 9-photo queue (8 landscape + 1 portrait) must
    // APPEAR (count 9 total: 8 landscape + portrait-only), proving the
    // true-leg exclusion above was the flag's filter and not a portrait
    // that never renders. Restore true afterwards so the shared backend
    // keeps the seeded-true baseline later tests assume.
    try {
      await act(async () => { await useAppStore.getState().updateSettings({ skipMismatchedOrientation: false }); });
      await vi.waitFor(async () => {
        const saved = await invoke<{ skipMismatchedOrientation: boolean }>('settings_get');
        expect(saved.skipMismatchedOrientation).toBe(false);
        expect(useAppStore.getState().settings!.skipMismatchedOrientation).toBe(false);
      });
      await vi.waitFor(() => {
        expect(screen.getAllByRole('img', { name: 'portrait only' })).toHaveLength(1);
        expect(screen.getAllByRole('img', { name: 'offline landscape' })).toHaveLength(8);
      });
      expect(screen.getByText('9 photos ready offline')).toBeTruthy();
      expect(screen.getAllByRole('img', { name: 'offline landscape' }).length
        + screen.getAllByRole('img', { name: 'portrait only' }).length).toBe(9);
    } finally {
      await restoreEachInOwnTry([
        async () => { await useAppStore.getState().updateSettings({ skipMismatchedOrientation: true }); },
      ]);
      // Round-42 #92: VERIFIED restore — the swallowing `.catch(() => {})`
      // is gone; a failed orientation restore now fails this test loudly
      // instead of leaking `false` into later tests' seeded-true baseline.
      await vi.waitFor(async () => {
        const saved = await invoke<{ skipMismatchedOrientation: boolean }>('settings_get');
        expect(saved.skipMismatchedOrientation).toBe(true);
        expect(useAppStore.getState().settings!.skipMismatchedOrientation).toBe(true);
      });
    }
  });

  it('applies the inspected wallpaper and keeps Studio and tray pause controls in sync', async () => {
    const studio = await act(async () => render(<App />));
    const tray = await act(async () => render(<TrayApp />));
    const studioUi = within(studio.container);
    const trayUi = within(tray.container);
    const current = useAppStore.getState().monitors[0].activeSource;
    try {
      fireEvent.click(studioUi.getByRole('button', { name: 'Details for Neon Rain City' }));
      const drawer = within(studioUi.getByRole('complementary', { name: 'Wallpaper details' }));
      await act(async () => { fireEvent.click(drawer.getByRole('button', { name: 'Set as wallpaper' })); });
      expect(drawer.getByText('Current on this display')).toBeTruthy();

      // Round-38 #9: seed DISPLAY-2 UNPAUSED backend-side and WAIT for it
      // landed BEFORE driving Studio's Pause — the DISPLAY-2 pin below
      // (pause must be DISPLAY-1 only) is only meaningful against a
      // verified-unpaused DISPLAY-2 baseline; an unseeded shared-backend
      // paused flag would make that pin fail (or float) independently of
      // the click under test.
      await act(async () => { await useAppStore.getState().setPlaybackPaused(false, 'DISPLAY-2'); });
      await vi.waitFor(async () => {
        const seededMonitors = await invoke<Array<{ monitorId: string; userPaused: boolean }>>('monitors_list');
        expect(seededMonitors.find((m) => m.monitorId === 'DISPLAY-2')?.userPaused).toBe(false);
      });
      // Round-39 #9: seed DISPLAY-1 UNPAUSED backend-side too, verified
      // landed BEFORE the Pause click — the backend-paused pin after the
      // click is only meaningful against a verified-unpaused DISPLAY-1
      // baseline (a leaked paused flag from an earlier test would make
      // the pin pass without the click doing anything).
      await act(async () => { await useAppStore.getState().setPlaybackPaused(false, 'DISPLAY-1'); });
      await vi.waitFor(async () => {
        const seededMonitors = await invoke<Array<{ monitorId: string; userPaused: boolean }>>('monitors_list');
        expect(seededMonitors.find((m) => m.monitorId === 'DISPLAY-1')?.userPaused).toBe(false);
      });
      // Drive Studio's own Pause button while BOTH windows are mounted: it
      // must reach the backend (playback_set_paused) — proven by the
      // backend monitor list flipping to paused (only that invoke changes
      // backend state), with tray and Studio both following.
      await act(async () => { fireEvent.click(studioUi.getByRole('button', { name: 'Pause' })); });
      await vi.waitFor(async () => {
        const backendMonitors = await invoke<Array<{ monitorId: string; userPaused: boolean }>>('monitors_list');
        expect(backendMonitors.find((m) => m.monitorId === 'DISPLAY-1')?.userPaused).toBe(true);
        // Studio Pause must be DISPLAY-1 ONLY: a pause-all regression
        // (dropped monitorId) would flip DISPLAY-2 as well and pass a
        // DISPLAY-1-only pin — assert the second display stays unpaused.
        expect(backendMonitors.find((m) => m.monitorId === 'DISPLAY-2')?.userPaused).toBe(false);
      });
      expect(trayUi.getByRole('button', { name: 'Resume this display' })).toBeTruthy();
      expect(studioUi.getByRole('button', { name: 'Resume' })).toBeTruthy();

      // Cross-window pause sync. The store is a module singleton, so Studio
      // and tray share one in this realm and a click in one updating the
      // other would prove nothing about the event path a real second
      // webview relies on. Drop Studio, reset the pause flag to its
      // pre-event state, then deliver the backend's pause-changed event
      // through emit() (the broadcast every Tauri webview receives) and
      // assert the tray follows it.
      await act(async () => { studio.unmount(); });
      await act(async () => {
        useAppStore.setState((s) => ({ monitors: s.monitors.map((m) => (m.monitorId === 'DISPLAY-1' ? { ...m, userPaused: false } : m)) }));
      });
      expect(trayUi.getByRole('button', { name: 'Pause this display' })).toBeTruthy();
      await act(async () => { await emit('playback://pause-changed', { monitorId: 'DISPLAY-1', paused: true }); });
      expect(trayUi.getByRole('button', { name: 'Resume this display' })).toBeTruthy();
      expect(useAppStore.getState().monitors[1].userPaused).toBe(false);
      // Round-41 #10: pause-changed FALSE-direction emit leg (the leg
      // above is true-only; a handler that only ever pauses would pass
      // it). Seed DISPLAY-2 LOCALLY paused (distinct from DISPLAY-1) so
      // the emit's DISPLAY-1 isolation is observable: emitting
      // paused:false for DISPLAY-1 must unpause DISPLAY-1 while
      // DISPLAY-2 stays paused. Then re-emit paused:true for DISPLAY-1
      // to restore the pre-state the tray-Resume journey below drives.
      await act(async () => {
        useAppStore.setState((s) => ({ monitors: s.monitors.map((m) => (m.monitorId === 'DISPLAY-2' ? { ...m, userPaused: true } : m)) }));
      });
      await act(async () => { await emit('playback://pause-changed', { monitorId: 'DISPLAY-1', paused: false }); });
      expect(trayUi.getByRole('button', { name: 'Pause this display' })).toBeTruthy();
      expect(useAppStore.getState().monitors.find((m) => m.monitorId === 'DISPLAY-1')?.userPaused).toBe(false);
      // DISPLAY-2 isolation: untouched by DISPLAY-1's unpause emit.
      expect(useAppStore.getState().monitors.find((m) => m.monitorId === 'DISPLAY-2')?.userPaused).toBe(true);
      await act(async () => { await emit('playback://pause-changed', { monitorId: 'DISPLAY-1', paused: true }); });
      expect(trayUi.getByRole('button', { name: 'Resume this display' })).toBeTruthy();
      expect(useAppStore.getState().monitors.find((m) => m.monitorId === 'DISPLAY-1')?.userPaused).toBe(true);
      expect(useAppStore.getState().monitors.find((m) => m.monitorId === 'DISPLAY-2')?.userPaused).toBe(true);
      // Round-31 #5: seed DISPLAY-2 PAUSED in the backend before the tray
      // resume, so a resume-all regression (dropped monitorId) would flip
      // it too and fail the backend still-paused pin below — with
      // DISPLAY-2 unpaused, that regression passed the tray-only assert.
      await act(async () => { await useAppStore.getState().setPlaybackPaused(true, 'DISPLAY-2'); });
      await vi.waitFor(async () => {
        const seeded = await invoke<Array<{ monitorId: string; userPaused: boolean }>>('monitors_list');
        expect(seeded.find((m) => m.monitorId === 'DISPLAY-2')?.userPaused).toBe(true);
      });
      await act(async () => { fireEvent.click(trayUi.getByRole('button', { name: 'Resume this display' })); });
      expect(trayUi.getByRole('button', { name: 'Pause this display' })).toBeTruthy();
      // DISPLAY-1 resumed in the BACKEND; DISPLAY-2 stays paused there.
      await vi.waitFor(async () => {
        const backendMonitors = await invoke<Array<{ monitorId: string; userPaused: boolean }>>('monitors_list');
        expect(backendMonitors.find((m) => m.monitorId === 'DISPLAY-1')?.userPaused).toBe(false);
        expect(backendMonitors.find((m) => m.monitorId === 'DISPLAY-2')?.userPaused).toBe(true);
      });
    } finally {
      // Independent cleanup ops: a throwing pause-reset must not skip the
      // source restore (and vice versa), or the shared backend leaks the
      // paused flag / applied wallpaper into later tests.
      const cleanupOp = async (op: () => Promise<void>) => {
        try { await act(async () => { await op(); }); } catch { /* keep cleaning up the rest */ }
      };
      await cleanupOp(async () => { await useAppStore.getState().setPlaybackPaused(false, 'DISPLAY-1'); });
      // Reset DISPLAY-2 too: if the pause-all regression above ever lands,
      // the finally must not leak its paused flag into later tests by
      // resetting only the display the (correct) code paused.
      await cleanupOp(async () => { await useAppStore.getState().setPlaybackPaused(false, 'DISPLAY-2'); });
      await cleanupOp(async () => { await useAppStore.getState().applyMonitorSource('DISPLAY-1', current); });
      // Round-44 #92: VERIFIED restore — backend paused flags AND the
      // DISPLAY-1 source are back to their pre-test state, or fail
      // loudly instead of leaking paused/applied state onward.
      await vi.waitFor(async () => {
        const restored = await invoke<Array<{ monitorId: string; userPaused: boolean; activeSource: unknown }>>('monitors_list');
        expect(restored.find((m) => m.monitorId === 'DISPLAY-1')?.userPaused).toBe(false);
        expect(restored.find((m) => m.monitorId === 'DISPLAY-2')?.userPaused).toBe(false);
        expect(restored.find((m) => m.monitorId === 'DISPLAY-1')?.activeSource).toEqual(current);
      });
    }
  });

  it('rotates to the next photo through the mock backend', async () => {
    await act(async () => {
      render(<App />);
    });
    await screen.findByRole('combobox', { name: 'Active display' });
    // Capture the on-screen photo + its favorite state up front: the shared
    // preview backend persists across tests in this file, so finally must
    // put THIS photo back on screen (not merely stop asserting) and restore
    // its original favorite flag, whatever failed above.
    const beforePhoto = useAppStore.getState().photoStatus!.currentPhotoByMonitor['DISPLAY-1']!;
    const wasFavorite = (useAppStore.getState().photoStatus!.favoritePhotos ?? []).some((p) => p.id === beforePhoto.id);
    // Round-30 #6: DISPLAY-2's ORIGINAL source/photo captured before this
    // leg seeds it as photo_api (below) — with DISPLAY-2 left on its
    // seeded workshop source, an unchanged-photo pin would be vacuous
    // (rotate-all only targets photo_api monitors). finally restores it.
    const display2SourceBefore = useAppStore.getState().monitors.find((m) => m.monitorId === 'DISPLAY-2')?.activeSource;
    const display2SourceBeforeCopy = display2SourceBefore ? { ...display2SourceBefore } : undefined;
    const beforeDisplay2 = useAppStore.getState().photoStatus!.currentPhotoByMonitor['DISPLAY-2'];
    const display2WasFavorite = beforeDisplay2
      ? (useAppStore.getState().photoStatus!.favoritePhotos ?? []).some((fav) => fav.id === beforeDisplay2.id)
      : false;
    try {
      // Seed DISPLAY-2 as photo_api in the BACKEND (local-only setState
      // would leave rotate-all's backend target list untouched), then
      // capture its seeded on-screen photo for the unchanged pin below.
      await act(async () => {
        await useAppStore.getState().applyMonitorSource('DISPLAY-2', { kind: 'photo_api' });
      });
      await vi.waitFor(async () => {
        const backendMonitors = await invoke<Array<{ monitorId: string; activeSource: { kind: string } }>>('monitors_list');
        expect(backendMonitors.find((m) => m.monitorId === 'DISPLAY-2')?.activeSource.kind).toBe('photo_api');
        expect(useAppStore.getState().photoStatus!.currentPhotoByMonitor['DISPLAY-2']).toBeTruthy();
      });
      const seededDisplay2Id = useAppStore.getState().photoStatus!.currentPhotoByMonitor['DISPLAY-2']!.id;
      // Capture AFTER the DISPLAY-2 seeding: applying photo_api there
      // shows a photo and bumps historyCount itself, so the Next pin is
      // relative to the post-seed count.
      const historyBeforeNext = useAppStore.getState().photoStatus!.historyCount;
      await act(async () => {
        fireEvent.click(screen.getByRole('button', { name: /^Next/ }));
      });
      await vi.waitFor(() => expect(useAppStore.getState().photoStatus!.historyCount).toBe(historyBeforeNext + 1));
      // Round-30 #6: DISPLAY-1 actually MOVED (not just the history
      // counter) and DISPLAY-2 — seeded photo_api above, so a rotate-all
      // regression WOULD have moved it — kept its seeded photo.
      // Round-40 #4: non-null + explicit expected-new-photo equality —
      // `?.id !== before` alone also passes when the current photo went
      // NULL (undefined !== id). Wait for a non-null current photo whose
      // id differs, then pin it to the BACKEND's expected new photo
      // (photo_get_status) by explicit id, not merely "not the old one".
      await vi.waitFor(() => {
        const moved = useAppStore.getState().photoStatus!.currentPhotoByMonitor['DISPLAY-1'];
        expect(moved).not.toBeNull();
        expect(moved!.id).not.toBe(beforePhoto.id);
      });
      const backendStatus = await invoke<{ currentPhotoByMonitor: Record<string, { id: string }> }>('photo_get_status');
      const expectedNewPhoto = backendStatus.currentPhotoByMonitor['DISPLAY-1'];
      expect(expectedNewPhoto).toBeTruthy();
      expect(expectedNewPhoto.id).not.toBe(beforePhoto.id);
      expect(useAppStore.getState().photoStatus!.currentPhotoByMonitor['DISPLAY-1'])
        .toEqual(expect.objectContaining({ id: expectedNewPhoto.id }));
      expect(useAppStore.getState().monitors.find((m) => m.monitorId === 'DISPLAY-2')?.activeSource.kind).toBe('photo_api');
      expect(useAppStore.getState().photoStatus!.currentPhotoByMonitor['DISPLAY-2']?.id).toBe(seededDisplay2Id);
    } finally {
      const cleanupOp = async (op: () => Promise<void>) => {
        try { await act(async () => { await op(); }); } catch { /* keep cleaning up the rest */ }
      };
      // Favorite (so it can be applied), apply it back, then restore its
      // original favorite flag — each step independent.
      await cleanupOp(async () => { await invoke('photo_set_favorite', { photoId: beforePhoto.id, favorite: true }); });
      await cleanupOp(async () => { await invoke('photo_apply_favorite', { monitorId: 'DISPLAY-1', photoId: beforePhoto.id }); });
      await cleanupOp(async () => { await invoke('photo_set_favorite', { photoId: beforePhoto.id, favorite: wasFavorite }); });
      // Round-30 #6: restore DISPLAY-2 as well (seeded photo_api above):
      // when its ORIGINAL source was photo_api, favorite→apply→restore-flag
      // puts its original photo back; otherwise restore only the flag,
      // then the original source via the real apply path.
      if (display2SourceBeforeCopy?.kind === 'photo_api') {
        if (beforeDisplay2) {
          await cleanupOp(async () => { await invoke('photo_set_favorite', { photoId: beforeDisplay2.id, favorite: true }); });
          await cleanupOp(async () => { await invoke('photo_apply_favorite', { monitorId: 'DISPLAY-2', photoId: beforeDisplay2.id }); });
          await cleanupOp(async () => { await invoke('photo_set_favorite', { photoId: beforeDisplay2.id, favorite: display2WasFavorite }); });
        }
      } else {
        if (beforeDisplay2) {
          await cleanupOp(async () => { await invoke('photo_set_favorite', { photoId: beforeDisplay2.id, favorite: display2WasFavorite }); });
        }
        if (display2SourceBeforeCopy) {
          await cleanupOp(async () => { await useAppStore.getState().applyMonitorSource('DISPLAY-2', display2SourceBeforeCopy).catch(() => {}); });
        }
      }
      // Round-44 #92: VERIFIED restore — the backend must show the
      // original photo back on DISPLAY-1 (and its original favorite
      // flag), with DISPLAY-2's source/photo restored too, or fail
      // loudly instead of leaking the rotated state onward.
      await vi.waitFor(async () => {
        const restoredStatus = await invoke<{
          currentPhotoByMonitor: Record<string, { id: string } | null>;
          favoritePhotos: Array<{ id: string }>;
        }>('photo_get_status');
        expect(restoredStatus.currentPhotoByMonitor['DISPLAY-1']?.id).toBe(beforePhoto.id);
        expect(restoredStatus.favoritePhotos.some((p) => p.id === beforePhoto.id)).toBe(wasFavorite);
        // Round-45 #92: DISPLAY-2 favorite-flag verify (both branches) —
        // the restore above re-settles beforeDisplay2's flag in every
        // branch, so the backend flag must read display2WasFavorite
        // again, not merely the photo/source.
        if (beforeDisplay2) {
          expect(restoredStatus.favoritePhotos.some((p) => p.id === beforeDisplay2.id)).toBe(display2WasFavorite);
        }
        if (display2SourceBeforeCopy?.kind === 'photo_api') {
          expect(restoredStatus.currentPhotoByMonitor['DISPLAY-2']?.id).toBe(beforeDisplay2?.id);
        } else if (display2SourceBeforeCopy) {
          const restoredMonitors = await invoke<Array<{ monitorId: string; activeSource: unknown }>>('monitors_list');
          expect(restoredMonitors.find((m) => m.monitorId === 'DISPLAY-2')?.activeSource).toEqual(display2SourceBeforeCopy);
          // Falsy-photo branch: DISPLAY-2 originally showed NO photo
          // (workshop/none source) — restoring that source must leave
          // no current photo behind from the seeded photo_api leg.
          if (!beforeDisplay2) {
            expect(restoredStatus.currentPhotoByMonitor['DISPLAY-2']?.id).toBeUndefined();
          }
        }
      });
    }
  });

  it('shows a saved photo after rotation and reapplies it from Photography favorites', async () => {
    await act(async () => { render(<App />); });
    const before = useAppStore.getState().photoStatus!.currentPhotoByMonitor['DISPLAY-1']!;
    // Snapshot the OTHER pre-existing favorites before the clearing loop
    // below: finally must restore them too, not just the current photo.
    const otherFavoriteIds = (useAppStore.getState().photoStatus!.favoritePhotos ?? [])
      .filter((fav) => fav.id !== before.id).map((fav) => fav.id);
    // The seed photo may itself already be a favorite (the sample current
    // photo is): capture that BEFORE the clearing loop, because finally
    // must restore the seed favorite correctly — unconditionally
    // un-favoriting `before` would strip a pre-existing favorite the test
    // never added, changing the shared backend's seed for later tests.
    const beforeWasFavorite = (useAppStore.getState().photoStatus!.favoritePhotos ?? [])
      .some((fav) => fav.id === before.id);
    // Round-27 #6: DISPLAY-2's on-screen photo at start — the Next below
    // rotates DISPLAY-1 only, so DISPLAY-2 must be unchanged after it, and
    // finally must restore BOTH displays (not just DISPLAY-1).
    const beforeDisplay2 = useAppStore.getState().photoStatus!.currentPhotoByMonitor['DISPLAY-2'];
    const display2WasFavorite = beforeDisplay2
      ? (useAppStore.getState().photoStatus!.favoritePhotos ?? []).some((fav) => fav.id === beforeDisplay2.id)
      : false;
    // Round-28 #1: DISPLAY-2's ORIGINAL source, captured before this leg
    // seeds it as photo_api (below) so a dropped-monitorId rotate-all
    // regression would actually move it — with DISPLAY-2 left on its
    // seeded workshop source the unchanged pin was vacuous (rotate-all
    // only targets photo_api monitors). finally restores this source.
    const display2SourceBefore = useAppStore.getState().monitors.find((m) => m.monitorId === 'DISPLAY-2')?.activeSource;
    const display2SourceBeforeCopy = display2SourceBefore ? { ...display2SourceBefore } : undefined;
    // The favorite + rotation this test performs hit the shared preview
    // backend: whatever failed below, finally restores the photo's
    // original favorite flag, puts it back on screen, and restores the
    // other cleared favorites, so later tests see the seed state.
    try {
    // Round-28 #1: seed DISPLAY-2 as a photo_api monitor in the BACKEND
    // (local-only setState would leave rotate-all's backend target list
    // untouched and the pin vacuous again), then capture its seeded
    // on-screen photo — the unchanged assert below keys on this id and
    // on the backend source kind, so a seeding failure fails loudly
    // instead of passing silently.
    await act(async () => {
      await useAppStore.getState().applyMonitorSource('DISPLAY-2', { kind: 'photo_api' });
    });
    // Round-39 #8: the LOCAL landed photo is waited for INSIDE the same
    // waitFor (like the rotate twin above) — the backend kind can flip
    // before the local photoStatus landing, and the capture below would
    // race it (truthy-assert outside the wait flakily fails or, worse,
    // captures a stale pre-seed photo id).
    await vi.waitFor(async () => {
      const backendMonitors = await invoke<Array<{ monitorId: string; activeSource: { kind: string } }>>('monitors_list');
      expect(backendMonitors.find((m) => m.monitorId === 'DISPLAY-2')?.activeSource.kind).toBe('photo_api');
      expect(useAppStore.getState().photoStatus!.currentPhotoByMonitor['DISPLAY-2']).toBeTruthy();
    });
    const seededDisplay2 = useAppStore.getState().photoStatus!.currentPhotoByMonitor['DISPLAY-2'];
    expect(seededDisplay2).toBeTruthy();
    const seededDisplay2Id = seededDisplay2!.id;
    await act(async () => {
      // Clear any pre-existing sample favorites first: the shared preview
      // backend persists across tests in this file, and leftover favorites
      // from the same album would make the singular alt lookup below
      // ambiguous. This test favorites exactly one photo (the current one).
      for (const fav of useAppStore.getState().photoStatus!.favoritePhotos ?? []) {
        if (fav.id !== before.id) await invoke('photo_set_favorite', { photoId: fav.id, favorite: false });
      }
      await invoke('photo_set_favorite', { photoId: before.id, favorite: true });
      await invoke('photo_rotate_next', { monitorId: 'DISPLAY-1' });
      fireEvent.click(screen.getByRole('button', { name: 'Photography' }));
    });
    const favorites = await screen.findByRole('region', { name: /^Favorites/ });
    // Independent literals (not derived from the store's albumTitles map).
    // The shared preview backend rotates across tests in this file, so which
    // album the current photo belongs to depends on how many rotations ran
    // before this test; the map therefore literally covers every sample
    // album (backend-sent titles, verified against the rendered alt text).
    // Per-slug literal map: an unexpected slug fails here outright instead
    // of silently borrowing another album's name through a binary fallback.
    const expectedAltBySlug: Record<string, string> = {
      'mt-rainier-astro': 'Mt. Rainier Milky Way',
      'bald-mountain-11-1': 'Bald Mountain 11/1',
      'cape-horn-11-7': 'Cape Horn 11/7',
      'seattle-street-night': 'Seattle Street Night',
      'husky-stadium-sports': 'Husky Stadium',
    };
    expect(expectedAltBySlug).toHaveProperty(before.albumSlug);
    const expectedAlt = expectedAltBySlug[before.albumSlug];
    const preview = within(favorites).getByRole('img', { name: expectedAlt });
    const tile = within(preview.closest('article')!);
    const applyBtn = tile.getByRole('button', { name: /Apply favorite photo/ }) as HTMLButtonElement;
    // Pre-apply pin: the tile offers 'Apply' and is enabled — the post-apply
    // asserts below are only meaningful against this baseline (the aria-label
    // alone is invariant across the apply).
    expect(applyBtn.textContent).toBe('Apply');
    expect(applyBtn.disabled).toBe(false);
    await act(async () => { fireEvent.click(applyBtn); });
    expect(useAppStore.getState().photoStatus!.currentPhotoByMonitor['DISPLAY-1']?.id).toBe(before.id);
    // Post-apply: the SAME button now reads 'Current' and is disabled (it is
    // disabled exactly when currentPhoto.id === photo.id) — deleting the
    // text/disabled flip while keeping the aria-label would fail here.
    const appliedBtn = tile.getByRole('button', { name: /Apply favorite photo/ }) as HTMLButtonElement;
    expect(appliedBtn.textContent).toBe('Current');
    expect(appliedBtn.disabled).toBe(true);
    await act(async () => { fireEvent.click(within(document.querySelector('.view-content') as HTMLElement).getByRole('button', { name: 'Next photo' })); });
    // Round-40 #4 (twin): non-null distinct current photo, pinned by
    // explicit id to the backend's expected new photo — `?.id !== before`
    // alone passed vacuously on a null current photo.
    await vi.waitFor(() => {
      const moved = useAppStore.getState().photoStatus!.currentPhotoByMonitor['DISPLAY-1'];
      expect(moved).not.toBeNull();
      expect(moved!.id).not.toBe(before.id);
    });
    const backendStatusAfterNext = await invoke<{ currentPhotoByMonitor: Record<string, { id: string }> }>('photo_get_status');
    const expectedNewAfterNext = backendStatusAfterNext.currentPhotoByMonitor['DISPLAY-1'];
    expect(expectedNewAfterNext).toBeTruthy();
    expect(expectedNewAfterNext.id).not.toBe(before.id);
    expect(useAppStore.getState().photoStatus!.currentPhotoByMonitor['DISPLAY-1'])
      .toEqual(expect.objectContaining({ id: expectedNewAfterNext.id }));
    // DISPLAY-2 unchanged by DISPLAY-1's Next (a rotate-all regression
    // would move both and pass the DISPLAY-1-only pin above). Seeded
    // photo_api above, so rotate-all WOULD have moved it: assert the
    // seeded source kind and photo id unconditionally (round-28 #1).
    expect(useAppStore.getState().monitors.find((m) => m.monitorId === 'DISPLAY-2')?.activeSource.kind).toBe('photo_api');
    expect(useAppStore.getState().photoStatus!.currentPhotoByMonitor['DISPLAY-2']?.id).toBe(seededDisplay2Id);
    } finally {
      await act(async () => {
        // Re-apply the pre-test photo (it must still be a favorite to apply),
        // then restore its ORIGINAL favorite flag: kept favorite when it
        // was one at seed, removed only when this test added it.
        await invoke('photo_set_favorite', { photoId: before.id, favorite: true }).catch(() => {});
        await invoke('photo_apply_favorite', { monitorId: 'DISPLAY-1', photoId: before.id }).catch(() => {});
        await invoke('photo_set_favorite', { photoId: before.id, favorite: beforeWasFavorite }).catch(() => {});
        // Restore DISPLAY-2 too (round-27 #6, adjusted round-28 #1 for
        // the photo_api seeding): when its ORIGINAL source was photo_api,
        // the same favorite→apply→restore-flag sequence puts its original
        // photo back. When it was NOT (the seeded case here), applying a
        // favorite would flip its source back to photo_api — so restore
        // only the favorite flag, then restore the original source via
        // the real apply path (each step guarded independently).
        if (display2SourceBeforeCopy?.kind === 'photo_api') {
          if (beforeDisplay2) {
            await invoke('photo_set_favorite', { photoId: beforeDisplay2.id, favorite: true }).catch(() => {});
            await invoke('photo_apply_favorite', { monitorId: 'DISPLAY-2', photoId: beforeDisplay2.id }).catch(() => {});
            await invoke('photo_set_favorite', { photoId: beforeDisplay2.id, favorite: display2WasFavorite }).catch(() => {});
          }
        } else {
          if (beforeDisplay2) {
            await invoke('photo_set_favorite', { photoId: beforeDisplay2.id, favorite: display2WasFavorite }).catch(() => {});
          }
          if (display2SourceBeforeCopy) {
            await useAppStore.getState().applyMonitorSource('DISPLAY-2', display2SourceBeforeCopy).catch(() => {});
          }
        }
        // Restore the other favorites cleared at the top of this test, each
        // guarded so one failure cannot skip the rest. (`before` itself is
        // in the restore set exactly when beforeWasFavorite, handled above.)
        for (const id of otherFavoriteIds) {
          await invoke('photo_set_favorite', { photoId: id, favorite: true }).catch(() => {});
        }
      });
      // Round-42 #92: VERIFY the photo restores against the backend (the
      // per-step .catch restores above may swallow, but a failed restore
      // must not silently leak into later tests): the pre-test photo is
      // back on DISPLAY-1 with its original favorite flag, DISPLAY-2 is
      // back on its original source/photo, and the other favorites stand.
      const restoredStatus = await invoke<{ currentPhotoByMonitor: Record<string, { id: string } | null>; favoritePhotos: Array<{ id: string }> }>('photo_get_status');
      expect(restoredStatus.currentPhotoByMonitor['DISPLAY-1']?.id).toBe(before.id);
      expect(restoredStatus.favoritePhotos.some((f) => f.id === before.id)).toBe(beforeWasFavorite);
      for (const id of otherFavoriteIds) {
        expect(restoredStatus.favoritePhotos.some((f) => f.id === id)).toBe(true);
      }
      if (display2SourceBeforeCopy?.kind === 'photo_api' && beforeDisplay2) {
        expect(restoredStatus.currentPhotoByMonitor['DISPLAY-2']?.id).toBe(beforeDisplay2.id);
      }
      // Round-45 #92: DISPLAY-2 favorite-flag verify + falsy branches —
      // the flag restore above runs in every branch when a photo
      // existed; the falsy-photo branch must leave no current photo
      // (only the restored source), and the falsy-source branch must
      // at least leave DISPLAY-2 present on its seeded source kind.
      if (beforeDisplay2) {
        expect(restoredStatus.favoritePhotos.some((f) => f.id === beforeDisplay2.id)).toBe(display2WasFavorite);
      }
      const restoredMonitors = await invoke<Array<{ monitorId: string; activeSource: { kind: string; playlistId?: string } }>>('monitors_list');
      if (display2SourceBeforeCopy && display2SourceBeforeCopy.kind !== 'photo_api') {
        expect(restoredMonitors.find((m) => m.monitorId === 'DISPLAY-2')?.activeSource).toEqual(display2SourceBeforeCopy);
        if (!beforeDisplay2) {
          expect(restoredStatus.currentPhotoByMonitor['DISPLAY-2']?.id).toBeUndefined();
        }
      } else if (display2SourceBeforeCopy?.kind === 'photo_api' && !beforeDisplay2) {
        expect(restoredMonitors.find((m) => m.monitorId === 'DISPLAY-2')?.activeSource.kind).toBe('photo_api');
      }
    }
  });
});

describe('Tray popover', () => {
  it('renders current wallpaper, controls and cache size', async () => {
    const view = render(<TrayApp />);
    expect(await screen.findByRole('button', { name: 'Next photo' })).toBeTruthy();
    expect(screen.queryByText('Current Wallpaper')).toBeNull();
    expect(screen.queryByText('GPU Transition')).toBeNull();
    expect(view.container.querySelector('.tray-wallpaper-preview img')).toBeTruthy();
    expect(await screen.findByText(/MB cached$/)).toBeTruthy();
    expect(screen.queryByText(/photos? ready offline/)).toBeNull();
    expect(screen.queryByRole('textbox')).toBeNull();
    // Round-30 #8: EXACT tray favorite label — '☆ Favorite' (not
    // favorited) vs '★ Favorited' are distinct states; the old /Favorite/
    // name regex matched either, so swapped labels would have passed.
    // The expected label is derived from the store's isFavorite flag for
    // the tray's active monitor photo, then both labels are pinned by
    // toggling (and toggling back to restore the shared backend flag).
    const trayState = useAppStore.getState();
    const trayActive = trayState.monitors.find((m) => m.monitorId === trayState.selectedMonitorId) ?? trayState.monitors[0];
    const trayPhoto = trayState.photoStatus!.currentPhotoByMonitor[trayActive.monitorId]!;
    const favBtn = screen.getByRole('button', { name: /Favorite/ });
    const favLabel = trayPhoto.isFavorite ? '★ Favorited' : '☆ Favorite';
    const otherFavLabel = trayPhoto.isFavorite ? '☆ Favorite' : '★ Favorited';
    expect(favBtn.textContent).toBe(favLabel);
    // Round-36 #11: restore keys on the BACKEND flag (photo_get_status),
    // never on the button's label text — a stale/unrendered label would
    // make a label-keyed restore click (and flip the shared backend flag
    // the WRONG way) while the backend already holds the original state.
    const backendFavoriteFlag = async (): Promise<boolean> => {
      const s = await invoke<{ favoritePhotos?: Array<{ id: string }>; currentPhotoByMonitor?: Record<string, { isFavorite?: boolean }> }>('photo_get_status');
      return (s.favoritePhotos?.some((p) => p.id === trayPhoto.id) ?? false)
        || s.currentPhotoByMonitor?.[trayActive.monitorId]?.isFavorite === true;
    };
    const restoreFavoriteByBackend = async () => {
      try {
        if ((await backendFavoriteFlag()) !== trayPhoto.isFavorite) {
          await act(async () => { fireEvent.click(screen.getByRole('button', { name: /Favorite/ })); });
          await vi.waitFor(async () => expect(await backendFavoriteFlag()).toBe(trayPhoto.isFavorite));
        }
      } catch { /* best-effort restore only — never mask the real failure */ }
    };
    // Round-34: the toggle-back restore runs in a finally — the favorite
    // flag lives in the SHARED mock backend, so a failed intermediate
    // assert must not leak the flipped flag into later tests.
    try {
      await act(async () => { fireEvent.click(favBtn); });
      await vi.waitFor(() => expect(screen.getByRole('button', { name: /Favorite/ }).textContent).toBe(otherFavLabel));
      await act(async () => { fireEvent.click(screen.getByRole('button', { name: /Favorite/ })); });
      await vi.waitFor(() => expect(screen.getByRole('button', { name: /Favorite/ }).textContent).toBe(favLabel));
      // Round-36 #11 leg — STALE LABEL: corrupt the DOM label to the OTHER
      // state's text while the backend flag already holds the ORIGINAL
      // state. The backend-keyed restore must NOT click (a label-keyed
      // restore would see a mismatch and flip the backend flag wrongly);
      // the backend flag is unchanged afterwards and the stale text
      // remains (proof no click/re-render corrected it).
      expect(await backendFavoriteFlag()).toBe(trayPhoto.isFavorite);
      const staleBtn = screen.getByRole('button', { name: /Favorite/ });
      staleBtn.textContent = otherFavLabel;
      expect(staleBtn.textContent).toBe(otherFavLabel);
      await restoreFavoriteByBackend();
      expect(await backendFavoriteFlag()).toBe(trayPhoto.isFavorite);
      expect(screen.getByRole('button', { name: /Favorite/ }).textContent).toBe(otherFavLabel);
    } finally {
      await restoreFavoriteByBackend();
      // Round-45 #92: tray-favorite finally BACKEND assert — the restore
      // above is best-effort (swallows its own errors), so pin the
      // backend flag directly after it: a swallowed restore failure
      // must fail loudly here instead of leaking the flipped flag.
      expect(await backendFavoriteFlag()).toBe(trayPhoto.isFavorite);
    }
  });

  it('Tray Next photo (canRotate) click leg: playbackNext fires for the selected display, the photo advances backend-side, and the busy mark clears when the item changes', async () => {
    const tray = await act(async () => render(<TrayApp />));
    const trayUi = within(tray.container);
    await trayUi.findByRole('button', { name: 'Next photo' });
    const realNext = useAppStore.getState().playbackNext;
    const nextSpy = vi.fn(async (monitorId: string) => realNext(monitorId));
    await act(async () => { useAppStore.setState({ playbackNext: nextSpy }); });
    await vi.waitFor(() => expect(useAppStore.getState().photoStatus!.currentPhotoByMonitor['DISPLAY-1']).toBeTruthy());
    const beforePhoto = useAppStore.getState().photoStatus!.currentPhotoByMonitor['DISPLAY-1']!;
    const wasFavorite = (useAppStore.getState().photoStatus!.favoritePhotos ?? []).some((p) => p.id === beforePhoto.id);
    try {
      await act(async () => { fireEvent.click(trayUi.getByRole('button', { name: 'Next photo' })); });
      await vi.waitFor(() => expect(nextSpy).toHaveBeenCalledTimes(1));
      expect(nextSpy).toHaveBeenCalledWith('DISPLAY-1');
      // The advance landed: a DIFFERENT photo is on screen, in the
      // store AND the backend, and the switching mark cleared (the
      // button is enabled 'Next photo' again, not stuck on 'Loading…').
      await vi.waitFor(() => {
        const moved = useAppStore.getState().photoStatus!.currentPhotoByMonitor['DISPLAY-1'];
        expect(moved).toBeTruthy();
        expect(moved!.id).not.toBe(beforePhoto.id);
      });
      const backendStatus = await invoke<{ currentPhotoByMonitor: Record<string, { id: string } | null> }>('photo_get_status');
      expect(backendStatus.currentPhotoByMonitor['DISPLAY-1']?.id)
        .toBe(useAppStore.getState().photoStatus!.currentPhotoByMonitor['DISPLAY-1']!.id);
      await vi.waitFor(() => {
        const btn = trayUi.getByRole('button', { name: 'Next photo' }) as HTMLButtonElement;
        expect(btn.disabled).toBe(false);
      });
    } finally {
      await restoreEachInOwnTry([
        async () => { useAppStore.setState({ playbackNext: realNext }); },
        async () => { await invoke('photo_set_favorite', { photoId: beforePhoto.id, favorite: true }); },
        async () => { await invoke('photo_apply_favorite', { monitorId: 'DISPLAY-1', photoId: beforePhoto.id }); },
        async () => { await invoke('photo_set_favorite', { photoId: beforePhoto.id, favorite: wasFavorite }); },
      ]);
      // Round-54 #92: stub-gone identity — the playbackNext spy must not
      // survive its own-try restore (a swallowed restore failure is loud here).
      expect(useAppStore.getState().playbackNext).toBe(realNext);
      // Round-44 #92: VERIFIED restore — backend shows the original
      // photo on DISPLAY-1 again.
      // Round-46 #92: favorite-flag backend assert — the finally's
      // set-favorite-back op is swallowed by restoreEachInOwnTry, so pin
      // the flag itself backend-side (a swallowed failure would leak the
      // forced-true flag into later tests behind the photo-id check).
      await vi.waitFor(async () => {
        const restored = await invoke<{
          currentPhotoByMonitor: Record<string, { id: string; isFavorite?: boolean } | null>;
          favoritePhotos?: Array<{ id: string }>;
        }>('photo_get_status');
        expect(restored.currentPhotoByMonitor['DISPLAY-1']?.id).toBe(beforePhoto.id);
        const restoredFavorite = (restored.favoritePhotos?.some((p) => p.id === beforePhoto.id) ?? false)
          || restored.currentPhotoByMonitor['DISPLAY-1']?.isFavorite === true;
        expect(restoredFavorite).toBe(wasFavorite);
      });
    }
  });

  it('round-45 #92: Tray Next DISPLAY-2 (photo_api seeded) — pinned per-monitor tuple + busy-engaged legs', async () => {
    const tray = await act(async () => render(<TrayApp />));
    const trayUi = within(tray.container);
    await trayUi.findByRole('button', { name: 'Next photo' });
    const display2SourceBefore = useAppStore.getState().monitors.find((m) => m.monitorId === 'DISPLAY-2')?.activeSource;
    const display2SourceBeforeCopy = display2SourceBefore ? { ...display2SourceBefore } : undefined;
    const beforeDisplay2AtStart = useAppStore.getState().photoStatus?.currentPhotoByMonitor['DISPLAY-2'] ?? null;
    const display2WasFavoriteAtStart = beforeDisplay2AtStart
      ? (useAppStore.getState().photoStatus!.favoritePhotos ?? []).some((f) => f.id === beforeDisplay2AtStart.id)
      : false;
    const realNext = useAppStore.getState().playbackNext;
    let releaseGate!: () => void;
    const gate = new Promise<void>((resolve) => { releaseGate = resolve; });
    const nextSpy = vi.fn(async (monitorId: string) => { await gate; return realNext(monitorId); });
    let seededDisplay2Id = '';
    try {
      // Seed DISPLAY-2 as photo_api in the BACKEND (like the rotate
      // legs above): a local-only seed would leave the backend target
      // on its workshop source and the advance below would refuse.
      await act(async () => { useAppStore.setState({ playbackNext: nextSpy }); });
      await act(async () => { await useAppStore.getState().applyMonitorSource('DISPLAY-2', { kind: 'photo_api' }); });
      await vi.waitFor(async () => {
        const backendMonitors = await invoke<Array<{ monitorId: string; activeSource: { kind: string } }>>('monitors_list');
        expect(backendMonitors.find((m) => m.monitorId === 'DISPLAY-2')?.activeSource.kind).toBe('photo_api');
        expect(useAppStore.getState().photoStatus!.currentPhotoByMonitor['DISPLAY-2']).toBeTruthy();
      });
      seededDisplay2Id = useAppStore.getState().photoStatus!.currentPhotoByMonitor['DISPLAY-2']!.id;
      expect(seededDisplay2Id).toBeTruthy();
      // Drive the tray Display combobox to Monitor 2 (UI-real switch).
      const combo = trayUi.getByRole('combobox', { name: 'Display' });
      fireEvent.click(combo);
      await act(async () => { fireEvent.click(await screen.findByRole('option', { name: /Monitor 2/ })); });
      await vi.waitFor(() => expect(useAppStore.getState().selectedMonitorId).toBe('DISPLAY-2'));
      await trayUi.findByRole('button', { name: 'Next photo' });
      const loadingBtn = () => [...tray.container.querySelectorAll('button')]
        .find((b) => b.textContent?.includes('Loading')) as HTMLButtonElement | undefined;
      // Click Next: the wrapper is gated, so the busy mark engages and
      // STAYS (pinned tuple) — a settle-clearing mutant re-enables here.
      await act(async () => { fireEvent.click(trayUi.getByRole('button', { name: 'Next photo' })); });
      await vi.waitFor(() => expect(nextSpy).toHaveBeenCalledTimes(1));
      expect(nextSpy).toHaveBeenCalledWith('DISPLAY-2');
      await vi.waitFor(() => expect(loadingBtn()?.disabled).toBe(true));
      // Second click while busy-engaged: no second advance.
      await act(async () => { fireEvent.click(loadingBtn()!); });
      expect(nextSpy).toHaveBeenCalledTimes(1);
      // A DISPLAY-1-only tuple change (local landing) must NOT clear
      // DISPLAY-2's pinned busy mark.
      await act(async () => {
        useAppStore.setState((s) => ({
          photoStatus: s.photoStatus ? {
            ...s.photoStatus,
            currentPhotoByMonitor: {
              ...s.photoStatus.currentPhotoByMonitor,
              'DISPLAY-1': { ...s.photoStatus.currentPhotoByMonitor['DISPLAY-1']!, id: 'local-only-d1-45' },
            },
          } : s.photoStatus,
        }));
      });
      await act(async () => {});
      expect(loadingBtn()?.disabled).toBe(true);
      expect(nextSpy).toHaveBeenCalledTimes(1);
      // Release: the real advance lands backend-side for DISPLAY-2 and
      // the tuple change clears the busy mark.
      await act(async () => { releaseGate(); });
      await vi.waitFor(() => {
        const moved = useAppStore.getState().photoStatus!.currentPhotoByMonitor['DISPLAY-2'];
        expect(moved).toBeTruthy();
        expect(moved!.id).not.toBe(seededDisplay2Id);
      });
      const backendStatus = await invoke<{ currentPhotoByMonitor: Record<string, { id: string } | null> }>('photo_get_status');
      expect(backendStatus.currentPhotoByMonitor['DISPLAY-2']?.id)
        .toBe(useAppStore.getState().photoStatus!.currentPhotoByMonitor['DISPLAY-2']!.id);
      await vi.waitFor(() => {
        const btn = trayUi.getByRole('button', { name: 'Next photo' }) as HTMLButtonElement;
        expect(btn.disabled).toBe(false);
      });
    } finally {
      releaseGate();
      await restoreEachInOwnTry([
        async () => { useAppStore.setState({ playbackNext: realNext }); },
        ...(display2SourceBeforeCopy?.kind === 'photo_api' && beforeDisplay2AtStart ? [
          async () => { await invoke('photo_set_favorite', { photoId: beforeDisplay2AtStart.id, favorite: true }); },
          async () => { await invoke('photo_apply_favorite', { monitorId: 'DISPLAY-2', photoId: beforeDisplay2AtStart.id }); },
          async () => { await invoke('photo_set_favorite', { photoId: beforeDisplay2AtStart.id, favorite: display2WasFavoriteAtStart }); },
        ] : beforeDisplay2AtStart ? [
          async () => { await invoke('photo_set_favorite', { photoId: beforeDisplay2AtStart.id, favorite: display2WasFavoriteAtStart }); },
        ] : []),
        ...(display2SourceBeforeCopy && display2SourceBeforeCopy.kind !== 'photo_api' ? [
          async () => { await useAppStore.getState().applyMonitorSource('DISPLAY-2', display2SourceBeforeCopy); },
        ] : []),
      ]);
      // Round-56 #92: playbackNext spy identity — the DISPLAY-2 Next spy
      // must be gone by identity after its own-try restore.
      expect(useAppStore.getState().playbackNext).toBe(realNext);
      // Verified restore: DISPLAY-2 back on its original source/photo.
      // Round-46 #92: favorite-flag backend assert (for the original
      // DISPLAY-2 photo, whose flag the finally's set-favorite-back op
      // restores inside the swallowing helper) + no-photo state assert
      // (a workshop/none original must leave NO photo assigned to
      // DISPLAY-2 — the photo this test seeded there must not linger).
      await vi.waitFor(async () => {
        const restoredMonitors = await invoke<Array<{ monitorId: string; activeSource: unknown }>>('monitors_list');
        if (display2SourceBeforeCopy) {
          expect(restoredMonitors.find((m) => m.monitorId === 'DISPLAY-2')?.activeSource).toEqual(display2SourceBeforeCopy);
        }
        const restoredStatus = await invoke<{
          currentPhotoByMonitor: Record<string, { id: string; isFavorite?: boolean } | null>;
          favoritePhotos?: Array<{ id: string }>;
        }>('photo_get_status');
        if (display2SourceBeforeCopy?.kind === 'photo_api' && beforeDisplay2AtStart) {
          expect(restoredStatus.currentPhotoByMonitor['DISPLAY-2']?.id).toBe(beforeDisplay2AtStart.id);
        }
        if (beforeDisplay2AtStart) {
          const restoredFavorite = (restoredStatus.favoritePhotos?.some((p) => p.id === beforeDisplay2AtStart.id) ?? false)
            || restoredStatus.currentPhotoByMonitor['DISPLAY-2']?.isFavorite === true;
          expect(restoredFavorite).toBe(display2WasFavoriteAtStart);
        }
        if (display2SourceBeforeCopy?.kind === 'workshop' || display2SourceBeforeCopy?.kind === 'none') {
          expect(restoredStatus.currentPhotoByMonitor['DISPLAY-2'] ?? null).toBeNull();
        }
      });
    }
  });

  it('round-45 #96: Tray run() landed-suppression GATED leg — a stale action’s late landed=false re-read must not overwrite the newer action’s error', async () => {
    const tray = await act(async () => render(<TrayApp />));
    const trayUi = within(tray.container);
    await trayUi.findByRole('button', { name: 'Next photo' });
    const realRetry = useAppStore.getState().retryPhotoNow;
    const realRefreshLive = useAppStore.getState().refreshLive;
    // refreshLive #1 (for the FIRST retry) is gated; #2 resolves fast.
    let releaseFirstRefresh!: () => void;
    const firstRefreshGate = new Promise<void>((resolve) => { releaseFirstRefresh = resolve; });
    let refreshCalls = 0;
    const refreshLiveStub = vi.fn(async () => {
      refreshCalls += 1;
      if (refreshCalls === 1) await firstRefreshGate;
      // Landed check reads offline — stays true in both re-reads, so
      // neither action is landed-suppressed on the merits.
      useAppStore.setState((s) => ({ photoStatus: s.photoStatus ? { ...s.photoStatus, offline: true } : s.photoStatus }));
    });
    let retryCalls = 0;
    const retryStub = vi.fn(async () => {
      retryCalls += 1;
      throw new Error(retryCalls === 1 ? 'first-boom45' : 'second-boom45');
    });
    try {
      await act(async () => {
        useAppStore.setState({
          retryPhotoNow: retryStub,
          refreshLive: refreshLiveStub,
          photoStatus: { ...useAppStore.getState().photoStatus!, offline: true },
        });
      });
      const retryNowBtn = () => trayUi.getByRole('button', { name: 'Retry now' });
      await trayUi.findByRole('button', { name: 'Retry now' });
      // Action 1 (seq N): rejects; its catch parks on gated refreshLive #1.
      await act(async () => { fireEvent.click(retryNowBtn()); });
      await vi.waitFor(() => expect(refreshLiveStub).toHaveBeenCalledTimes(1));
      // Action 2 (seq N+1, superseding): rejects; its refreshLive #2
      // resolves immediately (landed=false) -> its error publishes.
      await act(async () => { fireEvent.click(retryNowBtn()); });
      await vi.waitFor(() => expect(document.querySelector('.tray-wallpaper-error')?.textContent).toContain('second-boom45'));
      // Now the STALE action 1 re-read settles (landed=false): the seq
      // gate must keep it from overwriting the newer error with its own.
      await act(async () => { releaseFirstRefresh(); });
      await act(async () => {});
      expect(document.querySelector('.tray-wallpaper-error')?.textContent).toContain('second-boom45');
      expect(document.querySelector('.tray-wallpaper-error')?.textContent).not.toContain('first-boom45');
      expect(retryStub).toHaveBeenCalledTimes(2);
    } finally {
      releaseFirstRefresh();
      await restoreEachInOwnTry([
        async () => { useAppStore.setState({ retryPhotoNow: realRetry, refreshLive: realRefreshLive }); },
      ]);
      // Round-48 #92: identity-verify both stub restores.
      expect(useAppStore.getState().retryPhotoNow).toBe(realRetry);
      expect(useAppStore.getState().refreshLive).toBe(realRefreshLive);
    }
  });

  it('Tray Pause-this-display click leg: pauses the selected display backend-side (only that display), flips to Resume, restore verified', async () => {
    const tray = await act(async () => render(<TrayApp />));
    const trayUi = within(tray.container);
    await trayUi.findByRole('button', { name: 'Pause this display' });
    try {
      // Verified unpaused baselines for BOTH displays first (shared
      // backend) — the post-click pins are only meaningful against
      // them.
      await act(async () => { await useAppStore.getState().setPlaybackPaused(false, 'DISPLAY-1'); });
      await act(async () => { await useAppStore.getState().setPlaybackPaused(false, 'DISPLAY-2'); });
      await vi.waitFor(async () => {
        const seeded = await invoke<Array<{ monitorId: string; userPaused: boolean }>>('monitors_list');
        expect(seeded.find((m) => m.monitorId === 'DISPLAY-1')?.userPaused).toBe(false);
        expect(seeded.find((m) => m.monitorId === 'DISPLAY-2')?.userPaused).toBe(false);
      });
      await act(async () => { fireEvent.click(trayUi.getByRole('button', { name: 'Pause this display' })); });
      await vi.waitFor(() => expect(trayUi.getByRole('button', { name: 'Resume this display' })).toBeTruthy());
      await vi.waitFor(async () => {
        const backendMonitors = await invoke<Array<{ monitorId: string; userPaused: boolean }>>('monitors_list');
        expect(backendMonitors.find((m) => m.monitorId === 'DISPLAY-1')?.userPaused).toBe(true);
        // DISPLAY-1 ONLY: a pause-all regression flips DISPLAY-2 too.
        expect(backendMonitors.find((m) => m.monitorId === 'DISPLAY-2')?.userPaused).toBe(false);
      });
    } finally {
      await restoreEachInOwnTry([
        async () => { await useAppStore.getState().setPlaybackPaused(false, 'DISPLAY-1'); },
        async () => { await useAppStore.getState().setPlaybackPaused(false, 'DISPLAY-2'); },
      ]);
      // Round-44 #92: VERIFIED restore — both displays unpaused in
      // the backend again.
      await vi.waitFor(async () => {
        const restored = await invoke<Array<{ monitorId: string; userPaused: boolean }>>('monitors_list');
        expect(restored.find((m) => m.monitorId === 'DISPLAY-1')?.userPaused).toBe(false);
        expect(restored.find((m) => m.monitorId === 'DISPLAY-2')?.userPaused).toBe(false);
      });
    }
  });

  it('updates an open popover when Studio applies a video and can switch back to photos', async () => {
    // The store is a module singleton with no factory export, so Studio and
    // the popover cannot get separate stores in this realm — driving the
    // Studio click path here would only prove the shared store updates.
    // Instead render ONLY the tray, reset its tray-relevant state to a
    // fresh webview's pre-event state (photos showing, the video even
    // absent from the local list), then deliver the exact
    // wallpaper://changed payload the backend broadcasts when Studio
    // applies a wallpaper, via emit(). The tray listener registration is
    // what this proves; the Studio apply path itself is covered above.
    const tray = await act(async () => render(<TrayApp />));
    const trayUi = within(tray.container);
    await trayUi.findByRole('button', { name: 'Next photo' });
    const before = useAppStore.getState().monitors[0].activeSource;
    const lofiId = 'workshop:1966389027';
    const lofi = (await invoke<Array<{ wallpaperId: string }>>('library_list_wallpapers')).find((w) => w.wallpaperId === lofiId)!;
    try {
      await act(async () => {
        useAppStore.setState((s) => ({
          monitors: s.monitors.map((m) => (m.monitorId === 'DISPLAY-1' ? { ...m, activeSource: { kind: 'photo_api' }, activeWallpaperId: null } : m)),
          wallpapers: s.wallpapers.filter((w) => w.wallpaperId !== lofiId),
        }));
      });
      expect(trayUi.queryByText('Lo-fi Train Window')).toBeNull();
      await act(async () => {
        await emit('wallpaper://changed', {
          monitorId: 'DISPLAY-1',
          source: { kind: 'workshop', wallpaperId: lofiId },
          currentItem: lofi,
          transitionUsed: 'crossfade',
        });
      });
      await vi.waitFor(() => expect(trayUi.getByText('Lo-fi Train Window')).toBeTruthy());
      expect(trayUi.getByText(/^Video ·/)).toBeTruthy();
      expect(trayUi.queryByRole('button', { name: /Favorite/ })).toBeNull();

      await act(async () => { fireEvent.click(trayUi.getByRole('button', { name: 'Use photos' })); });
      expect(trayUi.queryByText('Lo-fi Train Window')).toBeNull();
      // Round-49 #92: switch-back label + selection asserts — the tray
      // is back on photos FOR DISPLAY-1 (exact Next photo label,
      // selected display unchanged). (The persisted localStorage key
      // is pinned by the tray combobox drive leg in uiFeatures, where
      // the selection actually CHANGES and selectMonitor writes it.)
      expect(trayUi.getByRole('button', { name: 'Next photo' }).textContent).toContain('Next photo');
      expect(useAppStore.getState().selectedMonitorId).toBe('DISPLAY-1');
    } finally {
      // Round-39 #10: restore via the independent-ops helper — a throwing
      // restore must never mask the original failure.
      await restoreEachInOwnTry([
        async () => { await useAppStore.getState().applyMonitorSource('DISPLAY-1', before); },
      ]);
      // Round-44 #92: VERIFIED restore — the backend DISPLAY-1 source
      // is back to its pre-test value (the 'Use photos' switch above
      // must not leak), or fail loudly here.
      await vi.waitFor(async () => {
        const restored = await invoke<Array<{ monitorId: string; activeSource: unknown }>>('monitors_list');
        expect(restored.find((m) => m.monitorId === 'DISPLAY-1')?.activeSource).toEqual(before);
      });
    }
  });

  it('Use photos when the APPLY throws: catch re-reads live state and distinguishes landed from not-landed', async () => {
    // The happy leg above proves only the landed switch. The tray's
    // Use-photos catch must re-read live state (refreshLive) and tell two
    // outcomes apart: apply threw and nothing landed (error shown, still
    // on the video) vs apply threw AFTER landing backend-side (no error
    // over the successful switch). Asserting only one leg would let a
    // catch that always-errors (or never-errors) pass.
    const tray = await act(async () => render(<TrayApp />));
    const trayUi = within(tray.container);
    await trayUi.findByRole('button', { name: 'Next photo' });
    const before = useAppStore.getState().monitors[0].activeSource;
    const realApply = useAppStore.getState().applyMonitorSource;
    const lofiId = 'workshop:1966389027';
    let landedThenThrowApply: typeof realApply | null = null;
    try {
      // Put the VIDEO on the backend for real, so refreshLive's re-read is
      // distinguishing: it must come back workshop until an apply lands.
      await act(async () => { await realApply('DISPLAY-1', { kind: 'workshop', wallpaperId: lofiId }); });
      await vi.waitFor(() => expect(trayUi.getByText('Lo-fi Train Window')).toBeTruthy());
      expect(useAppStore.getState().monitors[0].activeSource).toEqual({ kind: 'workshop', wallpaperId: lofiId });

      // Leg 1 — apply invoke THROWS, nothing lands: refreshLive still reads
      // the video, so the error must surface and the tray stays on Lo-fi.
      await act(async () => { useAppStore.setState({ applyMonitorSource: async () => { throw new Error('apply invoke exploded'); } }); });
      await act(async () => { fireEvent.click(trayUi.getByRole('button', { name: 'Use photos' })); });
      expect(await trayUi.findByText(/apply invoke exploded/)).toBeTruthy();
      expect(trayUi.getByText('Lo-fi Train Window')).toBeTruthy();
      expect(useAppStore.getState().monitors[0].activeSource).toEqual({ kind: 'workshop', wallpaperId: lofiId });
      // The busy mark cleared: Use photos is offered (enabled) again.
      expect((trayUi.getByRole('button', { name: 'Use photos' }) as HTMLButtonElement).disabled).toBe(false);

      // Leg 2 — apply invoke throws AFTER landing backend-side: the real
      // apply switches to photos, then the follow-up failure throws. The
      // catch's refreshLive reads photo_api, so NO error may be shown over
      // the successful switch (and the tray shows photos again).
      //
      // NON-VACUOUS stale-local-state pin: the real apply also updates the
      // LOCAL store to photo_api, which would let the catch pass its
      // landed check even if the refreshLive re-read were deleted (the
      // fresh local state alone would look landed). So after the real
      // apply lands backend-side, the stub locally REVERTS the monitor to
      // the workshop source and flushes any event-driven refreshes — at
      // catch time local state is stale (video shown locally) while the
      // backend is on photos (proven by a direct monitors_list read).
      // Only the catch's refreshLive re-read can then see photo_api:
      // deleting it surfaces the error and fails this leg.
      // Round-39 #7: the stub RECORDS its observations and the asserts run
      // AFTER the click settles — an expect INSIDE the stub throws into
      // the apply path, where the tray's catch would swallow it as the
      // apply failure itself and mask a broken precondition (backend not
      // landed / local not stale) behind a passing-looking leg.
      let observedBackendKindAtThrow: string | null = null;
      let observedLocalSourceAtThrow: unknown = null;
      landedThenThrowApply = async (monitorId: string, source: Parameters<typeof realApply>[1]) => {
            await realApply(monitorId, source);
            // Let any wallpaper://changed-driven refresh settle, then
            // force the local snapshot stale while the backend stays
            // landed on photos.
            await new Promise<void>((resolve) => { setTimeout(resolve, 0); });
            const backendMonitors = await invoke<Array<{ monitorId: string; activeSource: { kind: string } }>>('monitors_list');
            observedBackendKindAtThrow = backendMonitors.find((m) => m.monitorId === monitorId)?.activeSource.kind ?? null;
            useAppStore.setState((s) => ({
              monitors: s.monitors.map((m) => (m.monitorId === monitorId
                ? { ...m, activeSource: { kind: 'workshop', wallpaperId: lofiId } as never }
                : m)),
            }));
            // At throw time: local stale (workshop), backend landed (photo_api).
            observedLocalSourceAtThrow = useAppStore.getState().monitors.find((m) => m.monitorId === monitorId)?.activeSource ?? null;
            throw new Error('apply landed but follow-up failed');
      };
      await act(async () => { useAppStore.setState({ applyMonitorSource: landedThenThrowApply as typeof realApply }); });
      await act(async () => { fireEvent.click(trayUi.getByRole('button', { name: 'Use photos' })); });
      await vi.waitFor(() => expect(trayUi.getByRole('button', { name: 'Next photo' })).toBeTruthy());
      // The recorded preconditions, asserted only now that the swallowed-
      // throw path has fully settled: backend HAD landed on photos while
      // local state was stale-workshop at throw time — without both, the
      // no-error assert below cannot prove the catch re-read (the real
      // apply's own local landing would already look landed).
      expect(observedBackendKindAtThrow).toBe('photo_api');
      expect(observedLocalSourceAtThrow).toEqual({ kind: 'workshop', wallpaperId: lofiId });
      expect(useAppStore.getState().monitors[0].activeSource).toEqual({ kind: 'photo_api' });
      expect(trayUi.queryByText(/apply landed but follow-up failed/)).toBeNull();
      expect(trayUi.queryByText('Lo-fi Train Window')).toBeNull();
    } finally {
      // Round-34: the stub restore is a store setState inside a mounted
      // tree's finally — wrap it in act() like every other setState here.
      // Round-39 #10: each restore runs in its OWN try via the helper —
      // a throwing stub-restore must neither skip the re-apply nor mask
      // the original failure (the helper wraps each op in act).
      await restoreEachInOwnTry([
        async () => { useAppStore.setState({ applyMonitorSource: realApply }); },
        async () => { await realApply('DISPLAY-1', before); },
      ]);
      // Round-44 #92: VERIFIED restore — stub gone AND the backend
      // DISPLAY-1 source back to its pre-test value, or fail loudly.
      await vi.waitFor(async () => {
        const restored = await invoke<Array<{ monitorId: string; activeSource: unknown }>>('monitors_list');
        expect(restored.find((m) => m.monitorId === 'DISPLAY-1')?.activeSource).toEqual(before);
      });
      // Round-56 #92: apply-stub identity — the landed-then-throw stub
      // must be gone by identity. (Not === realApply: DetailsDrawer's
      // subscription re-wraps any new applyMonitorSource identity, so
      // the restored value is a fresh wrapper delegating realApply.)
      expect(useAppStore.getState().applyMonitorSource).not.toBe(landedThenThrowApply);
    }
  });
});

// Round-45 #92 settings-platform fresh-import leg lives in
// tests/settingsPlatformImport.test.tsx (its own mock-free file: with
// the browser-preview mocks installed, the runner surfaces a
// module-evaluation throw as an unhandled error that no catch can
// intercept — verified empirically in scratch files).

describe('round-47 #96 TrayApp hostile wallpaperErrors / activeSource', () => {
  const NEON_TRAY = 'workshop:2841928371';

  it('hostile errors: throwing entry getter degrades only that display (good display’s card renders on switch); foreign maps render no card and never throw; throwing-MESSAGE entry renders the fallback card', async () => {
    const tray = await act(async () => render(<TrayApp />));
    const trayUi = within(tray.container);
    await trayUi.findByRole('button', { name: 'Next photo' });
    // Phase A — throwing entry getter for the SELECTED display + a good
    // entry for the other display.
    const hostileErrors: Record<string, unknown> = {
      'DISPLAY-2': { wallpaperId: NEON_TRAY, message: 'GPU lost tray47' },
    };
    Object.defineProperty(hostileErrors, 'DISPLAY-1', {
      configurable: true, enumerable: true,
      get() { throw new Error('tray errors entry getter exploded47'); },
    });
    await act(async () => { useAppStore.setState({ wallpaperErrors: hostileErrors as never }); });
    await act(async () => {});
    // No throw through the render; the tray controls survive and the
    // hostile display degrades to NO failure card.
    expect(trayUi.getByRole('button', { name: 'Next photo' })).toBeTruthy();
    expect(tray.container.querySelector('.tray-load-error')).toBeNull();
    // Switch to the good display: its card renders verbatim.
    await act(async () => { useAppStore.getState().selectMonitor('DISPLAY-2'); });
    await act(async () => {});
    expect(await trayUi.findByText(/couldn.t be set as wallpaper/)).toBeTruthy();
    expect(trayUi.getByText('GPU lost tray47')).toBeTruthy();
    // Phase B — foreign map shapes: no card, tray survives.
    for (const foreign of [null, 'not-a-map', 42] as never[]) {
      await act(async () => { useAppStore.setState({ wallpaperErrors: foreign }); });
      await act(async () => {});
      expect(tray.container.querySelector('.tray-load-error')).toBeNull();
      // Round-53 #92: EXACT label — DISPLAY-2's workshop source offers
      // 'Use photos' only (never a Next variant) under foreign error maps.
      expect(trayUi.getByRole('button', { name: 'Use photos' })).toBeTruthy();
      expect(trayUi.queryByRole('button', { name: 'Next photo' })).toBeNull();
      expect(trayUi.queryByRole('button', { name: 'Next in playlist' })).toBeNull();
    }
    // Phase C — entry with a THROWING message getter (valid wallpaperId):
    // the card renders with the fallback message (PlaybackBar parity),
    // never a render throw over the whole tray.
    const throwingMessage: Record<string, unknown> = { wallpaperId: NEON_TRAY };
    Object.defineProperty(throwingMessage, 'message', {
      configurable: true, enumerable: true,
      get() { throw new Error('tray message getter exploded47'); },
    });
    await act(async () => { useAppStore.setState({ wallpaperErrors: { 'DISPLAY-2': throwingMessage } as never }); });
    await act(async () => {});
    expect(trayUi.getByText(/couldn.t be set as wallpaper/)).toBeTruthy();
    expect(trayUi.getByText('Wallpaper failed to load')).toBeTruthy();
    // Round-53 #92: EXACT label (workshop source — 'Use photos', no Next).
    expect(trayUi.getByRole('button', { name: 'Use photos' })).toBeTruthy();
    expect(trayUi.queryByRole('button', { name: 'Next photo' })).toBeNull();
    expect(trayUi.queryByRole('button', { name: 'Next in playlist' })).toBeNull();
    // Heal: a healthy map again renders its verbatim card.
    await act(async () => {
      useAppStore.setState({ wallpaperErrors: { 'DISPLAY-2': { wallpaperId: NEON_TRAY, message: 'GPU healed tray47' } } as never });
    });
    await act(async () => {});
    expect(trayUi.getByText('GPU healed tray47')).toBeTruthy();
  });

  it('hostile activeSource on the selected monitor: throwing getter / null degrade to no-rotation (Use photos, no Next) without throwing; healing restores Next photo', async () => {
    const tray = await act(async () => render(<TrayApp />));
    const trayUi = within(tray.container);
    await trayUi.findByRole('button', { name: 'Next photo' });
    const originalMonitors = useAppStore.getState().monitors;
    const selectedId = useAppStore.getState().selectedMonitorId ?? originalMonitors[0].monitorId;
    // Phase A — throwing activeSource getter.
    {
      const hostile = originalMonitors.map((m) => ({ ...m }));
      const target = hostile.find((m) => m.monitorId === selectedId)!;
      Object.defineProperty(target, 'activeSource', {
        configurable: true, enumerable: true,
        get() { throw new Error('tray activeSource getter exploded47'); },
      });
      await act(async () => { useAppStore.setState({ monitors: hostile as never }); });
      await act(async () => {});
      expect(trayUi.queryByRole('button', { name: 'Next photo' })).toBeNull();
      expect(trayUi.getByRole('button', { name: 'Use photos' })).toBeTruthy();
    }
    // Phase B — null activeSource: same degradation.
    {
      const nulled = originalMonitors.map((m) => (m.monitorId === selectedId ? { ...m, activeSource: null } : { ...m }));
      await act(async () => { useAppStore.setState({ monitors: nulled as never }); });
      await act(async () => {});
      expect(trayUi.queryByRole('button', { name: 'Next photo' })).toBeNull();
      expect(trayUi.getByRole('button', { name: 'Use photos' })).toBeTruthy();
    }
    // Heal: rotation returns.
    await act(async () => { useAppStore.setState({ monitors: originalMonitors }); });
    await act(async () => {});
    expect(await trayUi.findByRole('button', { name: 'Next photo' })).toBeTruthy();
  });
});

describe('round-50 #92 top-button drawer content identity', () => {
  it('the top Current-wallpaper button opens THE CURRENT wallpaper\'s details (content identity, not just any drawer): closed-drawer click lands the monitor-current wallpaper title in the visible drawer and no other wallpaper\'s', async () => {
    await act(async () => { render(<App />); });
    await screen.findByRole('button', { name: 'Details for Neon Rain City' });
    expect(screen.queryByRole('complementary', { name: 'Wallpaper details' })).toBeNull();
    const state = useAppStore.getState();
    // Put a KNOWN workshop wallpaper on the selected display first (the
    // mock default source is the photo source, whose drawer has no
    // wallpaper-title heading to identify by).
    const neon = state.wallpapers.find((w) => w.title === 'Neon Rain City')!;
    const currentId = neon.wallpaperId;
    const monitorId = state.selectedMonitorId ?? state.monitors[0]?.monitorId;
    expect(monitorId).toBeTruthy();
    const originalSource = state.monitors.find((m) => m.monitorId === monitorId)?.activeSource;
    // Round-51 #92: the backend restore lives in a FINALLY (with a
    // post-finally verify below) — an assertion failure above must never
    // strand the mutated NEON source in the SHARED mock backend for the
    // later Tray legs that read the default photo source as control.
    try {
      await act(async () => {
        await useAppStore.getState().applyMonitorSource(monitorId!, { kind: 'workshop', wallpaperId: currentId });
      });
      expect(useAppStore.getState().monitors.find((m) => m.monitorId === monitorId)?.activeWallpaperId).toBe(currentId);
      expect(screen.queryByRole('complementary', { name: 'Wallpaper details' })).toBeNull();
      const currentTitle = neon.title;
      const otherTitle = state.wallpapers.find((w) => w.wallpaperId !== currentId && w.title && w.type !== 'photo')?.title;
      // Setup-fail-loud (round-51 #92): the other-title absence assert
      // below is vacuous if the seed provides no second titled wallpaper.
      expect(otherTitle, 'setup must provide a different titled wallpaper').toBeTruthy();
      expect(otherTitle).not.toBe(currentTitle);
      const topButton = screen.getByRole('button', { name: /^Current wallpaper$/ });
      await act(async () => { fireEvent.click(topButton); });
      const drawer = await screen.findByRole('complementary', { name: 'Wallpaper details' });
      const slot = drawer.closest('.inspector-slot')!;
      expect(slot.getAttribute('aria-hidden')).toBe('false');
      const withinDrawer = within(drawer);
      // Content identity: the CURRENT wallpaper's title heading is the
      // drawer's h3, and a different wallpaper's title is absent.
      expect(withinDrawer.getByRole('heading', { level: 3, name: currentTitle! })).toBeTruthy();
      expect(withinDrawer.queryByRole('heading', { level: 3, name: otherTitle! })).toBeNull();
      // The top button now offers to hide THIS drawer.
      expect(screen.getByRole('button', { name: /^Hide details$/ })).toBeTruthy();
    } finally {
      // Restore the backend monitor source: the apply above mutated the
      // SHARED mock backend, and later Tray legs in this file read the
      // default photo source as their control.
      if (originalSource) {
        try {
          await act(async () => { await useAppStore.getState().applyMonitorSource(monitorId!, originalSource); });
        } catch { /* the verify below (or the original failure) reports it */ }
        // Round-52 #92: verify the restore INSIDE the finally too — the
        // post-finally verify below is the backstop, but a restore that
        // silently failed must be caught here even on the error path.
        // Round-53 #92: NO swallow around this expect — a catch here made
        // the in-finally verify toothless (its assertion failure vanished;
        // on the error path the post-finally backstop never runs).
        const listedInFinally = await invoke<Array<{ monitorId: string; activeSource: unknown }>>('monitors_list');
        expect(listedInFinally.find((m) => m.monitorId === monitorId)?.activeSource).toEqual(originalSource);
      }
    }
    // Verify the restore actually landed in the BACKEND (not just the
    // store): a finally-restore that silently failed must fail this leg.
    if (originalSource) {
      const listed = await invoke<Array<{ monitorId: string; activeSource: unknown }>>('monitors_list');
      expect(listed.find((m) => m.monitorId === monitorId)?.activeSource).toEqual(originalSource);
    }
  });
});

describe('round-50 #96 TrayApp hostile wallpaperId/title', () => {
  it('throwing activeWallpaperId on the selected monitor: the wallpaper half degrades (photo half + controls survive, no render throw); healing restores the wallpaper title', async () => {
    const tray = await act(async () => render(<TrayApp />));
    const trayUi = within(tray.container);
    await trayUi.findByRole('button', { name: 'Next photo' });
    const originalMonitors = useAppStore.getState().monitors;
    const selectedId = useAppStore.getState().selectedMonitorId ?? originalMonitors[0].monitorId;
    const NEON_TRAY96 = 'workshop:2841928371';
    // Point the selected monitor at the Neon workshop wallpaper, then poison its id read.
    const hostile = originalMonitors.map((m) => ({ ...m }));
    const target = hostile.find((m) => m.monitorId === selectedId)! as unknown as Record<string, unknown>;
    target.activeSource = { kind: 'workshop', wallpaperId: NEON_TRAY96 };
    Object.defineProperty(target, 'activeWallpaperId', {
      configurable: true, enumerable: true,
      get() { throw new Error('activeWallpaperId exploded96'); },
    });
    await act(async () => { useAppStore.setState({ monitors: hostile as never }); });
    await act(async () => {});
    // No throw through render; tray controls survive in their EXACT
    // degraded form (round-51 #92: no vacuous alternations — a workshop
    // source with no resolvable wallpaper reads 'Use photos' exactly,
    // never 'Next photo', and the title is the exact fallback).
    expect(trayUi.getByRole('button', { name: 'Use photos' })).toBeTruthy();
    expect(trayUi.queryByRole('button', { name: 'Next photo' })).toBeNull();
    expect(trayUi.queryByRole('button', { name: 'Next in playlist' })).toBeNull();
    expect(tray.container.querySelector('.tray-wallpaper-title')?.textContent).toBe('No wallpaper selected');
    // Heal: plain id back — the workshop title resolves again.
    await act(async () => { useAppStore.setState({ monitors: originalMonitors }); });
    await act(async () => {});
    // Exact healed form: the restored (photo) source offers 'Next photo'.
    expect(trayUi.getByRole('button', { name: 'Next photo' })).toBeTruthy();
    expect(trayUi.queryByRole('button', { name: 'Use photos' })).toBeNull();
  });

  it('throwing wallpaper TITLE on the current wallpaper: title degrades to No wallpaper selected (never a render throw over the tray); healing restores the verbatim title', async () => {
    const tray = await act(async () => render(<TrayApp />));
    const trayUi = within(tray.container);
    await trayUi.findByRole('button', { name: 'Next photo' });
    const originalMonitors = useAppStore.getState().monitors;
    const originalWallpapers = useAppStore.getState().wallpapers;
    const selectedId = useAppStore.getState().selectedMonitorId ?? originalMonitors[0].monitorId;
    const NEON_TRAY96 = 'workshop:2841928371';
    const hostileWallpapers = originalWallpapers.map((w) => ({ ...w }));
    const neon = hostileWallpapers.find((w) => w.wallpaperId === NEON_TRAY96)! as unknown as Record<string, unknown>;
    Object.defineProperty(neon, 'title', {
      configurable: true, enumerable: true,
      get() { throw new Error('wallpaper title exploded96'); },
    });
    const monitors = originalMonitors.map((m) => (m.monitorId === selectedId
      ? { ...m, activeSource: { kind: 'workshop', wallpaperId: NEON_TRAY96 }, activeWallpaperId: NEON_TRAY96 }
      : { ...m }));
    await act(async () => { useAppStore.setState({ wallpapers: hostileWallpapers as never, monitors: monitors as never }); });
    await act(async () => {});
    expect(tray.container.querySelector('.tray-wallpaper-title')?.textContent).toBe('No wallpaper selected');
    // Exact (round-51 #92): workshop source, unresolvable title — the
    // rotation button is exactly 'Use photos', never a Next variant.
    expect(trayUi.getByRole('button', { name: 'Use photos' })).toBeTruthy();
    expect(trayUi.queryByRole('button', { name: 'Next photo' })).toBeNull();
    expect(trayUi.queryByRole('button', { name: 'Next in playlist' })).toBeNull();
    await act(async () => { useAppStore.setState({ wallpapers: originalWallpapers, monitors: monitors as never }); });
    await act(async () => {});
    await vi.waitFor(() => expect(tray.container.querySelector('.tray-wallpaper-title')?.textContent).toBe('Neon Rain City'));
    // Healed title, still the workshop source: exactly 'Use photos'.
    expect(trayUi.getByRole('button', { name: 'Use photos' })).toBeTruthy();
    expect(trayUi.queryByRole('button', { name: 'Next photo' })).toBeNull();
  });
});

describe('round-51 #95 HOTKEY_SHIFT windows branch', () => {
  it('round-51 #95: HOTKEY_SHIFT windows branch — a FRESH SettingsView module imported under Win32 bakes Shift+ into both hotkey placeholders and the example text', async () => {
    // The module-level `HOTKEY_SHIFT = /Win/.test(navigator.platform)`
    // is captured at import time, so this needs a fresh module registry
    // with the platform installed BEFORE the dynamic import (the already
    // imported static SettingsView in this file captured the jsdom
    // platform). Platform + modules are restored in the finally; later
    // legs use the static imports above, which resetModules does not
    // unload.
    Object.defineProperty(navigator, 'platform', { configurable: true, value: 'Win32' });
    try {
      vi.resetModules();
      const fresh = await import('../src/components/views/SettingsView');
      // The fresh registry has its OWN store instance (still loading):
      // load it through the (window-level) mock IPC so the settings gate
      // opens and the hotkey section renders.
      const freshStore = await import('../src/store/useAppStore');
      await act(async () => { await freshStore.useAppStore.getState().refreshAll(); });
      await act(async () => { render(<fresh.SettingsView />); });
      await screen.findByPlaceholderText('CmdOrCtrl+Alt+Shift+Right');
      expect(screen.getByPlaceholderText('CmdOrCtrl+Alt+Shift+P')).toBeTruthy();
      expect(screen.queryByPlaceholderText('CmdOrCtrl+Alt+Right')).toBeNull();
      expect(screen.queryByPlaceholderText('CmdOrCtrl+Alt+P')).toBeNull();
      expect(screen.getByText(/For example CmdOrCtrl\+Alt\+Shift\+Right\. Leave empty to turn off\./)).toBeTruthy();
    } finally {
      delete (navigator as unknown as Record<string, unknown>).platform;
      cleanup();
    }
  });

});

describe('round-52 #92/#96 TrayApp hostile labels + failedTitle', () => {
  it('playlist source + throwing activeWallpaperId: rotation label is EXACTLY "Next in playlist" (never Use photos/Next photo) and the title degrades exactly; healing to the photo source flips the label exactly', async () => {
    const tray = await act(async () => render(<TrayApp />));
    const trayUi = within(tray.container);
    await trayUi.findByRole('button', { name: 'Next photo' });
    // Capture the current photo title BEFORE poisoning: the exact
    // draw depends on suite order (shared backend rotation), the
    // invariant is that the throwing wallpaperId cannot change it.
    const photoTitleBefore = tray.container.querySelector('.tray-wallpaper-title')?.textContent;
    expect(photoTitleBefore).toBeTruthy();
    const originalMonitors = useAppStore.getState().monitors;
    const selectedId = useAppStore.getState().selectedMonitorId ?? originalMonitors[0].monitorId;
    // Round-53 #92: the WHOLE hostile/hostile-heal leg runs in try/finally —
    // a mid-leg assertion failure must restore the original monitors instead
    // of stranding the throwing-getter playlist entry for later legs.
    try {
    const hostile = originalMonitors.map((m) => ({ ...m }));
    const target = hostile.find((m) => m.monitorId === selectedId)! as unknown as Record<string, unknown>;
    target.activeSource = { kind: 'playlist', playlistId: 'demo-playlist-1' };
    Object.defineProperty(target, 'activeWallpaperId', {
      configurable: true, enumerable: true,
      get() { throw new Error('activeWallpaperId exploded52'); },
    });
    await act(async () => { useAppStore.setState({ monitors: hostile as never }); });
    await act(async () => {});
    expect(trayUi.getByRole('button', { name: 'Next in playlist' })).toBeTruthy();
    expect(trayUi.queryByRole('button', { name: 'Use photos' })).toBeNull();
    expect(trayUi.queryByRole('button', { name: 'Next photo' })).toBeNull();
    // The playlist's current draw is a photo: the title line shows the
    // exact current photo title (the throwing wallpaperId only degrades
    // the wallpaper half, never the photo half).
    expect(tray.container.querySelector('.tray-wallpaper-title')?.textContent).toBe(photoTitleBefore);
    await act(async () => { useAppStore.setState({ monitors: originalMonitors }); });
    await act(async () => {});
    expect(trayUi.getByRole('button', { name: 'Next photo' })).toBeTruthy();
    expect(trayUi.queryByRole('button', { name: 'Next in playlist' })).toBeNull();
    } finally {
      await act(async () => { useAppStore.setState({ monitors: originalMonitors }); });
      expect(useAppStore.getState().monitors).toBe(originalMonitors);
    }
  });

  it('failedTitle legs: a wallpaperErrors entry whose wallpaperId getter THROWS degrades the load-error card title to exactly "Wallpaper" (message shown, no render throw); a throwing wallpaper TITLE likewise; healing restores the real title', async () => {
    const tray = await act(async () => render(<TrayApp />));
    const trayUi = within(tray.container);
    await trayUi.findByRole('button', { name: 'Next photo' });
    const originalMonitors = useAppStore.getState().monitors;
    const originalWallpapers = useAppStore.getState().wallpapers;
    const originalErrors = useAppStore.getState().wallpaperErrors;
    const selectedId = useAppStore.getState().selectedMonitorId ?? originalMonitors[0].monitorId;
    const NEON52 = 'workshop:2841928371';
    const monitors = originalMonitors.map((m) => (m.monitorId === selectedId
      ? { ...m, activeSource: { kind: 'workshop', wallpaperId: NEON52 }, activeWallpaperId: NEON52 }
      : { ...m }));
    // Round-53 #92: target the title element EXACTLY ([data-load-error-title]
    // inside the tray card) — no whole-card fallback that could pass on the
    // summary/buttons text instead of the degraded title.
    const cardTitle = () => tray.container.querySelector('.tray-load-error [data-load-error-title]')?.textContent ?? '';
    const selectedName = originalMonitors.find((m) => m.monitorId === selectedId)?.name;
    const wallpaperTitleExact = `Wallpaper couldn’t be set as wallpaper.${selectedName ? ` (${selectedName})` : ''}`;
    const setFailure = async (failure: unknown, wallpapers: unknown = originalWallpapers) => {
      await act(async () => {
        useAppStore.setState({
          monitors: monitors as never,
          wallpapers: wallpapers as never,
          wallpaperErrors: { [selectedId]: failure } as never,
        });
      });
      await act(async () => {});
    };
    try {
      // (A) Throwing failure-entry wallpaperId -> 'Wallpaper' exactly.
      const hostileFailure: Record<string, unknown> = { message: 'shader52 exploded' };
      Object.defineProperty(hostileFailure, 'wallpaperId', {
        configurable: true, enumerable: true,
        get() { throw new Error('failure wallpaperId exploded52'); },
      });
      await setFailure(hostileFailure);
      expect(tray.container.querySelector('.tray-load-error')).toBeTruthy();
      expect(cardTitle()).toBe(wallpaperTitleExact);
      expect(tray.container.querySelector('.tray-load-error')?.textContent).toContain('shader52 exploded');
      expect(trayUi.getByRole('button', { name: 'Use photos' })).toBeTruthy();
      // (B) Readable id but the wallpaper's TITLE getter throws.
      const hostileWallpapers = originalWallpapers.map((w) => ({ ...w }));
      const neon = hostileWallpapers.find((w) => w.wallpaperId === NEON52)! as unknown as Record<string, unknown>;
      Object.defineProperty(neon, 'title', {
        configurable: true, enumerable: true,
        get() { throw new Error('wallpaper title exploded52'); },
      });
      await setFailure({ wallpaperId: NEON52, message: 'texture52 exploded' }, hostileWallpapers);
      expect(cardTitle()).toBe(wallpaperTitleExact);
      expect(tray.container.querySelector('.tray-load-error')?.textContent).not.toContain('Neon Rain City');
      expect(tray.container.querySelector('.tray-load-error')?.textContent).toContain('texture52 exploded');
      // Heal: plain title + readable failure id -> the real title lands.
      await setFailure({ wallpaperId: NEON52, message: 'texture52 exploded' });
      await vi.waitFor(() => expect(cardTitle()).toBe(`Neon Rain City couldn’t be set as wallpaper.${selectedName ? ` (${selectedName})` : ''}`));
    } finally {
      await act(async () => {
        useAppStore.setState({ monitors: originalMonitors, wallpapers: originalWallpapers, wallpaperErrors: originalErrors });
      });
      // Round-53 #92: verify the restore INSIDE the finally (no swallow) —
      // a silently-failed restore must fail here even on the error path.
      expect(useAppStore.getState().monitors).toBe(originalMonitors);
      expect(useAppStore.getState().wallpapers).toBe(originalWallpapers);
      expect(useAppStore.getState().wallpaperErrors).toBe(originalErrors);
    }
  });
});

describe('round-56 #94/#96 Tray light loadFailed + App IME Escape + landed-suppression true sides', () => {
  it('round-56 #94 Tray LIGHT malformed settings_get: the tray light load soft-fails loadFailed=true (prior settings kept) while monitors/photo still land and the popover renders; healing settings_get + a light reload clears loadFailed and lands settings', async () => {
    const internals = (window as unknown as { __TAURI_INTERNALS__: { invoke: (cmd: string, args?: unknown) => Promise<unknown> } }).__TAURI_INTERNALS__;
    const realInvoke = internals.invoke;
    const priorSettings = useAppStore.getState().settings;
    const invokeSpy = vi.spyOn(internals, 'invoke').mockImplementation(async (cmd: string, args?: unknown) => {
      if (cmd === 'settings_get') return []; // resolved-malformed
      return realInvoke(cmd, args);
    });
    try {
      const tray = await act(async () => render(<TrayApp />));
      const trayUi = within(tray.container);
      // Light slices still land around the malformed settings slice.
      await trayUi.findByRole('button', { name: 'Next photo' });
      await vi.waitFor(() => expect(useAppStore.getState().loadFailed).toBe(true));
      expect(useAppStore.getState().settings).toBe(priorSettings);
    } finally {
      try { invokeSpy.mockRestore(); } catch { /* keep cleaning up */ }
      expect(internals.invoke).toBe(realInvoke);
    }
    // Recovery: healed backend + light reload clears the flag, lands settings.
    await act(async () => { await useAppStore.getState().refreshAll({ light: true }); });
    expect(useAppStore.getState().loadFailed).toBe(false);
    expect(useAppStore.getState().settings).toBeTruthy();
  });

  it('round-56 #94 App IME Escape leg: Escape with isComposing=true does NOT close the details drawer (IME owns the press); keyCode 229 (IME processing) likewise; a plain Escape closes it', async () => {
    await act(async () => { render(<App />); });
    await act(async () => { fireEvent.click(await screen.findByRole('button', { name: 'Details for Neon Rain City' })); });
    const drawer = () => screen.queryByRole('complementary', { name: 'Wallpaper details' });
    await vi.waitFor(() => expect(drawer()).toBeTruthy());
    // IME composition in flight: Escape confirms the composition, drawer stays.
    await act(async () => {
      document.dispatchEvent(new KeyboardEvent('keydown', { key: 'Escape', isComposing: true, bubbles: true, cancelable: true }));
    });
    expect(drawer()).toBeTruthy();
    // Legacy IME keyCode 229 (processing) also never closes.
    await act(async () => { fireEvent.keyDown(document, { key: 'Escape', keyCode: 229 }); });
    expect(drawer()).toBeTruthy();
    // Plain Escape (no composition) closes the drawer.
    await act(async () => { fireEvent.keyDown(document, { key: 'Escape' }); });
    await vi.waitFor(() => expect(drawer()).toBeNull());
  });

  it('round-56 #96 landed-suppression TRUE sides: Next / Favorite / Hide actions that THROW after landing backend-side show NO action error (landed re-read suppresses), each with backend-landed preconditions pinned first', async () => {
    const tray = await act(async () => render(<TrayApp />));
    const trayUi = within(tray.container);
    await trayUi.findByRole('button', { name: 'Next photo' });
    const realNext = useAppStore.getState().playbackNext;
    const realFavorite = useAppStore.getState().setPhotoFavorite;
    const realHide = useAppStore.getState().blacklistAndSkipPhoto;
    const backendCurrentId = async () => {
      const status = await invoke<{ currentPhotoByMonitor: Record<string, { id: string } | null> }>('photo_get_status');
      return status.currentPhotoByMonitor['DISPLAY-1']?.id ?? null;
    };
    const backendIsFavorite = async (photoId: string) => {
      const status = await invoke<{ favoritePhotos?: Array<{ id: string }> }>('photo_get_status');
      return (status.favoritePhotos ?? []).some((p) => p.id === photoId);
    };
    const restorePhoto = async (photoId: string, wasFavorite: boolean) => {
      await restoreEachInOwnTry([
        async () => { await invoke('photo_set_favorite', { photoId, favorite: true }); },
        async () => { await invoke('photo_apply_favorite', { monitorId: 'DISPLAY-1', photoId }); },
        async () => { await invoke('photo_set_favorite', { photoId, favorite: wasFavorite }); },
      ]);
      await vi.waitFor(async () => expect(await backendCurrentId()).toBe(photoId));
    };
    const noError = () => expect(tray.container.querySelector('.tray-wallpaper-error')).toBeNull();
    // Phase Next-true: advance lands, follow-up throw suppressed.
    {
      const beforeId = useAppStore.getState().photoStatus!.currentPhotoByMonitor['DISPLAY-1']!.id;
      const wasFavorite = (useAppStore.getState().photoStatus!.favoritePhotos ?? []).some((p) => p.id === beforeId);
      const nextStub = vi.fn(async (monitorId: string) => { await realNext(monitorId); throw new Error('next landed then exploded56'); });
      try {
        await act(async () => { useAppStore.setState({ playbackNext: nextStub }); });
        await act(async () => { fireEvent.click(trayUi.getByRole('button', { name: 'Next photo' })); });
        await vi.waitFor(() => expect(nextStub).toHaveBeenCalledTimes(1));
        // Landed precondition (backend truth), then suppression.
        await vi.waitFor(async () => expect(await backendCurrentId()).not.toBe(beforeId));
        await act(async () => {});
        await act(async () => {});
        noError();
      } finally {
        await restoreEachInOwnTry([
          async () => { useAppStore.setState({ playbackNext: realNext }); },
        ]);
        expect(useAppStore.getState().playbackNext).toBe(realNext);
        await restorePhoto(beforeId, wasFavorite);
      }
    }
    // Phase Favorite-true: favorite lands, throw suppressed.
    {
      const beforeId = useAppStore.getState().photoStatus!.currentPhotoByMonitor['DISPLAY-1']!.id;
      const wasFavorite = await backendIsFavorite(beforeId);
      const favStub = vi.fn(async (photoId: string, target: boolean) => { await realFavorite(photoId, target); throw new Error('favorite landed then exploded56'); });
      try {
        await act(async () => { useAppStore.setState({ setPhotoFavorite: favStub }); });
        await act(async () => { fireEvent.click(trayUi.getByRole('button', { name: /Favorite|Favorited/ })); });
        await vi.waitFor(() => expect(favStub).toHaveBeenCalledTimes(1));
        await vi.waitFor(async () => expect(await backendIsFavorite(beforeId)).toBe(!wasFavorite));
        await act(async () => {});
        await act(async () => {});
        noError();
      } finally {
        await restoreEachInOwnTry([
          async () => { useAppStore.setState({ setPhotoFavorite: realFavorite }); },
          async () => { await invoke('photo_set_favorite', { photoId: beforeId, favorite: wasFavorite }); },
        ]);
        expect(useAppStore.getState().setPhotoFavorite).toBe(realFavorite);
        await vi.waitFor(async () => expect(await backendIsFavorite(beforeId)).toBe(wasFavorite));
      }
    }
    // Phase Hide-true: skip lands (photo advances), throw suppressed.
    {
      const beforeId = useAppStore.getState().photoStatus!.currentPhotoByMonitor['DISPLAY-1']!.id;
      const wasFavorite = await backendIsFavorite(beforeId);
      const hideStub = vi.fn(async (_photoId: string) => { await realNext('DISPLAY-1'); throw new Error('hide landed then exploded56'); });
      try {
        await act(async () => { useAppStore.setState({ blacklistAndSkipPhoto: hideStub }); });
        await act(async () => { fireEvent.click(trayUi.getByRole('button', { name: 'Hide' })); });
        await vi.waitFor(() => expect(hideStub).toHaveBeenCalledTimes(1));
        await vi.waitFor(async () => expect(await backendCurrentId()).not.toBe(beforeId));
        await act(async () => {});
        await act(async () => {});
        noError();
      } finally {
        await restoreEachInOwnTry([
          async () => { useAppStore.setState({ blacklistAndSkipPhoto: realHide }); },
        ]);
        expect(useAppStore.getState().blacklistAndSkipPhoto).toBe(realHide);
        await restorePhoto(beforeId, wasFavorite);
      }
    }
  });
});
