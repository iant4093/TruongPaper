// @vitest-environment jsdom
// tests/improvements.test.tsx — load errors, scene report, drawer focus, library search/sort,
// offline notice and debounced writes, against the browser-preview mock backend.
import { afterEach, beforeAll, describe, expect, it, vi } from 'vitest';
import { act, cleanup, fireEvent, render, screen, within } from '@testing-library/react';
import { emit } from '@tauri-apps/api/event';
import { installBrowserPreviewMocksIfNeeded } from '../src/dev/mockTauri';
import { App } from '../src/App';
import { TrayApp } from '../src/tray/TrayApp';
import { useAppStore } from '../src/store/useAppStore';
import { useFeedback } from '../src/store/feedback';
import { getSettingsBusyState, setSettingsBusy } from '../src/components/settingsBusy';
import { OFFLINE_NOTICE } from '../src/lib/format';
import { WriteQueue } from '../src/lib/writeQueue';
import { sortLibrary } from '../src/components/views/AllWallpapersView';

/** Wallpaper tiles (focusable, not clickable: the highlight marks the current wallpaper). */
const tileEls = () => Array.from(document.querySelectorAll<HTMLElement>('[data-grid-select]'));

const initial = useAppStore.getState();

/** Module-registry snapshot at load (round-28 #9): snapshots are swapped
 *  immutably by setSettingsBusy, so this reference stays the pristine
 *  baseline. afterEach restores it wholesale — savingCount, hotkeyDraft,
 *  hotkeyStatus (the draft/error surface), busy flags and summaries are
 *  module state that Zustand reset + cleanup cannot reach, and a leaked
 *  draft/status from the shortcuts tests poisoned later Settings renders. */
const initialSettingsBusy = getSettingsBusyState();

const NEON_REF = 'workshop:2841928371';

/** Baseline of the SHARED mock backend, captured before any test in this
 *  file runs. The mock is installed once for the whole file, so writes that
 *  land in it (debounced slider adjustments, shortcut settings, span mode,
 *  per-display volumes) survive across tests even though `afterEach` below
 *  resets only the Zustand store — without this restore those leaks made
 *  later tests order-dependent. */
let mockBaseline: {
  settings: unknown;
  neonAdjustments: unknown;
  monitorVolumes: Array<[string, number]>;
} | null = null;

beforeAll(async () => {
  vi.spyOn(HTMLCanvasElement.prototype, 'getContext').mockImplementation(
    () => new Proxy({}, { get: (_t, prop) => (prop === 'createRadialGradient' ? () => ({ addColorStop() {} }) : () => {}) }) as never
  );
  installBrowserPreviewMocksIfNeeded();
  const { invoke } = await import('@tauri-apps/api/core');
  const wallpapers = await invoke<Array<{ wallpaperId: string; adjustments: unknown }>>('library_list_wallpapers');
  const monitors = await invoke<Array<{ monitorId: string; volume: number }>>('monitors_list');
  mockBaseline = {
    settings: structuredClone(await invoke('settings_get')),
    neonAdjustments: structuredClone(wallpapers.find((w) => w.wallpaperId === NEON_REF)!.adjustments),
    monitorVolumes: monitors.map((m) => [m.monitorId, m.volume] as [string, number]),
  };
});

afterEach(async () => {
  cleanup();
  localStorage.clear();
  // Round-28 #9: reset the settingsBusy registry (hotkeyDraft/error
  // status included above) and feedback toasts — both are module state
  // surviving cleanup()/Zustand reset across tests in this file.
  setSettingsBusy({ ...initialSettingsBusy });
  // Round-38 #14: clear confirm + confirmQueue too — a queued confirm must
  // not leak into the next test (orphan-promote).
  useFeedback.setState({ toasts: [], confirm: null, confirmQueue: [] });
  useAppStore.setState(initial, true);
  // Restore the shared mock backend, not just Zustand state (see above).
  // Each op is guarded INDIVIDUALLY: one rejected restore must neither
  // skip the remaining ops nor throw out of afterEach and mask the real
  // test result (a sequential await chain would do both).
  if (mockBaseline) {
    const { invoke } = await import('@tauri-apps/api/core');
    const restoreOps: Array<() => Promise<unknown>> = [
      () => invoke('settings_update', { settings: structuredClone(mockBaseline!.settings) }),
      () => invoke('monitor_update_adjustments', { wallpaperId: NEON_REF, adjustments: structuredClone(mockBaseline!.neonAdjustments) }),
      ...mockBaseline.monitorVolumes.map(([monitorId, volume]) => () => invoke('monitor_set_volume', { monitorId, volume })),
    ];
    for (const op of restoreOps) {
      try { await op(); } catch { /* keep restoring the rest */ }
    }
  }
});

const NEON = 'workshop:2841928371';
// Playlists sit first in the grid and are not part of the wallpaper sort.
const tileNames = () => tileEls().map((b) => b.getAttribute('aria-label')!
    // Strip the tile's suffixes (badge, then current marker) back to the title.
    .replace(/, current wallpaper$/, '').replace(/, Windows only$/, ''))
  .filter((name) => !useAppStore.getState().playlists.some((p) => p.name === name));

describe('wallpaper load errors', () => {
  const fail = (message = 'Missing scene.pkg') =>
    act(async () => { await emit('wallpaper://error', { monitorId: 'DISPLAY-2', wallpaperId: NEON, message }); });

  it('shows a dismissible card in Studio and clears it on the next change for that display', async () => {
    await act(async () => { render(<App />); });
    await screen.findByRole('button', { name: 'Details for Neon Rain City' });
    await fail();
    const card = screen.getByText(/Neon Rain City couldn.t be set as wallpaper/);
    expect(card.closest('.load-error-card')).toBeTruthy();
    // The raw backend message sits behind "Show details".
    expect(card.closest('.load-error-card')!.querySelector('details')!.open).toBe(false);
    expect(screen.getByText('Missing scene.pkg')).toBeTruthy();
    fireEvent.click(screen.getByRole('button', { name: /^Dismiss:/ }));
    expect(screen.queryByText(/couldn.t be set as wallpaper/)).toBeNull();

    await fail('again');
    expect(screen.getByText('again')).toBeTruthy();
    await act(async () => {
      await emit('wallpaper://changed', { monitorId: 'DISPLAY-2', source: { kind: 'photo_api' }, currentItem: null, transitionUsed: 'crossfade' });
    });
    expect(screen.queryByText(/couldn.t be set as wallpaper/)).toBeNull();
  });

  it('wallpaper://loaded clears the card too', async () => {
    await act(async () => { render(<App />); });
    await screen.findByRole('button', { name: 'Details for Neon Rain City' });
    await fail();
    expect(screen.getByText(/couldn.t be set as wallpaper/)).toBeTruthy();
    await act(async () => { await emit('wallpaper://loaded', { monitorId: 'DISPLAY-2', wallpaperId: NEON }); });
    expect(screen.queryByText(/couldn.t be set as wallpaper/)).toBeNull();
  });

  it('keeps the error when a different display changes, and Try again re-applies the wallpaper', async () => {
    await act(async () => { render(<App />); });
    await screen.findByRole('button', { name: 'Details for Neon Rain City' });
    await fail();
    await act(async () => {
      await emit('wallpaper://changed', { monitorId: 'DISPLAY-1', source: { kind: 'photo_api' }, currentItem: null, transitionUsed: 'crossfade' });
    });
    expect(screen.getByText(/couldn.t be set as wallpaper/)).toBeTruthy();
    // DISPLAY-2 is seeded already showing NEON, so asserting NEON after the
    // click would pass even if Try again did nothing. Move the display off
    // NEON first (keeping its workshop source, which is what the retry
    // re-applies) so the post-click NEON can only come from the retry's
    // re-apply actually landing.
    await act(async () => {
      useAppStore.setState((state) => ({
        monitors: state.monitors.map((m) => m.monitorId === 'DISPLAY-2' ? { ...m, activeWallpaperId: null } : m),
      }));
    });
    expect(useAppStore.getState().monitors.find((m) => m.monitorId === 'DISPLAY-2')?.activeWallpaperId).toBeNull();
    await act(async () => { fireEvent.click(screen.getByRole('button', { name: /^Try again:/ })); });
    expect(screen.queryByText(/couldn.t be set as wallpaper/)).toBeNull();
    expect(useAppStore.getState().monitors.find((m) => m.monitorId === 'DISPLAY-2')?.activeWallpaperId).toBe(NEON);
  });

  it('PlaybackBar retry catch: a landed apply whose follow-up threw is suppressed (no toast) after the refreshLive re-read observes the cleared failure', async () => {
    await act(async () => { render(<App />); });
    await screen.findByRole('button', { name: 'Details for Neon Rain City' });
    await act(async () => { useFeedback.setState({ toasts: [] }); });
    // The apply throws WITHOUT clearing the failure locally; only the
    // catch's refreshLive re-read observes it cleared (landed apply). If
    // the re-read were deleted, the error would remain captured and the
    // catch would toast — suppressed here only via the re-read.
    // Fakes are installed BEFORE the failure is emitted: App's
    // [pageVisible, refreshLive] effect calls refreshLive once when its
    // identity changes, and installing first keeps that spurious call
    // from dismissing the not-yet-emitted failure.
    const landedApply = vi.fn(async () => { throw new Error('follow-up refresh failed after landing'); });
    const landedRefreshLive = vi.fn(async () => {
      // Dismiss after TWO microtask hops, not synchronously and not after
      // just one tick: refreshLiveLanded itself is async, so a catch that
      // awaits only the OUTER refreshLiveLanded() call (with the inner
      // `await before.refreshLive()` deleted) would still get one
      // microtask of slack — enough for a one-hop stub's dismissal to
      // land before its error check, falsely passing. Two hops outrun
      // that one-tick slack: only the genuine inner await (the check
      // runs strictly after this stub fully resolves) sees the cleared
      // failure and suppresses the toast. A synchronous or one-hop stub
      // would pass with the inner await deleted.
      await Promise.resolve();
      await Promise.resolve();
      useAppStore.getState().dismissWallpaperError('DISPLAY-2');
    });
    await act(async () => { useAppStore.setState({ applyMonitorSource: landedApply, refreshLive: landedRefreshLive }); });
    await fail('GPU lost');
    expect(screen.getByText(/Neon Rain City couldn.t be set as wallpaper/)).toBeTruthy();
    landedRefreshLive.mockClear();
    await act(async () => { fireEvent.click(screen.getByRole('button', { name: /^Try again:/ })); });
    await vi.waitFor(() => expect(landedApply).toHaveBeenCalledWith('DISPLAY-2', { kind: 'workshop', wallpaperId: NEON }));
    await vi.waitFor(() => expect(landedRefreshLive).toHaveBeenCalled());
    await vi.waitFor(() => expect(screen.queryByText(/couldn.t be set as wallpaper/)).toBeNull());
    // No false error toast over the landed retry, and the retrying mark cleared.
    expect(useFeedback.getState().toasts.map((t) => t.message)).toEqual([]);
    expect(screen.queryByText(/Could not set wallpaper/)).toBeNull();
    expect(screen.queryByText(/follow-up refresh failed/)).toBeNull();
  });

  it('PlaybackBar retry catch: a real retry failure toasts "Could not set wallpaper" after the conclusive re-read loop and keeps the card', async () => {
    await act(async () => { render(<App />); });
    await screen.findByRole('button', { name: 'Details for Neon Rain City' });
    await act(async () => { useFeedback.setState({ toasts: [] }); });
    const failingApply = vi.fn(async () => { throw new Error('retry backend down'); });
    // Re-read lands nothing (monitor tuple unchanged, failure still
    // captured): the loop retries the conclusive re-read 3 times, then
    // toasts the real failure. (Installed before emitting, and counts
    // cleared below, for the App identity-effect reason above.)
    const noopRefreshLive = vi.fn(async () => {});
    // Round-54 #92: whole-leg try/finally heal (stub restore + identity
    // against the LIVE fns — the drawer wraps applyMonitorSource).
    const realApplyLive = useAppStore.getState().applyMonitorSource;
    const realRefreshLiveLive = useAppStore.getState().refreshLive;
    try {
    await act(async () => { useAppStore.setState({ applyMonitorSource: failingApply, refreshLive: noopRefreshLive }); });
    await fail('GPU lost twice');
    expect(screen.getByText(/Neon Rain City couldn.t be set as wallpaper/)).toBeTruthy();
    noopRefreshLive.mockClear();
    await act(async () => { fireEvent.click(screen.getByRole('button', { name: /^Try again:/ })); });
    await vi.waitFor(() => expect(useFeedback.getState().toasts.map((t) => t.message))
      .toContain('Could not set wallpaper: retry backend down'));
    expect(noopRefreshLive).toHaveBeenCalledTimes(3);
    expect(failingApply).toHaveBeenCalledWith('DISPLAY-2', { kind: 'workshop', wallpaperId: NEON });
    // The card and its captured failure survive a real failure.
    expect(screen.getByText(/Neon Rain City couldn.t be set as wallpaper/)).toBeTruthy();
    expect(useAppStore.getState().wallpaperErrors['DISPLAY-2']).toMatchObject({ message: 'GPU lost twice' });
    } finally {
      await act(async () => { useAppStore.setState({ applyMonitorSource: realApplyLive, refreshLive: realRefreshLiveLive }); });
      // Stub-gone (not identity): the drawer re-wraps restored fns by design.
      expect(useAppStore.getState().applyMonitorSource).not.toBe(failingApply);
      expect(useAppStore.getState().refreshLive).toBe(realRefreshLiveLive);
    }
  });

  it('round-45 #96: PlaybackBar retry with REJECTING refreshLive — inconclusive re-reads loop 3x, the ORIGINAL apply error toasts (not the refresh error), card survives, retrying clears', async () => {
    await act(async () => { render(<App />); });
    await screen.findByRole('button', { name: 'Details for Neon Rain City' });
    await act(async () => { useFeedback.setState({ toasts: [] }); });
    const failingApply = vi.fn(async () => { throw new Error('retry backend down96'); });
    const rejectingRefreshLive = vi.fn(async () => { throw new Error('refreshLive exploded96'); });
    // Round-54 #92: whole-leg try/finally heal (stub restore + identity
    // against the LIVE fns — the drawer wraps applyMonitorSource).
    const realApplyLive = useAppStore.getState().applyMonitorSource;
    const realRefreshLiveLive = useAppStore.getState().refreshLive;
    try {
    await act(async () => { useAppStore.setState({ applyMonitorSource: failingApply, refreshLive: rejectingRefreshLive }); });
    await fail('GPU lost96');
    expect(screen.getByText(/Neon Rain City couldn.t be set as wallpaper/)).toBeTruthy();
    rejectingRefreshLive.mockClear();
    await act(async () => { fireEvent.click(screen.getByRole('button', { name: /^Try again:/ })); });
    await vi.waitFor(() => expect(useFeedback.getState().toasts.map((t) => t.message))
      .toContain('Could not set wallpaper: retry backend down96'));
    // Each of the 3 conclusive-loop attempts re-reads (and rejects):
    // a rejection is inconclusive (false), never landed, never fatal.
    expect(rejectingRefreshLive).toHaveBeenCalledTimes(3);
    expect(failingApply).toHaveBeenCalledWith('DISPLAY-2', { kind: 'workshop', wallpaperId: NEON });
    // The toast carries the APPLY error verbatim — the refreshLive
    // rejection must not mask it or escape as its own toast.
    expect(useFeedback.getState().toasts.map((t) => t.message).join(' | ')).not.toContain('refreshLive exploded96');
    // Card + captured failure survive; retrying mark cleared (button live).
    expect(screen.getByText(/Neon Rain City couldn.t be set as wallpaper/)).toBeTruthy();
    expect(useAppStore.getState().wallpaperErrors['DISPLAY-2']).toMatchObject({ message: 'GPU lost96' });
    expect((screen.getByRole('button', { name: /^Try again:/ }) as HTMLButtonElement).disabled).toBe(false);
    } finally {
      await act(async () => { useAppStore.setState({ applyMonitorSource: realApplyLive, refreshLive: realRefreshLiveLive }); });
      // Stub-gone (not identity): the drawer re-wraps restored fns by design.
      expect(useAppStore.getState().applyMonitorSource).not.toBe(failingApply);
      expect(useAppStore.getState().refreshLive).toBe(realRefreshLiveLive);
    }
  });

  it('round-46 #96: PlaybackBar hostile wallpaperErrors — a throwing entry getter degrades only that entry (the good display’s card still renders); foreign map shapes render no cards and never throw', async () => {
    await act(async () => { render(<App />); });
    await screen.findByRole('button', { name: 'Details for Neon Rain City' });
    const hostileErrors: Record<string, unknown> = {
      'DISPLAY-2': { wallpaperId: NEON, message: 'GPU lost hostile96' },
    };
    Object.defineProperty(hostileErrors, 'DISPLAY-1', {
      configurable: true, enumerable: true,
      get() { throw new Error('wallpaperErrors entry getter exploded96'); },
    });
    await act(async () => { useAppStore.setState({ wallpaperErrors: hostileErrors as never }); });
    await act(async () => {});
    // The good entry still renders its card; the hostile entry degrades
    // to dropped (no card, no throw through the render).
    expect(screen.getByText(/Neon Rain City couldn.t be set as wallpaper/)).toBeTruthy();
    expect(screen.getByText('GPU lost hostile96')).toBeTruthy();
    expect(screen.getAllByRole('button', { name: /^Try again:/ })).toHaveLength(1);
    // Foreign map shapes: no cards, bar survives.
    for (const foreign of ['not-a-map', ['array-entry'], null, 42] as never[]) {
      await act(async () => { useAppStore.setState({ wallpaperErrors: foreign }); });
      await act(async () => {});
      expect(screen.queryByText(/couldn.t be set as wallpaper/)).toBeNull();
      expect(screen.getByRole('button', { name: 'Details for Neon Rain City' })).toBeTruthy();
    }
    // Healthy map again: the card path still works after the hostile legs.
    await act(async () => { await fail('GPU lost healed96'); });
    expect(screen.getByText(/Neon Rain City couldn.t be set as wallpaper/)).toBeTruthy();
  });

  it('round-49 #96: PlaybackBar throwing WALLPAPERID entry — a wallpapers entry whose wallpaperId getter throws, AHEAD of the failed wallpaper, does not break the load-error card title lookup (the good entry matches and titles the card; bar survives)', async () => {
    await act(async () => { render(<App />); });
    await screen.findByRole('button', { name: 'Details for Neon Rain City' });
    const originalWallpapers = useAppStore.getState().wallpapers;
    const throwingEntry: Record<string, unknown> = { title: 'Boom49', type: 'video' };
    Object.defineProperty(throwingEntry, 'wallpaperId', {
      configurable: true, enumerable: true,
      get() { throw new Error('wallpaperId entry getter exploded49'); },
    });
    // The throwing entry sits FIRST: a raw find(w => w.wallpaperId === id)
    // would throw on it and take the whole card (or bar) down; the
    // per-entry guarded find must skip it and match NEON by its title.
    await act(async () => {
      useAppStore.setState({
        wallpapers: [throwingEntry as never, ...originalWallpapers],
        wallpaperErrors: { 'DISPLAY-2': { wallpaperId: NEON, message: 'GPU lost wpe49' } } as never,
      });
    });
    await act(async () => {});
    expect(screen.getByText(/Neon Rain City couldn.t be set as wallpaper/)).toBeTruthy();
    expect(screen.getByText('GPU lost wpe49')).toBeTruthy();
    expect(document.querySelector('.playback-bar')).toBeTruthy(); // the bar itself survives
    // Heal: the original list renders the same card (no wedge).
    await act(async () => { useAppStore.setState({ wallpapers: originalWallpapers }); });
    await act(async () => {});
    expect(screen.getByText(/Neon Rain City couldn.t be set as wallpaper/)).toBeTruthy();
  });

  it('round-51 #96: PlaybackBar throwing FAILURE-ENTRY wallpaperId — the wallpaperErrors entry itself carries a throwing wallpaperId getter: the card degrades to the generic “Wallpaper” title (message still shown, bar survives, no render throw); healing the entry restores the Neon title', async () => {
    await act(async () => { render(<App />); });
    await screen.findByRole('button', { name: 'Details for Neon Rain City' });
    const originalErrors = useAppStore.getState().wallpaperErrors;
    const throwingFailure: Record<string, unknown> = { message: 'GPU lost fe96' };
    Object.defineProperty(throwingFailure, 'wallpaperId', {
      configurable: true, enumerable: true,
      get() { throw new Error('failure wallpaperId exploded96'); },
    });
    await act(async () => {
      useAppStore.setState({ wallpaperErrors: { 'DISPLAY-2': throwingFailure } as never });
    });
    await act(async () => {});
    // Guarded per-entry read: unknown wallpaperId → generic title, the
    // failure message still renders, and the bar itself survives.
    expect(screen.getByText(/Wallpaper couldn.t be set as wallpaper/)).toBeTruthy();
    expect(screen.getByText('GPU lost fe96')).toBeTruthy();
    expect(document.querySelector('.playback-bar')).toBeTruthy();
    expect(screen.queryByText(/Neon Rain City couldn.t be set as wallpaper/)).toBeNull();
    // Heal: a plain entry for NEON titles the card again.
    await act(async () => {
      useAppStore.setState({ wallpaperErrors: { 'DISPLAY-2': { wallpaperId: NEON, message: 'GPU lost healed96fe' } } as never });
    });
    await act(async () => {});
    expect(screen.getByText(/Neon Rain City couldn.t be set as wallpaper/)).toBeTruthy();
    expect(screen.getByText('GPU lost healed96fe')).toBeTruthy();
    await act(async () => { useAppStore.setState({ wallpaperErrors: originalErrors }); });
  });

  it('round-46 #96: PlaybackBar hostile activeSource — a throwing/null activeSource on the selected monitor degrades to no-rotation info (bar renders, Next disabled, hint shows); healing restores rotation', async () => {
    await act(async () => { render(<App />); });
    await screen.findByRole('button', { name: 'Details for Neon Rain City' });
    await act(async () => { useAppStore.getState().selectMonitor('DISPLAY-1'); });
    const originalMonitors = useAppStore.getState().monitors;
    const nextBtn = () => document.querySelector('[data-playback-action="next"]') as HTMLButtonElement;
    const nowPlayingTitle = () => document.querySelector('.now-playing-title')?.textContent;
    // Round-55 #92: whole-leg try/finally heal — a mid-leg assert failure
    // must restore the real monitors even if the in-body heal (Phase C)
    // never runs, or the hostile seed leaks into later tests.
    try {
    // Phase A — throwing activeSource getter on the selected monitor.
    {
      const hostile = { ...originalMonitors[0] };
      Object.defineProperty(hostile, 'activeSource', {
        configurable: true, enumerable: true,
        get() { throw new Error('activeSource getter exploded96'); },
      });
      await act(async () => {
        useAppStore.setState({ monitors: [hostile, ...originalMonitors.slice(1)] as never });
      });
      await act(async () => {});
      // Whole-selector guard: bar renders degraded — no rotation, the
      // photos/playlists hint shows, title falls back, shell survives.
      expect(nowPlayingTitle()).toBe('No wallpaper selected');
      expect(nextBtn().disabled).toBe(true);
      expect(screen.getByText('Next is for photos and playlists.')).toBeTruthy();
      expect(document.querySelector('.playback-bar')).toBeTruthy();
    }
    // Phase B — null activeSource: same degradation, no throw.
    {
      const nulled = { ...originalMonitors[0], activeSource: null };
      await act(async () => {
        useAppStore.setState({ monitors: [nulled, ...originalMonitors.slice(1)] as never });
      });
      await act(async () => {});
      // Null source: the whole-selector guard falls back, and the
      // fallback still resolves the display's current PHOTO (title from
      // the photo path) — but kind is undefined so rotation stays off.
      expect(nowPlayingTitle()).toBe('Bald Mountain 11/1');
      expect(nextBtn().disabled).toBe(true);
      expect(screen.getByText('Next is for photos and playlists.')).toBeTruthy();
    }
    // Phase C — heal: original monitors restore rotation (DISPLAY-1 is
    // photo_api seeded, so Next enables and the title returns).
    await act(async () => { useAppStore.setState({ monitors: originalMonitors }); });
    await act(async () => {});
    await vi.waitFor(() => expect(nextBtn().disabled).toBe(false));
    expect(nowPlayingTitle()).not.toBe('No wallpaper selected');
    } finally {
      try { await act(async () => { useAppStore.setState({ monitors: originalMonitors }); }); } catch { /* keep cleaning up */ }
      expect(useAppStore.getState().monitors).toBe(originalMonitors);
    }
  });

  it('round-47 #96: App surviving-entry THROWING MESSAGE — an entry whose message getter throws renders its card with the fallback text while the good entry’s card renders verbatim (2 cards, no throw)', async () => {
    await act(async () => { render(<App />); });
    await screen.findByRole('button', { name: 'Details for Neon Rain City' });
    const throwingMessage: Record<string, unknown> = { wallpaperId: NEON };
    Object.defineProperty(throwingMessage, 'message', {
      configurable: true, enumerable: true,
      get() { throw new Error('message getter exploded96'); },
    });
    const originalErrors = useAppStore.getState().wallpaperErrors;
    // Round-55 #92: whole-leg try/finally heal (twin above) — the hostile
    // wallpaperErrors seed must be restored even on a mid-leg failure.
    try {
    await act(async () => {
      useAppStore.setState({
        wallpaperErrors: {
          'DISPLAY-1': throwingMessage,
          'DISPLAY-2': { wallpaperId: NEON, message: 'GPU lost app47' },
        } as never,
      });
    });
    await act(async () => {});
    // Both cards render: the throwing-message entry degrades to the
    // fallback sentence (never a render throw over the whole bar), the
    // surviving good entry shows its verbatim backend message.
    expect(screen.getAllByText(/Neon Rain City couldn.t be set as wallpaper/)).toHaveLength(2);
    expect(screen.getByText('Wallpaper failed to load')).toBeTruthy();
    expect(screen.getByText('GPU lost app47')).toBeTruthy();
    expect(screen.getAllByRole('button', { name: /^Try again:/ })).toHaveLength(2);
    expect(screen.getByRole('button', { name: 'Details for Neon Rain City' })).toBeTruthy();
    } finally {
      try { await act(async () => { useAppStore.setState({ wallpaperErrors: originalErrors }); }); } catch { /* keep cleaning up */ }
      expect(useAppStore.getState().wallpaperErrors).toBe(originalErrors);
    }
  });

  it('shows the same line in the tray popover and its Try again retries the display source', async () => {
    await act(async () => { render(<TrayApp />); });
    await screen.findByRole('button', { name: 'Next photo' });
    await act(async () => { useAppStore.getState().selectMonitor('DISPLAY-2'); });
    await act(async () => { await emit('wallpaper://error', { monitorId: 'DISPLAY-2', wallpaperId: NEON, message: 'GPU lost' }); });
    expect(screen.getByText(/Neon Rain City couldn.t be set as wallpaper/)).toBeTruthy();
    expect(screen.getByText('GPU lost')).toBeTruthy();
    expect(screen.getByRole('button', { name: /^Try again:/ })).toBeTruthy();

    // Non-vacuous retry: DISPLAY-2 is seeded already on NEON, so move it off
    // (source stays the NEON workshop source the tray retry re-applies) and
    // require the click to land it back on NEON and clear the card.
    await act(async () => {
      useAppStore.setState((state) => ({
        monitors: state.monitors.map((m) => m.monitorId === 'DISPLAY-2' ? { ...m, activeWallpaperId: null } : m),
      }));
    });
    expect(useAppStore.getState().monitors.find((m) => m.monitorId === 'DISPLAY-2')?.activeWallpaperId).toBeNull();
    await act(async () => { fireEvent.click(screen.getByRole('button', { name: /^Try again:/ })); });
    await vi.waitFor(() => expect(screen.queryByText(/couldn.t be set as wallpaper/)).toBeNull());
    expect(useAppStore.getState().monitors.find((m) => m.monitorId === 'DISPLAY-2')?.activeWallpaperId).toBe(NEON);

    // Landed-check leg: the retry apply REJECTS but the failure it captured
    // is already gone (the apply landed and only a follow-up threw). TrayApp
    // must re-read live state and NOT surface the rejection as an error.
    // The fake apply must NOT pre-dismiss the error locally: the dismissal
    // happens ONLY inside the fake refreshLive re-read (simulating the
    // fresh snapshot observing the landed/cleared failure), so deleting
    // the `await refreshLive()` from the tray catch FAILS this leg — the
    // captured error would still be present at the landed check and the
    // rejection would surface as the action error.
    await act(async () => { await emit('wallpaper://error', { monitorId: 'DISPLAY-2', wallpaperId: NEON, message: 'GPU lost again' }); });
    expect(screen.getByText(/Neon Rain City couldn.t be set as wallpaper/)).toBeTruthy();
    const landedApply = vi.fn(async () => {
      throw new Error('follow-up refresh failed after landing');
    });
    const landedRefreshLive = vi.fn(async () => {
      // Async-only dismissal (round-20 #93): deleting `await refreshLive()`
      // from the tray catch would run the landed check while the captured
      // error is still present and surface 'follow-up refresh failed' —
      // only the awaited re-read suppresses it.
      await Promise.resolve();
      useAppStore.getState().dismissWallpaperError('DISPLAY-2');
    });
    await act(async () => { useAppStore.setState({ applyMonitorSource: landedApply, refreshLive: landedRefreshLive }); });
    await act(async () => { fireEvent.click(screen.getByRole('button', { name: /^Try again:/ })); });
    await vi.waitFor(() => expect(landedApply).toHaveBeenCalledWith('DISPLAY-2', { kind: 'workshop', wallpaperId: NEON }));
    // The re-read itself is required and must have run before suppression.
    await vi.waitFor(() => expect(landedRefreshLive).toHaveBeenCalled());
    await vi.waitFor(() => expect(screen.queryByText(/couldn.t be set as wallpaper/)).toBeNull());
    expect(document.querySelector('.tray-wallpaper-error')?.textContent ?? '').not.toContain('follow-up refresh failed');
    expect(screen.queryByText(/follow-up refresh failed/)).toBeNull();
    await act(async () => { useAppStore.setState({ refreshLive: initial.refreshLive }); });

    // Contrast leg: a retry that rejects WITHOUT the captured failure
    // clearing must surface its error and keep the card. (Restore the real
    // apply first so this leg's no-clear is the fake's doing, not residue.)
    await act(async () => { await emit('wallpaper://error', { monitorId: 'DISPLAY-2', wallpaperId: NEON, message: 'GPU lost twice' }); });
    const failingApply = vi.fn(async () => { throw new Error('retry backend down'); });
    await act(async () => { useAppStore.setState({ applyMonitorSource: failingApply }); });
    await act(async () => { fireEvent.click(screen.getByRole('button', { name: /^Try again:/ })); });
    await vi.waitFor(() => expect(document.querySelector('.tray-wallpaper-error')?.textContent).toContain('retry backend down'));
    expect(screen.getByText(/Neon Rain City couldn.t be set as wallpaper/)).toBeTruthy();
    await act(async () => { useAppStore.setState({ applyMonitorSource: initial.applyMonitorSource }); });
    await act(async () => { fireEvent.click(screen.getByRole('button', { name: /^Dismiss:/ })); });
    expect(screen.queryByText(/couldn.t be set as wallpaper/)).toBeNull();
  });

  it('round-53 #96: PlaybackBar retry SYNC-THROW — a synchronously throwing applyMonitorSource routes into the retry catch (toast with the sync error after the 3x conclusive re-read), clears the retrying mark, keeps the card; healing the stub lets the retry dismiss', async () => {
    await act(async () => { render(<App />); });
    await screen.findByRole('button', { name: 'Details for Neon Rain City' });
    await act(async () => { useFeedback.setState({ toasts: [] }); });
    const syncApply = vi.fn((() => { throw new Error('sync apply exploded96'); }) as never);
    const noopRefreshLive = vi.fn(async () => {});
    // Round-54 #92: whole-leg try/finally heal — the hostile stubs are
    // restored (and identity-verified) even when an assert throws. The
    // restore target is the LIVE fn captured now (the drawer wraps
    // applyMonitorSource on mount, so it differs from the load snapshot).
    const realApplyLive = useAppStore.getState().applyMonitorSource;
    const realRefreshLiveLive = useAppStore.getState().refreshLive;
    try {
      await act(async () => { useAppStore.setState({ applyMonitorSource: syncApply as never, refreshLive: noopRefreshLive }); });
      await fail('GPU lost sync96');
      expect(screen.getByText(/Neon Rain City couldn.t be set as wallpaper/)).toBeTruthy();
      noopRefreshLive.mockClear();
      await act(async () => { fireEvent.click(screen.getByRole('button', { name: /^Try again:/ })); });
      await vi.waitFor(() => expect(useFeedback.getState().toasts.map((t) => t.message))
        .toContain('Could not set wallpaper: sync apply exploded96'));
      expect(noopRefreshLive).toHaveBeenCalledTimes(3); // conclusive loop exhausted, same as async rejection
      expect(syncApply).toHaveBeenCalledWith('DISPLAY-2', { kind: 'workshop', wallpaperId: NEON });
      expect(screen.getByText(/Neon Rain City couldn.t be set as wallpaper/)).toBeTruthy(); // card survives
      expect((screen.getByRole('button', { name: /^Try again:/ }) as HTMLButtonElement).disabled).toBe(false); // mark cleared in finally
    } finally {
      await act(async () => { useAppStore.setState({ applyMonitorSource: realApplyLive, refreshLive: realRefreshLiveLive }); });
      // Stub-gone (not identity): the drawer subscription re-wraps any
      // restored applyMonitorSource by design, so exact identity is
      // unstable — the hostile stub itself must be gone.
      expect(useAppStore.getState().applyMonitorSource).not.toBe(syncApply);
      expect(useAppStore.getState().refreshLive).toBe(realRefreshLiveLive);
    }
    // Heal: the real apply retries clean and dismisses the captured error.
    await act(async () => { fireEvent.click(screen.getByRole('button', { name: /^Try again:/ })); });
    await vi.waitFor(() => expect(screen.queryByText(/couldn.t be set as wallpaper/)).toBeNull());
  });

  it('round-53 #96: Tray retry SYNC-THROW — a synchronously throwing applyMonitorSource lands in the tray action error (not an escape), clears the retrying mark, keeps the card; healing retries clean', async () => {
    await act(async () => { render(<TrayApp />); });
    await screen.findByRole('button', { name: 'Next photo' });
    await act(async () => { useAppStore.getState().selectMonitor('DISPLAY-2'); });
    const syncApply = vi.fn((() => { throw new Error('sync tray apply exploded96'); }) as never);
    await act(async () => { useAppStore.setState({ applyMonitorSource: syncApply as never }); });
    try {
      await emit('wallpaper://error', { monitorId: 'DISPLAY-2', wallpaperId: NEON, message: 'GPU lost tray sync96' });
      expect(screen.getByText(/Neon Rain City couldn.t be set as wallpaper/)).toBeTruthy();
      await act(async () => { fireEvent.click(screen.getByRole('button', { name: /^Try again:/ })); });
      await vi.waitFor(() => expect(document.querySelector('.tray-wallpaper-error')?.textContent).toContain('sync tray apply exploded96'));
      expect(syncApply).toHaveBeenCalledWith('DISPLAY-2', { kind: 'workshop', wallpaperId: NEON });
      expect(screen.getByText(/Neon Rain City couldn.t be set as wallpaper/)).toBeTruthy(); // card survives
      expect((screen.getByRole('button', { name: /^Try again:/ }) as HTMLButtonElement).disabled).toBe(false); // retrying mark cleared
    } finally {
      await act(async () => { useAppStore.setState({ applyMonitorSource: initial.applyMonitorSource }); });
    }
    await act(async () => { fireEvent.click(screen.getByRole('button', { name: /^Try again:/ })); });
    await vi.waitFor(() => expect(screen.queryByText(/couldn.t be set as wallpaper/)).toBeNull());
  });

  it('round-53 #96: PlaybackBar runOnce PAUSE sync-throw — a synchronously throwing setPlaybackPaused surfaces via runOnce\'s rejected chain as the Could-not-change-playback toast, pending clears (button live); healing pauses for real', async () => {
    await act(async () => { render(<App />); });
    await screen.findByRole('button', { name: 'Details for Neon Rain City' });
    await act(async () => { useFeedback.setState({ toasts: [] }); });
    const syncPause = vi.fn((() => { throw new Error('sync pause exploded96'); }) as never);
    await act(async () => { useAppStore.setState({ setPlaybackPaused: syncPause as never }); });
    const pauseBtn = () => document.querySelector('[data-playback-action="pause"]') as HTMLButtonElement;
    expect(pauseBtn().textContent).toContain('Pause');
    expect(pauseBtn().disabled).toBe(false);
    try {
      await act(async () => { fireEvent.click(pauseBtn()); });
      await vi.waitFor(() => expect(useFeedback.getState().toasts.map((t) => t.message))
        .toContain('Could not change playback: sync pause exploded96'));
      expect(syncPause).toHaveBeenCalledWith(true, 'DISPLAY-1');
      expect(pauseBtn().disabled).toBe(false); // runOnce finally cleared pending (not wedged)
      expect(pauseBtn().textContent).toContain('Pause'); // state unchanged
    } finally {
      await act(async () => { useAppStore.setState({ setPlaybackPaused: initial.setPlaybackPaused }); });
    }
    await act(async () => { fireEvent.click(pauseBtn()); });
    await vi.waitFor(() => expect(pauseBtn().textContent).toContain('Resume'));
  });

  it('round-54 #96: PlaybackBar EMPTY-STRING selectedMonitorId — \'\' never matches an entry: the bar falls back to monitors[0] (DISPLAY-1) and its Pause targets DISPLAY-1, never \'\'', async () => {
    await act(async () => { render(<App />); });
    await screen.findByRole('button', { name: 'Details for Neon Rain City' });
    const realPause = useAppStore.getState().setPlaybackPaused;
    const spyPause = vi.fn(async () => {});
    await act(async () => { useAppStore.setState({ setPlaybackPaused: spyPause as never, selectedMonitorId: '' }); });
    try {
      const pauseBtn = () => document.querySelector('[data-playback-action="pause"]') as HTMLButtonElement;
      expect(pauseBtn()).toBeTruthy();
      // State-agnostic toggle expectation: the shared backend may already
      // hold DISPLAY-1 paused from an earlier leg — expect the NEGATION of
      // the live paused flag, targeted at DISPLAY-1 (fallback), never ''.
      const wasPaused = !!useAppStore.getState().monitors.find((m) => m.monitorId === 'DISPLAY-1')?.userPaused;
      await act(async () => { fireEvent.click(pauseBtn()); });
      await vi.waitFor(() => expect(spyPause).toHaveBeenCalledTimes(1));
      expect(spyPause).toHaveBeenCalledWith(!wasPaused, 'DISPLAY-1'); // monitors[0] fallback, never ''
      expect(spyPause).not.toHaveBeenCalledWith(expect.anything(), '');
      // Healing the selection to the real first monitor keeps the same target.
      await act(async () => { useAppStore.setState({ selectedMonitorId: 'DISPLAY-1' }); });
      await act(async () => { fireEvent.click(pauseBtn()); });
      await vi.waitFor(() => expect(spyPause).toHaveBeenCalledTimes(2));
      expect(spyPause).toHaveBeenLastCalledWith(!wasPaused, 'DISPLAY-1');
    } finally {
      await act(async () => { useAppStore.setState({ setPlaybackPaused: realPause, selectedMonitorId: initial.selectedMonitorId }); });
    }
    expect(useAppStore.getState().setPlaybackPaused).toBe(realPause);
  });

  it('round-53 #96: Tray UNCHANGED-error identity-dismiss — a successful tray retry with NO mid-flight error replacement dismisses the captured error instance at settle (card gone, no action error)', async () => {
    await act(async () => { render(<TrayApp />); });
    await screen.findByRole('button', { name: 'Next photo' });
    await act(async () => { useAppStore.getState().selectMonitor('DISPLAY-2'); });
    const realApply = useAppStore.getState().applyMonitorSource;
    let release!: () => void;
    const gate = new Promise<void>((resolve) => { release = resolve; });
    const gatedApply = vi.fn(async () => { await gate; });
    await act(async () => { useAppStore.setState({ applyMonitorSource: gatedApply }); });
    try {
      await emit('wallpaper://error', { monitorId: 'DISPLAY-2', wallpaperId: NEON, message: 'Tray GPU lost unchanged96' });
      expect(await screen.findByText(/couldn.t be set as wallpaper/)).toBeTruthy();
      const failureAtStart = useAppStore.getState().wallpaperErrors['DISPLAY-2'];
      expect(failureAtStart).toBeTruthy();
      await act(async () => { fireEvent.click(screen.getByRole('button', { name: /^Try again:/ })); });
      await vi.waitFor(() => expect(gatedApply).toHaveBeenCalledTimes(1));
      // No replacement: the live entry is still the captured instance.
      expect(useAppStore.getState().wallpaperErrors['DISPLAY-2']).toBe(failureAtStart);
      await act(async () => { release(); });
      await vi.waitFor(() => expect(useAppStore.getState().wallpaperErrors['DISPLAY-2']).toBeUndefined());
      expect(screen.queryByText(/couldn.t be set as wallpaper/)).toBeNull();
      expect(document.querySelector('.tray-wallpaper-error')?.textContent ?? '').toBe('');
    } finally {
      release();
      await act(async () => { useAppStore.setState({ applyMonitorSource: realApply }); });
    }
  });

  it('round-43 #96: PlaybackBar fresh-error-mid-retry IDENTITY dismissal — a fresh error landing during the retry survives the settle; an unchanged error is dismissed', async () => {
    await act(async () => { render(<App />); });
    await screen.findByRole('button', { name: 'Details for Neon Rain City' });
    const realApply = useAppStore.getState().applyMonitorSource;
    let release!: () => void;
    const gate = new Promise<void>((resolve) => { release = resolve; });
    const gatedApply = vi.fn(async () => { await gate; });
    await act(async () => { useAppStore.setState({ applyMonitorSource: gatedApply }); });
    try {
      await fail('GPU lost first43');
      const firstFailure = useAppStore.getState().wallpaperErrors['DISPLAY-2'];
      expect(firstFailure).toBeTruthy();
      await act(async () => { fireEvent.click(screen.getByRole('button', { name: /^Try again:/ })); });
      await vi.waitFor(() => expect(gatedApply).toHaveBeenCalledTimes(1));
      // A FRESH error object lands mid-retry (a new failure episode).
      const freshFailure = { wallpaperId: NEON, message: 'GPU lost fresh43' } as never;
      await act(async () => {
        useAppStore.setState((s) => ({ wallpaperErrors: { ...s.wallpaperErrors, 'DISPLAY-2': freshFailure } }));
      });
      await act(async () => { release(); });
      await act(async () => {});
      // Identity settle: the fresh error is NOT the instance captured
      // at retry start, so it survives — same object, card showing it.
      expect(useAppStore.getState().wallpaperErrors['DISPLAY-2']).toBe(freshFailure);
      expect(screen.getByText(/GPU lost fresh43/)).toBeTruthy();
      // Control: a second retry with NO mid-flight replacement
      // dismisses the (now captured) fresh error at settle.
      await act(async () => { fireEvent.click(screen.getByRole('button', { name: /^Try again:/ })); });
      await vi.waitFor(() => expect(useAppStore.getState().wallpaperErrors['DISPLAY-2']).toBeUndefined());
      expect(screen.queryByText(/couldn.t be set as wallpaper/)).toBeNull();
    } finally {
      release();
      await act(async () => { useAppStore.setState({ applyMonitorSource: realApply }); });
    }
  });

  it('round-43 #96: Tray fresh-error-mid-retry IDENTITY dismissal — a fresh error landing during the tray retry survives the settle', async () => {
    await act(async () => { render(<TrayApp />); });
    await screen.findByRole('button', { name: 'Next photo' });
    await act(async () => { useAppStore.getState().selectMonitor('DISPLAY-2'); });
    const realApply = useAppStore.getState().applyMonitorSource;
    let release!: () => void;
    const gate = new Promise<void>((resolve) => { release = resolve; });
    const gatedApply = vi.fn(async () => { await gate; });
    await act(async () => { useAppStore.setState({ applyMonitorSource: gatedApply }); });
    try {
      await emit('wallpaper://error', { monitorId: 'DISPLAY-2', wallpaperId: NEON, message: 'Tray GPU lost first43' });
      expect(await screen.findByText(/couldn.t be set as wallpaper/)).toBeTruthy();
      await act(async () => { fireEvent.click(screen.getByRole('button', { name: /^Try again:/ })); });
      await vi.waitFor(() => expect(gatedApply).toHaveBeenCalledTimes(1));
      const freshFailure = { wallpaperId: NEON, message: 'Tray GPU lost fresh43' } as never;
      await act(async () => {
        useAppStore.setState((s) => ({ wallpaperErrors: { ...s.wallpaperErrors, 'DISPLAY-2': freshFailure } }));
      });
      await act(async () => { release(); });
      await act(async () => {});
      expect(useAppStore.getState().wallpaperErrors['DISPLAY-2']).toBe(freshFailure);
      expect(screen.getByText(/Tray GPU lost fresh43/)).toBeTruthy();
    } finally {
      release();
      await act(async () => { useAppStore.setState({ applyMonitorSource: realApply }); });
    }
  });

  it('round-43 #96: Tray retry catch guards — refreshLive REJECTS (apply error still surfaces), seq SWITCHED mid-flight suppresses, CancelledError suppresses', async () => {
    await act(async () => { render(<TrayApp />); });
    await screen.findByRole('button', { name: 'Next photo' });
    await act(async () => { useAppStore.getState().selectMonitor('DISPLAY-2'); });
    const realApply = useAppStore.getState().applyMonitorSource;
    const realRefreshLive = useAppStore.getState().refreshLive;
    const { CancelledError } = await import('../src/store/feedback');
    try {
      // (a) refreshLive REJECTS during the catch re-read: the landed
      // check still runs (error present → not landed) and the APPLY
      // error surfaces — never the refresh error, never a throw out.
      await emit('wallpaper://error', { monitorId: 'DISPLAY-2', wallpaperId: NEON, message: 'Tray catch A43' });
      expect(await screen.findByText(/couldn.t be set as wallpaper/)).toBeTruthy();
      const failingApply = vi.fn(async () => { throw new Error('apply exploded A43'); });
      const rejectingRefresh = vi.fn(async () => { throw new Error('refresh exploded A43'); });
      await act(async () => { useAppStore.setState({ applyMonitorSource: failingApply, refreshLive: rejectingRefresh }); });
      await act(async () => { fireEvent.click(screen.getByRole('button', { name: /^Try again:/ })); });
      await vi.waitFor(() => expect(document.querySelector('.tray-wallpaper-error')?.textContent).toContain('apply exploded A43'));
      expect(document.querySelector('.tray-wallpaper-error')?.textContent).not.toContain('refresh exploded A43');
      await act(async () => { useAppStore.setState({ refreshLive: realRefreshLive }); });
      await act(async () => { fireEvent.click(screen.getByRole('button', { name: /^Dismiss:/ })); });

      // (b) seq SWITCHED mid-flight: display switches while the gated
      // apply is in flight; its later rejection must NOT publish an
      // action error onto the newly displayed monitor.
      await emit('wallpaper://error', { monitorId: 'DISPLAY-2', wallpaperId: NEON, message: 'Tray catch B43' });
      expect(await screen.findByText(/couldn.t be set as wallpaper/)).toBeTruthy();
      let rejectGated!: (e: unknown) => void;
      const gated = new Promise<unknown>((_resolve, reject) => { rejectGated = reject; });
      const gatedApply = vi.fn(async (): Promise<void> => { await gated; });
      await act(async () => { useAppStore.setState({ applyMonitorSource: gatedApply }); });
      await act(async () => { fireEvent.click(screen.getByRole('button', { name: /^Try again:/ })); });
      await vi.waitFor(() => expect(gatedApply).toHaveBeenCalledTimes(1));
      await act(async () => { useAppStore.getState().selectMonitor('DISPLAY-1'); });
      await act(async () => { rejectGated(new Error('late apply failure B43')); });
      await act(async () => {});
      expect(document.querySelector('.tray-wallpaper-error')?.textContent ?? '').not.toContain('late apply failure B43');
      await act(async () => { useAppStore.getState().selectMonitor('DISPLAY-2'); });
      await act(async () => { fireEvent.click(screen.getByRole('button', { name: /^Dismiss:/ })); });

      // (c) CancelledError rejection: suppressed like a superseded
      // attempt — no action error, card kept for a deliberate retry.
      await emit('wallpaper://error', { monitorId: 'DISPLAY-2', wallpaperId: NEON, message: 'Tray catch C43' });
      expect(await screen.findByText(/couldn.t be set as wallpaper/)).toBeTruthy();
      const cancelledApply = vi.fn(async () => { throw new CancelledError(); });
      await act(async () => { useAppStore.setState({ applyMonitorSource: cancelledApply }); });
      await act(async () => { fireEvent.click(screen.getByRole('button', { name: /^Try again:/ })); });
      await vi.waitFor(() => expect(cancelledApply).toHaveBeenCalledTimes(1));
      await act(async () => {});
      expect(document.querySelector('.tray-wallpaper-error')).toBeNull();
      expect(screen.getByText(/couldn.t be set as wallpaper/)).toBeTruthy();
    } finally {
      await act(async () => { useAppStore.setState({ applyMonitorSource: realApply, refreshLive: realRefreshLive }); });
    }
  });
});

describe('tray settle witnesses (round-44)', () => {
  it('round-44 #96: Tray retry — the landed verdict AWAITS refreshLive (gated witness: no error while the re-read is pending, dismissal inside it suppresses)', async () => {
    await act(async () => { render(<TrayApp />); });
    await screen.findByRole('button', { name: 'Next photo' });
    await act(async () => { useAppStore.getState().selectMonitor('DISPLAY-2'); });
    const realApply = useAppStore.getState().applyMonitorSource;
    const realRefreshLive = useAppStore.getState().refreshLive;
    try {
      await emit('wallpaper://error', { monitorId: 'DISPLAY-2', wallpaperId: NEON, message: 'Tray settle W44' });
      expect(await screen.findByText(/couldn.t be set as wallpaper/)).toBeTruthy();
      const failingApply = vi.fn(async () => { throw new Error('follow-up failed W44'); });
      let releaseRefresh!: () => void;
      const refreshGate = new Promise<void>((resolve) => { releaseRefresh = resolve; });
      const gatedRefreshLive = vi.fn(async () => {
        await refreshGate;
        // The dismissal lands ONLY inside the awaited re-read.
        useAppStore.getState().dismissWallpaperError('DISPLAY-2');
      });
      await act(async () => { useAppStore.setState({ applyMonitorSource: failingApply, refreshLive: gatedRefreshLive }); });
      await act(async () => { fireEvent.click(screen.getByRole('button', { name: /^Try again:/ })); });
      await vi.waitFor(() => expect(gatedRefreshLive).toHaveBeenCalledTimes(1));
      // Mid-gate witness: the catch is suspended awaiting refreshLive —
      // no error may surface yet, and the captured card is still there
      // (the landed check has not run). A catch that forgot to await
      // would run the check now, find the error present, and surface
      // 'follow-up failed W44' — caught by these two asserts.
      expect(document.querySelector('.tray-wallpaper-error')).toBeNull();
      expect(screen.getByText(/couldn.t be set as wallpaper/)).toBeTruthy();
      await act(async () => { releaseRefresh(); });
      await vi.waitFor(() => expect(screen.queryByText(/couldn.t be set as wallpaper/)).toBeNull());
      expect(document.querySelector('.tray-wallpaper-error')?.textContent ?? '').not.toContain('follow-up failed W44');
      expect(gatedRefreshLive).toHaveBeenCalledTimes(1);
      await act(async () => { useAppStore.setState({ applyMonitorSource: realApply, refreshLive: realRefreshLive }); });
    } finally {
      await act(async () => { useAppStore.setState({ applyMonitorSource: realApply, refreshLive: realRefreshLive }); });
    }
  });

  it('round-44 #96: Tray seq switch-back ERASURE-PROOF — a superseded retry rejection settled while switched away never resurfaces after switching back', async () => {
    await act(async () => { render(<TrayApp />); });
    await screen.findByRole('button', { name: 'Next photo' });
    await act(async () => { useAppStore.getState().selectMonitor('DISPLAY-2'); });
    const realApply = useAppStore.getState().applyMonitorSource;
    try {
      await emit('wallpaper://error', { monitorId: 'DISPLAY-2', wallpaperId: NEON, message: 'Tray switchback W44' });
      expect(await screen.findByText(/couldn.t be set as wallpaper/)).toBeTruthy();
      let rejectGated!: (e: unknown) => void;
      const gated = new Promise<unknown>((_resolve, reject) => { rejectGated = reject; });
      const gatedApply = vi.fn(async (): Promise<void> => { await gated; });
      await act(async () => { useAppStore.setState({ applyMonitorSource: gatedApply }); });
      await act(async () => { fireEvent.click(screen.getByRole('button', { name: /^Try again:/ })); });
      await vi.waitFor(() => expect(gatedApply).toHaveBeenCalledTimes(1));
      // Switch AWAY mid-flight (seq bump via the tray's switch effect):
      // the late rejection is superseded and must publish nothing.
      await act(async () => { useAppStore.getState().selectMonitor('DISPLAY-1'); });
      await act(async () => { rejectGated(new Error('late switchback failure W44')); });
      await act(async () => {});
      expect(document.querySelector('.tray-wallpaper-error')?.textContent ?? '').not.toContain('late switchback failure W44');
      // Switch BACK: the stale rejection must not resurface on the
      // original display either (erasure-proof — no per-display
      // deferred error store, no late publish).
      await act(async () => { useAppStore.getState().selectMonitor('DISPLAY-2'); });
      await act(async () => {});
      expect(document.querySelector('.tray-wallpaper-error')?.textContent ?? '').not.toContain('late switchback failure W44');
      expect(document.querySelector('.tray-wallpaper-error')).toBeNull();
    } finally {
      await act(async () => { useAppStore.setState({ applyMonitorSource: realApply }); });
    }
  });

  it('round-44 #96: Tray run() CancelledError witness — a CancelledError rejection from Favorite publishes NO action error (pending cleared); a generic rejection surfaces (landed check awaited)', async () => {
    const { CancelledError } = await import('../src/store/feedback');
    await act(async () => { render(<TrayApp />); });
    await screen.findByRole('button', { name: 'Next photo' });
    await act(async () => { useAppStore.getState().selectMonitor('DISPLAY-1'); });
    const realFavorite = useAppStore.getState().setPhotoFavorite;
    const realRefreshLive = useAppStore.getState().refreshLive;
    try {
      const favBtn = () => screen.getByRole('button', { name: /Favorite/ }) as HTMLButtonElement;
      await screen.findByRole('button', { name: /Favorite/ });
      // CancelledError through run(): suppressed (seq-current but
      // CancelledError), favourite pending mark cleared in finally.
      const cancelledFav = vi.fn(async () => { throw new CancelledError(); });
      await act(async () => { useAppStore.setState({ setPhotoFavorite: cancelledFav }); });
      await act(async () => { fireEvent.click(favBtn()); });
      await vi.waitFor(() => expect(cancelledFav).toHaveBeenCalledTimes(1));
      await act(async () => {});
      expect(document.querySelector('.tray-wallpaper-error'), 'CancelledError must not publish').toBeNull();
      await vi.waitFor(() => expect(favBtn().disabled).toBe(false));
      // Control: a generic rejection DOES surface after the awaited
      // landed re-read (refreshLive noop → not landed → error shown).
      const failingFav = vi.fn(async () => { throw new Error('fav backend down44'); });
      const noopRefresh = vi.fn(async () => {});
      await act(async () => { useAppStore.setState({ setPhotoFavorite: failingFav, refreshLive: noopRefresh }); });
      await act(async () => { fireEvent.click(favBtn()); });
      await vi.waitFor(() => expect(document.querySelector('.tray-wallpaper-error')?.textContent).toContain('fav backend down44'));
      expect(noopRefresh).toHaveBeenCalled();
    } finally {
      await act(async () => { useAppStore.setState({ setPhotoFavorite: realFavorite, refreshLive: realRefreshLive }); });
    }
  });

  it('round-54 #96: Tray CancelledError TWINS — Next (playbackNext), photo-switch (Use photos apply), and Pause (togglePause) each suppress a CancelledError (no action error, busy mark cleared) while a generic rejection on the SAME action surfaces', async () => {
    const { CancelledError } = await import('../src/store/feedback');
    await act(async () => { render(<TrayApp />); });
    await screen.findByRole('button', { name: 'Next photo' });
    const realNext = useAppStore.getState().playbackNext;
    const realApply = useAppStore.getState().applyMonitorSource;
    const realPause = useAppStore.getState().setPlaybackPaused;
    const realRefreshLive = useAppStore.getState().refreshLive;
    const noopRefresh = vi.fn(async () => {});
    const errorText = () => document.querySelector('.tray-wallpaper-error')?.textContent ?? '';
    try {
      // --- Twin 1: Next photo (playbackNext, canRotate on DISPLAY-1) ---
      await act(async () => { useAppStore.getState().selectMonitor('DISPLAY-1'); });
      const cancelledNext = vi.fn(async () => { throw new CancelledError(); });
      await act(async () => { useAppStore.setState({ playbackNext: cancelledNext, refreshLive: noopRefresh }); });
      await act(async () => { fireEvent.click(screen.getByRole('button', { name: 'Next photo' })); });
      await vi.waitFor(() => expect(cancelledNext).toHaveBeenCalledTimes(1));
      await act(async () => {});
      expect(errorText(), 'Next CancelledError must not publish').toBe('');
      // Generic control on the same button DOES surface.
      const failingNext = vi.fn(async () => { throw new Error('next backend down54'); });
      await act(async () => { useAppStore.setState({ playbackNext: failingNext }); });
      await act(async () => { fireEvent.click(screen.getByRole('button', { name: 'Next photo' })); });
      await vi.waitFor(() => expect(errorText()).toContain('next backend down54'));

      // --- Twin 2: photo-switch (Use photos → applyMonitorSource photo_api on DISPLAY-2) ---
      await act(async () => { useAppStore.getState().selectMonitor('DISPLAY-2'); });
      await screen.findByRole('button', { name: 'Use photos' });
      const cancelledApply = vi.fn(async () => { throw new CancelledError(); });
      await act(async () => { useAppStore.setState({ applyMonitorSource: cancelledApply }); });
      await act(async () => { fireEvent.click(screen.getByRole('button', { name: 'Use photos' })); });
      await vi.waitFor(() => expect(cancelledApply).toHaveBeenCalledTimes(1));
      await act(async () => {});
      expect(errorText(), 'photo-switch CancelledError must not publish').toBe('');
      const failingApply = vi.fn(async () => { throw new Error('switch backend down54'); });
      await act(async () => { useAppStore.setState({ applyMonitorSource: failingApply }); });
      await act(async () => { fireEvent.click(screen.getByRole('button', { name: 'Use photos' })); });
      await vi.waitFor(() => expect(errorText()).toContain('switch backend down54'));
      await act(async () => { useAppStore.setState({ applyMonitorSource: realApply }); });

      // --- Twin 3: Pause this display (togglePause → setPlaybackPaused) ---
      // Label-agnostic: the shared backend may already hold DISPLAY-1
      // paused (button reads 'Resume this display') depending on leg order.
      await act(async () => { useAppStore.getState().selectMonitor('DISPLAY-1'); });
      const pauseToggleBtn = () => screen.getByRole('button', { name: /this display$/ }) as HTMLButtonElement;
      const cancelledPause = vi.fn(async () => { throw new CancelledError(); });
      await act(async () => { useAppStore.setState({ setPlaybackPaused: cancelledPause }); });
      await act(async () => { fireEvent.click(pauseToggleBtn()); });
      await vi.waitFor(() => expect(cancelledPause).toHaveBeenCalledTimes(1));
      await act(async () => {});
      expect(errorText(), 'Pause CancelledError must not publish').toBe('');
      // Busy (pausing) mark cleared in finally: button live again.
      expect(pauseToggleBtn().disabled).toBe(false);
      const failingPause = vi.fn(async () => { throw new Error('pause backend down54'); });
      await act(async () => { useAppStore.setState({ setPlaybackPaused: failingPause }); });
      await act(async () => { fireEvent.click(pauseToggleBtn()); });
      await vi.waitFor(() => expect(errorText()).toContain('pause backend down54'));
    } finally {
      await act(async () => {
        useAppStore.setState({ playbackNext: realNext, applyMonitorSource: realApply, setPlaybackPaused: realPause, refreshLive: realRefreshLive });
      });
    }
  });

  it('round-55 #96: Tray Hide CancelledError twin — Hide (blacklistAndSkipPhoto) suppresses a CancelledError (no action error, switching mark cleared) while a generic rejection on the same button surfaces after the no-advance re-read', async () => {
    const { CancelledError } = await import('../src/store/feedback');
    await act(async () => { render(<TrayApp />); });
    await screen.findByRole('button', { name: 'Next photo' });
    const realHide = useAppStore.getState().blacklistAndSkipPhoto;
    const realRefreshLive = useAppStore.getState().refreshLive;
    const noopRefresh = vi.fn(async () => {});
    const errorText = () => document.querySelector('.tray-wallpaper-error')?.textContent ?? '';
    const hideBtn = () => screen.getByRole('button', { name: 'Hide' }) as HTMLButtonElement;
    try {
      await act(async () => { useAppStore.getState().selectMonitor('DISPLAY-1'); });
      const cancelledHide = vi.fn(async () => { throw new CancelledError(); });
      await act(async () => { useAppStore.setState({ blacklistAndSkipPhoto: cancelledHide, refreshLive: noopRefresh }); });
      await act(async () => { fireEvent.click(hideBtn()); });
      await vi.waitFor(() => expect(cancelledHide).toHaveBeenCalledTimes(1));
      await act(async () => {});
      expect(errorText(), 'Hide CancelledError must not publish').toBe('');
      expect(hideBtn().disabled).toBe(false); // switching mark cleared in finally
      // Generic control on the same button DOES surface (photo did not advance).
      const failingHide = vi.fn(async () => { throw new Error('hide backend down55'); });
      await act(async () => { useAppStore.setState({ blacklistAndSkipPhoto: failingHide }); });
      await act(async () => { fireEvent.click(hideBtn()); });
      await vi.waitFor(() => expect(errorText()).toContain('hide backend down55'));
      expect(hideBtn().disabled).toBe(false);
    } finally {
      await act(async () => { useAppStore.setState({ blacklistAndSkipPhoto: realHide, refreshLive: realRefreshLive }); });
      expect(useAppStore.getState().blacklistAndSkipPhoto).toBe(realHide);
      expect(useAppStore.getState().refreshLive).toBe(realRefreshLive);
    }
  });
});

describe('scene report', () => {
  it('lists diagnostics in a collapsed section of the details drawer', async () => {
    await act(async () => { render(<App />); });
    await act(async () => { fireEvent.click(await screen.findByRole('button', { name: 'Details for Neon Rain City' })); });
    expect(screen.queryByText(/Scene report/)).toBeNull();
    await act(async () => { await emit('wallpaper://diagnostics', { monitorId: 'DISPLAY-2', wallpaperId: NEON, messages: ['Shader foo skipped', 'Texture bar missing'] }); });
    const summary = screen.getByText('Scene report (2)');
    const details = summary.closest('details')!;
    expect(details.open).toBe(false);
    expect(within(details).getByText('Shader foo skipped')).toBeTruthy();
    expect(within(details).getByText('Texture bar missing')).toBeTruthy();
  });
});

describe('details drawer', () => {
  it('focuses the close button on open, closes on Escape and returns focus to the tile', async () => {
    await act(async () => { render(<App />); });
    const tile = await screen.findByRole('button', { name: 'Details for Neon Rain City' });
    await act(async () => { fireEvent.click(tile); });
    const close = screen.getByRole('button', { name: 'Close wallpaper details' });
    expect(document.activeElement).toBe(close);
    await act(async () => { fireEvent.keyDown(close, { key: 'Escape' }); });
    expect(screen.queryByRole('complementary', { name: 'Wallpaper details' })).toBeNull();
    expect(document.activeElement).toBe(tile);
  });

  it('adds a scrim for the overlay layout that closes the drawer', async () => {
    await act(async () => { render(<App />); });
    await act(async () => { fireEvent.click(await screen.findByRole('button', { name: 'Details for Neon Rain City' })); });
    const scrim = document.querySelector('.inspector-scrim')!;
    expect(scrim).toBeTruthy();
    await act(async () => { fireEvent.click(scrim); });
    expect(screen.queryByRole('complementary', { name: 'Wallpaper details' })).toBeNull();
  });
});

describe('library search and sort', () => {
  it('searches by title, type and workshop id', async () => {
    await act(async () => { render(<App />); });
    await screen.findByRole('button', { name: 'Details for Neon Rain City' });
    const search = screen.getByRole('textbox', { name: 'Search library' });
    await act(async () => { fireEvent.change(search, { target: { value: '1966389027' } }); });
    expect(tileNames()).toEqual(['Lo-fi Train Window']);
    await act(async () => { fireEvent.change(search, { target: { value: 'scene' } }); });
    expect(tileNames()).toContain('Neon Rain City');
    expect(tileNames()).not.toContain('Lo-fi Train Window');
  });

  it('sorts by name and size and remembers the choice', async () => {
    await act(async () => { render(<App />); });
    await screen.findByRole('button', { name: 'Details for Neon Rain City' });
    const pick = async (label: string) => {
      fireEvent.click(screen.getByRole('combobox', { name: 'Sort library' }));
      await act(async () => { fireEvent.click(screen.getByRole('option', { name: label })); });
    };
    await pick('Name');
    const names = tileNames().filter((n) => n !== 'Ian Truong Photography');
    expect(names).toEqual([...names].sort((a, b) => a.localeCompare(b)));
    await pick('Size');
    const { wallpapers } = useAppStore.getState();
    const bySize = [...wallpapers].sort((a, b) => b.bytes - a.bytes).map((w) => w.title);
    expect(tileNames().filter((n) => n !== 'Ian Truong Photography')).toEqual(bySize);
    expect(JSON.parse(localStorage.getItem('truongpaper.library')!).sort).toBe('size');

    cleanup();
    await act(async () => { render(<App />); });
    expect(screen.getByRole('combobox', { name: 'Sort library' }).textContent).toBe('Size');
  });
});

describe('offline notice', () => {
  it('appears in Photography and the tray only while offline', async () => {
    await act(async () => { render(<App />); });
    await screen.findByRole('button', { name: 'Details for Neon Rain City' });
    fireEvent.click(screen.getByRole('button', { name: 'Photography' }));
    await screen.findByRole('heading', { level: 2, name: 'Ian Truong Photography' });
    expect(screen.queryByText(OFFLINE_NOTICE)).toBeNull();
    await act(async () => { useAppStore.setState({ photoStatus: { ...useAppStore.getState().photoStatus!, offline: true } }); });
    expect(screen.getByText('Offline - showing cached photos')).toBeTruthy();
    cleanup();
    await act(async () => { render(<TrayApp />); });
    await screen.findByRole('button', { name: 'Next photo' });
    expect(screen.queryByText(OFFLINE_NOTICE)).toBeNull();
    await act(async () => { useAppStore.setState({ photoStatus: { ...useAppStore.getState().photoStatus!, offline: true } }); });
    expect(screen.getByText('Offline - showing cached photos')).toBeTruthy();
  });
});

describe('debounced slider writes', () => {
  it('coalesces drag ticks, flushes on pointer up and keeps the last value', async () => {
    vi.useFakeTimers();
    try {
      const sent: number[] = [];
      const queue = new WriteQueue(150);
      for (const v of [1, 2, 3]) void queue.schedule('k', async () => { sent.push(v); });
      expect(sent).toEqual([]);
      await vi.advanceTimersByTimeAsync(149);
      expect(sent).toEqual([]);
      await vi.advanceTimersByTimeAsync(2);
      expect(sent).toEqual([3]);
      void queue.schedule('k', async () => { sent.push(4); });
      queue.flush('k');
      expect(sent).toEqual([3, 4]);
    } finally {
      vi.useRealTimers();
    }
  });

  it('ignores the failure of a superseded write but reports the latest', async () => {
    const queue = new WriteQueue(10);
    let failFirst!: (e: Error) => void;
    const first = queue.schedule('k', () => new Promise((_, reject) => { failFirst = reject; }));
    queue.flush('k');
    const second = queue.schedule('k', async () => { throw new Error('latest failed'); });
    failFirst(new Error('old failed'));
    await expect(first).resolves.toBeUndefined();
    queue.flush('k');
    await expect(second).rejects.toThrow('latest failed');
  });

  it('writes adjustments once after the drag and flushes on unmount', async () => {
    vi.useFakeTimers();
    try {
      await act(async () => { render(<App />); });
      await act(async () => { await vi.advanceTimersByTimeAsync(0); });
      const scene = useAppStore.getState().wallpapers.find((w) => w.wallpaperId === NEON)!;
      await act(async () => { fireEvent.click(screen.getByRole('button', { name: 'Details for Neon Rain City' })); });
      const volume = document.querySelectorAll<HTMLInputElement>('.property-inspector input[type="range"]')[0];
      for (const v of ['0.1', '0.2', '0.3']) fireEvent.change(volume, { target: { value: v } });
      expect(useAppStore.getState().wallpapers.find((w) => w.wallpaperId === NEON)!.adjustments.volume).toBe(0.3);
      // Backend (mock) still holds the old value until the debounce fires.
      const { invoke: realInvoke } = await import('@tauri-apps/api/core');
      let saved = await realInvoke<typeof scene[]>('library_list_wallpapers');
      expect(saved.find((w) => w.wallpaperId === NEON)!.adjustments.volume).toBe(scene.adjustments.volume);
      cleanup(); // unmount flushes the trailing write
      await act(async () => { await vi.advanceTimersByTimeAsync(0); });
      saved = await realInvoke<typeof scene[]>('library_list_wallpapers');
      expect(saved.find((w) => w.wallpaperId === NEON)!.adjustments.volume).toBe(Math.fround(0.3));
    } finally {
      vi.useRealTimers();
    }
  });
});

describe('playbackSpeed above 2', () => {
  it('shows the stored value instead of capping it', async () => {
    await act(async () => { render(<App />); });
    await act(async () => {
      useAppStore.getState().setLocalWallpaperAdjustments(NEON, { ...useAppStore.getState().wallpapers.find((w) => w.wallpaperId === NEON)!.adjustments, playbackSpeed: 3 });
      fireEvent.click(await screen.findByRole('button', { name: 'Details for Neon Rain City' }));
    });
    expect(screen.getByText('3.00x')).toBeTruthy();
    // The slider's own cap must follow the stored value, not clamp it to 2:
    // max is Math.max(2, playbackSpeed), so at 3.00x the range input itself
    // must report max=3 (and value=3) — the label alone would pass even if
    // the slider silently capped at 2.
    const speedLabel = [...document.querySelectorAll('label')].find((l) => l.textContent?.includes('Playback Speed'))!;
    const speedSlider = speedLabel.querySelector<HTMLInputElement>('input[type="range"]')!;
    expect(speedSlider).toBeTruthy();
    expect(speedSlider.max).toBe('3');
    expect(speedSlider.value).toBe('3');
    expect(Number(speedSlider.max)).toBeGreaterThan(2);
  });
});

describe('settings and displays additions', () => {
  const open = async (label: string) => {
    await act(async () => { render(<App />); });
    await screen.findByRole('button', { name: 'Details for Neon Rain City' });
    await act(async () => { fireEvent.click(within(screen.getByRole('navigation', { name: 'Studio views' })).getByRole('button', { name: label })); });
  };

  it('saves keyboard shortcuts', async () => {
    await open('Settings');
    // Capture the seeded pause hotkey BEFORE the edit: a save that clobbered
    // it (or only echoed the edited field locally without persisting) must
    // fail below — asserting nextHotkey alone would pass both.
    const pauseBefore = useAppStore.getState().settings!.pauseHotkey;
    const next = await screen.findByPlaceholderText('CmdOrCtrl+Alt+Right');
    fireEvent.change(next, { target: { value: 'CmdOrCtrl+Alt+N' } });
    await act(async () => { fireEvent.click(screen.getByRole('button', { name: 'Save shortcuts' })); });
    expect(useAppStore.getState().settings!.nextHotkey).toBe('CmdOrCtrl+Alt+N');
    expect(useAppStore.getState().settings!.pauseHotkey).toBe(pauseBefore);
    // Backend persistence (settings_get), like the span sibling below: the
    // local store echo alone proves nothing about what was written.
    const { invoke } = await import('@tauri-apps/api/core');
    const saved = await invoke<{ nextHotkey: string; pauseHotkey: string }>('settings_get');
    expect(saved.nextHotkey).toBe('CmdOrCtrl+Alt+N');
    expect(saved.pauseHotkey).toBe(pauseBefore);
  });

  it('round-37 #13: Save shortcuts during a BACKUP IMPORT is refused (disabled, zero settings_update, values untouched)', async () => {
    await open('Settings');
    const before = useAppStore.getState().settings!;
    const internals = (window as unknown as { __TAURI_INTERNALS__: { invoke: (cmd: string, args?: unknown) => Promise<unknown> } }).__TAURI_INTERNALS__;
    const invokeSpy = vi.spyOn(internals, 'invoke');
    const updates = () => invokeSpy.mock.calls.filter(([c]) => c === 'settings_update').length;
    const updatesBefore = updates();
    try {
      await act(async () => { setSettingsBusy({ backupAction: 'import' }); });
      const next = await screen.findByPlaceholderText('CmdOrCtrl+Alt+Right') as HTMLInputElement;
      const pause = screen.getByPlaceholderText('CmdOrCtrl+Alt+P') as HTMLInputElement;
      const saveBtn = screen.getByRole('button', { name: 'Save shortcuts' }) as HTMLButtonElement;
      // The whole shortcuts form is gated by the backup-import hold.
      expect(next.disabled).toBe(true);
      expect(pause.disabled).toBe(true);
      expect(saveBtn.disabled).toBe(true);
      // Type a would-be new shortcut and attempt the save anyway (the
      // handler gate + disabled both refuse): nothing may reach the backend.
      fireEvent.change(next, { target: { value: 'CmdOrCtrl+Alt+N' } });
      await act(async () => { fireEvent.click(saveBtn); });
      await act(async () => {});
      expect(updates()).toBe(updatesBefore);
      expect(useAppStore.getState().settings!.nextHotkey).toBe(before.nextHotkey);
      expect(useAppStore.getState().settings!.pauseHotkey).toBe(before.pauseHotkey);
      const { invoke } = await import('@tauri-apps/api/core');
      const saved = await invoke<{ nextHotkey: string; pauseHotkey: string }>('settings_get');
      expect(saved.nextHotkey).toBe(before.nextHotkey);
      expect(saved.pauseHotkey).toBe(before.pauseHotkey);
      expect(screen.queryByText('Shortcuts saved')).toBeNull();
    } finally {
      invokeSpy.mockRestore();
      await act(async () => { setSettingsBusy({ backupAction: null }); });
    }
    // Hold cleared: the form re-enables (the hold was the only block).
    await vi.waitFor(() => expect((screen.getByPlaceholderText('CmdOrCtrl+Alt+Right') as HTMLInputElement).disabled).toBe(false));
  });

  it('round-53 #96: backup-restore gate via form SUBMIT — submitting the shortcuts form while a backup import holds is refused by the live recheck (zero settings_update, typed draft retained, no saved status); clearing the hold lets the same submit save', async () => {
    await open('Settings');
    const before = useAppStore.getState().settings!;
    const internals = (window as unknown as { __TAURI_INTERNALS__: { invoke: (cmd: string, args?: unknown) => Promise<unknown> } }).__TAURI_INTERNALS__;
    const invokeSpy = vi.spyOn(internals, 'invoke');
    const updates = () => invokeSpy.mock.calls.filter(([c]) => c === 'settings_update').length;
    const updatesBefore = updates();
    try {
      const next = await screen.findByPlaceholderText('CmdOrCtrl+Alt+Right') as HTMLInputElement;
      // Hold FIRST, then type into the (disabled) field: the draft lands
      // after the last busy-registry change, so no reconciliation sweep
      // can clear it before the submit below.
      await act(async () => { setSettingsBusy({ backupAction: 'import' }); });
      fireEvent.change(next, { target: { value: 'CmdOrCtrl+Alt+Q' } });
      // Bypass the disabled button: submit the FORM — the handler's live
      // recheck (backupAction !== null) is the only thing refusing it.
      await act(async () => { fireEvent.submit(next.closest('form')!); });
      await act(async () => {});
      expect(updates()).toBe(updatesBefore);
      expect(useAppStore.getState().settings!.nextHotkey).toBe(before.nextHotkey);
      expect(next.value).toBe('CmdOrCtrl+Alt+Q'); // typed draft retained behind the refusal
      expect(screen.queryByText('Shortcuts saved')).toBeNull();
      await act(async () => { setSettingsBusy({ backupAction: null }); });
      await act(async () => { fireEvent.submit(next.closest('form')!); });
      await vi.waitFor(() => expect(useAppStore.getState().settings!.nextHotkey).toBe('CmdOrCtrl+Alt+Q'));
      expect(screen.getAllByText('Shortcuts saved').length).toBeGreaterThan(0);
    } finally {
      invokeSpy.mockRestore();
      await act(async () => { setSettingsBusy({ backupAction: null }); });
    }
  });

  it('round-53 #96: typed-DURING-FLIGHT retention — typing a newer hotkey while the save is gated in flight survives the settle (input shows the newer typing + draft retained), while the backend saved the attempted value', async () => {
    await open('Settings');
    const internals = (window as unknown as { __TAURI_INTERNALS__: { invoke: (cmd: string, args?: unknown) => Promise<unknown> } }).__TAURI_INTERNALS__;
    const realInvoke = internals.invoke;
    let releaseSave!: () => void;
    const saveGate = new Promise<void>((resolve) => { releaseSave = resolve; });
    const invokeSpy = vi.spyOn(internals, 'invoke').mockImplementation(async (cmd: string, args?: unknown) => {
      if (cmd === 'settings_update') await saveGate;
      return realInvoke(cmd, args);
    });
    try {
      const next = await screen.findByPlaceholderText('CmdOrCtrl+Alt+Right') as HTMLInputElement;
      fireEvent.change(next, { target: { value: 'CmdOrCtrl+Alt+A' } });
      await act(async () => { fireEvent.click(screen.getByRole('button', { name: 'Save shortcuts' })); });
      // Save is in flight (gated at the backend write): type the NEXT edit.
      fireEvent.change(next, { target: { value: 'CmdOrCtrl+Alt+B' } });
      expect(next.value).toBe('CmdOrCtrl+Alt+B');
      await act(async () => { releaseSave(); });
      await vi.waitFor(() => expect(useAppStore.getState().settings!.nextHotkey).toBe('CmdOrCtrl+Alt+A'));
      await vi.waitFor(() => expect(document.body.textContent).toContain('Shortcuts saved'));
      // The attempted T1 is what landed backend-side…
      expect(useAppStore.getState().settings!.nextHotkey).toBe('CmdOrCtrl+Alt+A');
      const { invoke } = await import('@tauri-apps/api/core');
      const saved = await invoke<{ nextHotkey: string }>('settings_get');
      expect(saved.nextHotkey).toBe('CmdOrCtrl+Alt+A');
      // …but the newer typing was NOT clobbered by the settle: the input
      // still shows T2 and the retained draft says T2.
      expect((screen.getByPlaceholderText('CmdOrCtrl+Alt+Right') as HTMLInputElement).value).toBe('CmdOrCtrl+Alt+B');
      expect(getSettingsBusyState().hotkeyDraft?.next).toBe('CmdOrCtrl+Alt+B');
    } finally {
      invokeSpy.mockRestore();
      try { releaseSave(); } catch { /* already released */ }
    }
  });

  it('round-37 #13: savingCount MID-SAVE disables the other controls (hotkey form + backup buttons) until the in-flight save settles', async () => {
    await open('Settings');
    const before = useAppStore.getState().settings!.pauseOnFullscreen;
    // Make the hotkey form dirty FIRST, so its Save button would be enabled
    // but for the mid-save gate below.
    const next = await screen.findByPlaceholderText('CmdOrCtrl+Alt+Right') as HTMLInputElement;
    fireEvent.change(next, { target: { value: 'CmdOrCtrl+Alt+N' } });
    const saveBtn = () => screen.getByRole('button', { name: 'Save shortcuts' }) as HTMLButtonElement;
    expect(saveBtn().disabled).toBe(false);
    const internals = (window as unknown as { __TAURI_INTERNALS__: { invoke: (cmd: string, args?: unknown) => Promise<unknown> } }).__TAURI_INTERNALS__;
    const realInvoke = internals.invoke;
    let releaseUpdate!: () => void;
    const updateGate = new Promise<void>((resolve) => { releaseUpdate = resolve; });
    let updateEntered = false;
    const invokeSpy = vi.spyOn(internals, 'invoke').mockImplementation(async (cmd: string, args?: unknown) => {
      if (cmd === 'settings_update' && !updateEntered) {
        updateEntered = true;
        await updateGate; // hold the toggle's save IN FLIGHT…
        return realInvoke(cmd, args); // …then land it for real on release
      }
      return realInvoke(cmd, args);
    });
    const updates = () => invokeSpy.mock.calls.filter(([c]) => c === 'settings_update').length;
    try {
      // Start an ordinary settings save (the fullscreen toggle) and hold it.
      const toggle = screen.getByRole('checkbox', { name: 'Pause when a fullscreen app or game is active' }) as HTMLInputElement;
      await act(async () => { fireEvent.click(toggle); });
      await vi.waitFor(() => expect(updateEntered).toBe(true));
      await vi.waitFor(() => expect(getSettingsBusyState().savingCount).toBe(1));
      // OTHERWISE-CONTROLS are gated by savingCount>0 while the save flies:
      // the (dirty) hotkey form, another toggle, and the backup buttons.
      expect(next.disabled).toBe(true);
      expect(saveBtn().disabled).toBe(true);
      const loginToggle = screen.getByRole('checkbox', { name: 'Launch TruongPaper at login' }) as HTMLInputElement;
      expect(loginToggle.disabled).toBe(true);
      expect((screen.getByRole('button', { name: /Save backup/ }) as HTMLButtonElement).disabled).toBe(true);
      // Round-38 #15: the Restore button is gated by savingCount too (the
      // Save-backup pin above alone let a dropped Restore gate pass).
      expect((screen.getByRole('button', { name: /Restore from backup/ }) as HTMLButtonElement).disabled).toBe(true);
      // A hotkey-save attempt mid-flight is refused: no second settings_update.
      const updatesMidSave = updates();
      await act(async () => { fireEvent.click(saveBtn()); });
      await act(async () => {});
      expect(updates()).toBe(updatesMidSave);
      expect(useAppStore.getState().settings!.nextHotkey).not.toBe('CmdOrCtrl+Alt+N'); // typed draft not saved
      // Settle the gated save: counter drains and the controls re-enable.
      await act(async () => { releaseUpdate(); });
      await vi.waitFor(() => expect(getSettingsBusyState().savingCount).toBe(0));
      await vi.waitFor(() => expect(useAppStore.getState().settings!.pauseOnFullscreen).toBe(!before));
      await vi.waitFor(() => expect(next.disabled).toBe(false));
      expect(saveBtn().disabled).toBe(false); // dirty again → enabled (draft survived)
      expect((screen.getByRole('button', { name: /Restore from backup/ }) as HTMLButtonElement).disabled).toBe(false);
      expect(loginToggle.disabled).toBe(false);
    } finally {
      invokeSpy.mockRestore();
      // Never leave the gate held / the toggle flipped if an assert failed.
      try { releaseUpdate(); } catch { /* already released */ }
    }
  });

  it('round-27 #16: editing the PAUSE shortcut persists locally + backend and leaves Next unchanged', async () => {
    await open('Settings');
    const nextBefore = useAppStore.getState().settings!.nextHotkey;
    const pause = await screen.findByPlaceholderText('CmdOrCtrl+Alt+P');
    fireEvent.change(pause, { target: { value: 'CmdOrCtrl+Alt+U' } });
    await act(async () => { fireEvent.click(screen.getByRole('button', { name: 'Save shortcuts' })); });
    expect(useAppStore.getState().settings!.pauseHotkey).toBe('CmdOrCtrl+Alt+U');
    expect(useAppStore.getState().settings!.nextHotkey).toBe(nextBefore);
    const { invoke } = await import('@tauri-apps/api/core');
    const saved = await invoke<{ nextHotkey: string; pauseHotkey: string }>('settings_get');
    expect(saved.pauseHotkey).toBe('CmdOrCtrl+Alt+U');
    expect(saved.nextHotkey).toBe(nextBefore);
    // Round-28 #9: the STATUS line itself (role=status span in the form),
    // not merely any 'Shortcuts saved' text — a toast-only pass (status
    // write deleted) must fail. The toast is asserted separately.
    const statusEl = (await screen.findAllByRole('status')).find((el) => el.textContent === 'Shortcuts saved');
    expect(statusEl).toBeTruthy();
    expect(screen.queryByRole('alert')).toBeNull();
    await vi.waitFor(() => expect(useFeedback.getState().toasts.map((t) => t.message)).toContain('Shortcuts saved'));
  });

  it('round-27 #16: empty-to-disable clears BOTH shortcut fields in the backend', async () => {
    await open('Settings');
    const next = await screen.findByPlaceholderText('CmdOrCtrl+Alt+Right');
    const pause = screen.getByPlaceholderText('CmdOrCtrl+Alt+P');
    fireEvent.change(next, { target: { value: '' } });
    fireEvent.change(pause, { target: { value: '' } });
    await act(async () => { fireEvent.click(screen.getByRole('button', { name: 'Save shortcuts' })); });
    expect(useAppStore.getState().settings!.nextHotkey).toBe('');
    expect(useAppStore.getState().settings!.pauseHotkey).toBe('');
    const { invoke } = await import('@tauri-apps/api/core');
    const saved = await invoke<{ nextHotkey: string; pauseHotkey: string }>('settings_get');
    expect(saved.nextHotkey).toBe('');
    expect(saved.pauseHotkey).toBe('');
  });

  it('round-27 #16: a DUPLICATE shortcut save fails with the error status, retains the draft, and writes nothing', async () => {
    await open('Settings');
    const before = useAppStore.getState().settings!;
    const nextBefore = before.nextHotkey;
    const pauseBefore = before.pauseHotkey;
    const pause = await screen.findByPlaceholderText('CmdOrCtrl+Alt+P');
    // Duplicate: pause := the exact Next accelerator.
    fireEvent.change(pause, { target: { value: nextBefore } });
    await act(async () => { fireEvent.click(screen.getByRole('button', { name: 'Save shortcuts' })); });
    // Error status (role=alert inside the form) carrying the backend reason…
    const alert = await screen.findByRole('alert');
    expect(alert.textContent).toContain('Next and Pause cannot use the same shortcut');
    // …the typed draft is retained for fix-and-retry (both fields still show it)…
    expect((screen.getByPlaceholderText('CmdOrCtrl+Alt+P') as HTMLInputElement).value).toBe(nextBefore);
    expect((screen.getByPlaceholderText('CmdOrCtrl+Alt+Right') as HTMLInputElement).value).toBe(nextBefore);
    // …and NOTHING was written, local or backend.
    expect(useAppStore.getState().settings!.nextHotkey).toBe(nextBefore);
    expect(useAppStore.getState().settings!.pauseHotkey).toBe(pauseBefore);
    const { invoke } = await import('@tauri-apps/api/core');
    const saved = await invoke<{ nextHotkey: string; pauseHotkey: string }>('settings_get');
    expect(saved.nextHotkey).toBe(nextBefore);
    expect(saved.pauseHotkey).toBe(pauseBefore);
  });

  it('round-31 #17: hotkey draft + error status survive a tab switch away and back (Settings remount)', async () => {
    await open('Settings');
    const savedNext = useAppStore.getState().settings!.nextHotkey;
    const pause = await screen.findByPlaceholderText('CmdOrCtrl+Alt+P');
    // A DISTINCT typed draft in both fields, made a failing duplicate save
    // (pause := the typed next) so there is an error status to preserve
    // alongside the unsaved draft.
    const next = screen.getByPlaceholderText('CmdOrCtrl+Alt+Right');
    fireEvent.change(next, { target: { value: 'CmdOrCtrl+Alt+N' } });
    fireEvent.change(pause, { target: { value: 'CmdOrCtrl+Alt+N' } });
    await act(async () => { fireEvent.click(screen.getByRole('button', { name: 'Save shortcuts' })); });
    const alert = await screen.findByRole('alert');
    expect(alert.textContent).toContain('Next and Pause cannot use the same shortcut');
    expect((screen.getByPlaceholderText('CmdOrCtrl+Alt+Right') as HTMLInputElement).value).toBe('CmdOrCtrl+Alt+N');
    expect(savedNext).not.toBe('CmdOrCtrl+Alt+N');
    // Tab away (Settings unmounts) and back (GlobalShortcuts remounts):
    // the registry-held draft + status must come back verbatim — a
    // per-instance draft would reseed from the saved props here.
    const studioNav = () => within(screen.getByRole('navigation', { name: 'Studio views' }));
    await act(async () => { fireEvent.click(studioNav().getByRole('button', { name: 'Library' })); });
    await screen.findByRole('button', { name: 'Details for Neon Rain City' });
    await act(async () => { fireEvent.click(studioNav().getByRole('button', { name: 'Settings' })); });
    const pauseAfter = await screen.findByPlaceholderText('CmdOrCtrl+Alt+P') as HTMLInputElement;
    expect(pauseAfter.value).toBe('CmdOrCtrl+Alt+N'); // draft preserved, not the saved prop
    expect((screen.getByPlaceholderText('CmdOrCtrl+Alt+Right') as HTMLInputElement).value).toBe('CmdOrCtrl+Alt+N');
    const alertAfter = await screen.findByRole('alert');
    expect(alertAfter.textContent).toContain('Next and Pause cannot use the same shortcut');
    expect(useAppStore.getState().settings!.nextHotkey).toBe(savedNext); // still unsaved
  });

  it('round-31 #18: a settings_update rejection via a Settings toggle surfaces an error toast and rolls the toggle back', async () => {
    await open('Settings');
    await act(async () => { useFeedback.setState({ toasts: [] }); });
    const before = useAppStore.getState().settings!.pauseOnFullscreen;
    const internals = (window as unknown as { __TAURI_INTERNALS__: { invoke: (cmd: string, args?: unknown) => Promise<unknown> } }).__TAURI_INTERNALS__;
    const realInvoke = internals.invoke;
    const invokeSpy = vi.spyOn(internals, 'invoke').mockImplementation(async (cmd: string, args?: unknown) => {
      if (cmd === 'settings_update') throw new Error('settings backend refused');
      return realInvoke(cmd, args);
    });
    try {
      const toggle = screen.getByRole('checkbox', { name: 'Pause when a fullscreen app or game is active' }) as HTMLInputElement;
      expect(toggle.checked).toBe(before);
      await act(async () => { fireEvent.click(toggle); });
      await vi.waitFor(() => expect(useFeedback.getState().toasts.some((t) =>
        t.tone === 'error' && t.message.includes('Could not save') && t.message.includes('settings backend refused'))).toBe(true));
      // Rolled back locally (the optimistic flip does not stick)…
      await vi.waitFor(() => expect(useAppStore.getState().settings!.pauseOnFullscreen).toBe(before));
      expect((screen.getByRole('checkbox', { name: 'Pause when a fullscreen app or game is active' }) as HTMLInputElement).checked).toBe(before);
      // …and nothing landed in the backend.
      const { invoke } = await import('@tauri-apps/api/core');
      const saved = await invoke<{ pauseOnFullscreen: boolean }>('settings_get');
      expect(saved.pauseOnFullscreen).toBe(before);
    } finally {
      invokeSpy.mockRestore();
    }
  });

  it('round-27 #15: pause-on-fullscreen / pause-on-maximized / launch-at-login toggles persist to the backend (autostart result)', async () => {
    await open('Settings');
    const { invoke } = await import('@tauri-apps/api/core');
    const before = useAppStore.getState().settings!;
    const legs = [
      { label: 'Pause when a fullscreen app or game is active', key: 'pauseOnFullscreen' as const, before: before.pauseOnFullscreen },
      { label: 'Pause when a window is maximized', key: 'pauseOnMaximized' as const, before: before.pauseOnMaximized },
      { label: 'Launch TruongPaper at login', key: 'launchAtLogin' as const, before: before.launchAtLogin },
    ];
    try {
      for (const leg of legs) {
        const toggle = screen.getByRole('checkbox', { name: leg.label }) as HTMLInputElement;
        expect(toggle.checked).toBe(leg.before);
        await act(async () => { fireEvent.click(toggle); });
        const flipped = !leg.before;
        await vi.waitFor(() => expect(useAppStore.getState().settings![leg.key]).toBe(flipped));
        await vi.waitFor(async () => {
          const saved = await invoke<Record<string, unknown>>('settings_get');
          expect(saved[leg.key]).toBe(flipped);
        });
        // Launch-at-login leg: the autostart plugin result follows the toggle.
        if (leg.key === 'launchAtLogin') {
          await vi.waitFor(async () => {
            const enabled = await invoke<boolean>('plugin:autostart|is_enabled');
            expect(enabled).toBe(flipped);
          });
        }
      }
    } finally {
      await act(async () => {
        await useAppStore.getState().updateSettings({
          pauseOnFullscreen: legs[0].before,
          pauseOnMaximized: legs[1].before,
          launchAtLogin: legs[2].before,
        });
      });
    }
  });

  it('round-27 #15: battery segmented persists; legacy switch_to_photo DISPLAYS as Freeze before any write', async () => {
    await open('Settings');
    const { invoke } = await import('@tauri-apps/api/core');
    const before = useAppStore.getState().settings!.batteryPolicy;
    try {
      // Round-34: seed the BACKEND with a DISTINCT continue_playing
      // before the local legacy seed — `before` (pause_animations, the
      // effective Freeze value) equalled the expected backend read, so
      // an eager mount write normalizing switch_to_photo→pause_animations
      // would have been invisible. continue_playing differs from the
      // effective value, so any eager write fails the read below.
      await invoke('settings_update', { settings: { batteryPolicy: 'continue_playing' } });
      // Legacy stored value (removed policy): the segmented control must
      // present its effective remaining choice — Freeze the picture
      // pressed, Keep playing not — without any write having occurred.
      await act(async () => {
        useAppStore.setState((s) => ({ settings: { ...s.settings!, batteryPolicy: 'switch_to_photo' as never } }));
      });
      const freeze = screen.getByRole('button', { name: 'Freeze the picture' });
      const keep = screen.getByRole('button', { name: 'Keep playing' });
      expect(freeze.getAttribute('aria-pressed')).toBe('true');
      expect(keep.getAttribute('aria-pressed')).toBe('false');
      // Round-30 #12: the legacy seed above is LOCAL-ONLY (setState) — the
      // BACKEND settings must still hold the pre-seed value here, before
      // any click. A render/effect that writes the effective value back
      // on mount (normalizing 'switch_to_photo' eagerly) would pass the
      // aria pins but fail this read; the write must wait for the click.
      const backendBeforeClick = await invoke<{ batteryPolicy: string }>('settings_get');
      expect(backendBeforeClick.batteryPolicy).toBe('continue_playing'); // the distinct backend seed, untouched (not `before`)
      // Drive the segmented control itself: Keep playing persists.
      await act(async () => { fireEvent.click(keep); });
      await vi.waitFor(() => expect(useAppStore.getState().settings!.batteryPolicy).toBe('continue_playing'));
      await vi.waitFor(async () => {
        const saved = await invoke<{ batteryPolicy: string }>('settings_get');
        expect(saved.batteryPolicy).toBe('continue_playing');
      });
      // …and back to Freeze.
      await act(async () => { fireEvent.click(screen.getByRole('button', { name: 'Freeze the picture' })); });
      await vi.waitFor(async () => {
        const saved = await invoke<{ batteryPolicy: string }>('settings_get');
        expect(saved.batteryPolicy).toBe('pause_animations');
      });
    } finally {
      await act(async () => { await useAppStore.getState().updateSettings({ batteryPolicy: before }); });
    }
  });

  it('round-37 #15: legacy batteryPolicy \'continue\' DISPLAYS as Keep playing (pressed), with no eager backend write', async () => {
    await open('Settings');
    const { invoke } = await import('@tauri-apps/api/core');
    const before = useAppStore.getState().settings!.batteryPolicy;
    try {
      // Seed the BACKEND with the OPPOSITE effective value (pause_animations):
      // any eager mount-write normalizing the local legacy seed to its
      // effective continue_playing would flip this backend read — caught
      // below. (The switch_to_photo twin above seeds continue_playing
      // because ITS effective value is the opposite.)
      await invoke('settings_update', { settings: { batteryPolicy: 'pause_animations' } });
      await act(async () => {
        useAppStore.setState((s) => ({ settings: { ...s.settings!, batteryPolicy: 'continue' as never } }));
      });
      await act(async () => {}); // flush mount/effect writes, if any
      const freeze = screen.getByRole('button', { name: 'Freeze the picture' });
      const keep = screen.getByRole('button', { name: 'Keep playing' });
      // Legacy 'continue' is the old keep-playing spelling: Keep pressed,
      // Freeze not — an effective-policy mapping that dropped 'continue'
      // would present Freeze here instead.
      expect(keep.getAttribute('aria-pressed')).toBe('true');
      expect(freeze.getAttribute('aria-pressed')).toBe('false');
      // No eager normalization: the backend still holds the distinct seed.
      const backend = await invoke<{ batteryPolicy: string }>('settings_get');
      expect(backend.batteryPolicy).toBe('pause_animations');
      // Driving Freeze from the legacy display persists pause_animations
      // locally (the effective mapping is only for DISPLAY of the seed).
      await act(async () => { fireEvent.click(freeze); });
      await vi.waitFor(() => expect(useAppStore.getState().settings!.batteryPolicy).toBe('pause_animations'));
    } finally {
      await act(async () => { await useAppStore.getState().updateSettings({ batteryPolicy: before }); });
    }
  });

  it('round-27 #15: numeric FPS options persist as NUMBERS (parseFps), not strings', async () => {
    await open('Settings');
    const { invoke } = await import('@tauri-apps/api/core');
    const before = useAppStore.getState().settings!.fpsCap;
    const [target, label] = before === 30 ? [60, 'Smooth (60)'] as const : [30, 'Battery saver (30)'] as const;
    try {
      await act(async () => { fireEvent.click(screen.getByRole('button', { name: label })); });
      await vi.waitFor(() => expect(useAppStore.getState().settings!.fpsCap).toBe(target));
      expect(typeof useAppStore.getState().settings!.fpsCap).toBe('number');
      await vi.waitFor(async () => {
        const saved = await invoke<{ fpsCap: unknown }>('settings_get');
        expect(typeof saved.fpsCap).toBe('number');
        expect(saved.fpsCap).toBe(target);
      });
    } finally {
      await act(async () => { await useAppStore.getState().updateSettings({ fpsCap: before }); });
    }
  });

  it('round-27 #15: adjustWindowsColor toggle (Windows platform) persists to the backend', async () => {
    const originalPlatform = navigator.platform;
    Object.defineProperty(navigator, 'platform', { value: 'Win32', configurable: true });
    try {
      await open('Settings');
      const { invoke } = await import('@tauri-apps/api/core');
      const before = useAppStore.getState().settings!.adjustWindowsColor ?? true;
      const toggle = await screen.findByRole('checkbox', { name: 'Match the accent color to the wallpaper' }) as HTMLInputElement;
      expect(toggle.checked).toBe(before);
      try {
        await act(async () => { fireEvent.click(toggle); });
        await vi.waitFor(() => expect(useAppStore.getState().settings!.adjustWindowsColor).toBe(!before));
        await vi.waitFor(async () => {
          const saved = await invoke<{ adjustWindowsColor: boolean }>('settings_get');
          expect(saved.adjustWindowsColor).toBe(!before);
        });
      } finally {
        await act(async () => { await useAppStore.getState().updateSettings({ adjustWindowsColor: before }); });
      }
    } finally {
      Object.defineProperty(navigator, 'platform', { value: originalPlatform, configurable: true });
    }
  });

  it('toggles span mode and writes per-display volume once after the drag', async () => {
    await open('Displays');
    const modeBefore = useAppStore.getState().settings!.multiMonitorMode;
    const span = await screen.findByRole('checkbox', { name: /Span one wallpaper/ });
    await act(async () => { fireEvent.click(span); });
    expect(screen.getByText('Works for photos and scenes. Videos and web wallpapers show on each display.')).toBeTruthy();
    expect(useAppStore.getState().settings!.multiMonitorMode).toBe('span');
    const volume = screen.getByRole('slider', { name: /^Volume for / });
    const { invoke: backendInvoke } = await import('@tauri-apps/api/core');
    const backendVolumeBefore = (await backendInvoke<Array<{ monitorId: string; volume: number }>>('monitors_list'))
      .find((m) => m.monitorId === useAppStore.getState().monitors[0].monitorId)?.volume;
    fireEvent.change(volume, { target: { value: '0.25' } });
    expect(useAppStore.getState().monitors[0].volume).toBe(0.25);
    // Round-29 #10: the spanned PARTNER's local volume follows
    // optimistically too (same tick, pre-flush) — not only the dragged
    // display's, and not only after the backend write lands. A
    // target-only optimistic update would leave the partner stale until
    // a reload (the bug the partner loop in VolumeSlider.change fixes).
    const partner = useAppStore.getState().monitors.find((m) => m.monitorId !== useAppStore.getState().monitors[0].monitorId)!;
    expect(partner).toBeTruthy();
    expect(partner.volume).toBe(0.25);
    // Pre-flush pin (inspector twin :399-402): the drag is debounced, so the
    // BACKEND must still hold the old volume before pointerUp flushes it.
    const backendVolumeMidDrag = (await backendInvoke<Array<{ monitorId: string; volume: number }>>('monitors_list'))
      .find((m) => m.monitorId === useAppStore.getState().monitors[0].monitorId)?.volume;
    expect(backendVolumeMidDrag).toBe(backendVolumeBefore);
    await act(async () => { fireEvent.pointerUp(volume); });
    // Pointer-up flushed the debounced write: the backend (not just local state) has both changes.
    const { invoke } = await import('@tauri-apps/api/core');
    const savedSettings = await invoke<{ multiMonitorMode: string }>('settings_get');
    expect(savedSettings.multiMonitorMode).toBe('span');
    const savedMonitors = await invoke<Array<{ monitorId: string; volume: number }>>('monitors_list');
    expect(savedMonitors.find((m) => m.monitorId === useAppStore.getState().monitors[0].monitorId)?.volume).toBe(0.25);
    // Round-34 (replacing the round-30 spanned read): the spanned
    // PARTNER's volume must be asserted via an UN-SPANNED stored-entry
    // read. While spanned, monitors_list ROUTES the partner entry from
    // the span source, so the old spanned read passed even if only the
    // source entry was ever written. Un-span first, then the partner's
    // OWN stored entry must read 0.25.
    await act(async () => { await useAppStore.getState().updateSettings({ multiMonitorMode: modeBefore }); });
    await vi.waitFor(async () => {
      const unspannedMonitors = await invoke<Array<{ monitorId: string; volume: number }>>('monitors_list');
      expect(unspannedMonitors.find((m) => m.monitorId === partner.monitorId)?.volume).toBe(0.25);
      expect(unspannedMonitors.find((m) => m.monitorId === useAppStore.getState().monitors[0].monitorId)?.volume).toBe(0.25);
    });
  });

  it('round-50 #95: PhotosApi backup-gate NEXT — while a backup import holds, Next photo refuses up front (error toast, ZERO rotate invokes, shared claim released immediately so the button is not wedged) and focus stays on Next (its settle record cleared on the gate refusal); clearing the hold, Next rotates', async () => {
    await open('Photography');
    const internals = (window as unknown as { __TAURI_INTERNALS__: { invoke: (cmd: string, args?: unknown) => Promise<unknown> } }).__TAURI_INTERNALS__;
    const invokeSpy = vi.spyOn(internals, 'invoke');
    const rotates = () => invokeSpy.mock.calls.filter(([c]) => c === 'photo_rotate_next' || c === 'playback_next').length;
    try {
      // The PhotosApiView Next specifically (data-settle-key="next-photo"):
      // the global PlaybackBar has its own 'Next photo' button whose
      // handler is a different surface (its rotate would mask this gate).
      await vi.waitFor(() => expect(document.querySelector('[data-settle-key="next-photo"]')).toBeTruthy());
      const nextBtn = document.querySelector('[data-settle-key="next-photo"]') as HTMLButtonElement;
      await act(async () => { setSettingsBusy({ backupAction: 'import' }); });
      nextBtn.focus();
      expect(document.activeElement).toBe(nextBtn);
      const rotatesBefore = rotates();
      await act(async () => { fireEvent.click(nextBtn); });
      await act(async () => {});
      // Gate refused BEFORE the claim/rotate: no backend rotation at all.
      expect(rotates()).toBe(rotatesBefore);
      await vi.waitFor(() => expect(useFeedback.getState().toasts.some((t) =>
        t.tone === 'error' && t.message.includes('A backup is being restored'))).toBe(true));
      // Settle-focus: the refusal cleared this caller's settle record —
      // focus was never moved off Next (no reclaim, no strand to body).
      expect(document.activeElement).toBe(nextBtn);
      expect(nextBtn.disabled).toBe(false); // claim released immediately, not held to the failsafe
      // Hold cleared: the very next click rotates (claim not wedged).
      await act(async () => { setSettingsBusy({ backupAction: null }); });
      await act(async () => { fireEvent.click(nextBtn); });
      await vi.waitFor(() => expect(rotates()).toBe(rotatesBefore + 1));
    } finally {
      invokeSpy.mockRestore();
      await act(async () => { setSettingsBusy({ backupAction: null }); });
    }
  });

  it('round-50 #96: sortLibrary TYPE — primary key is the canonical type LABEL (application < photo < scene < video < web, padded/cased types canonicalized), name only breaks ties within a type', () => {
    const mk = (wallpaperId: string, title: string, type: string) => ({ wallpaperId, title, type, bytes: 1 }) as never;
    const items = [
      mk('w:aaa-video', 'AAA Video', ' VIDEO '),
      mk('w:zzz-scene', 'ZZZ Scene', 'scene'),
      mk('w:bbb-web', 'BBB Web', 'web'),
      mk('w:yyy-app', 'YYY App', 'application'),
      mk('w:aaa-scene', 'AAA Scene', 'Scene'),
      mk('w:mmm-photo', 'MMM Photo', 'photo'),
    ];
    expect(sortLibrary(items, 'type').map((w) => w.title)).toEqual([
      'YYY App', 'MMM Photo', 'AAA Scene', 'ZZZ Scene', 'AAA Video', 'BBB Web',
    ]);
    // Input order preserved (no mutation of the caller's array).
    expect(items.map((w) => (w as unknown as { title: string }).title)).toEqual([
      'AAA Video', 'ZZZ Scene', 'BBB Web', 'YYY App', 'AAA Scene', 'MMM Photo',
    ]);
  });

  it('round-50 #96: sortLibrary DEFAULT (title_desc) is the EXACT reverse of A–Z whatever the input order, and an unknown sort value falls to the same default', () => {
    const mk = (wallpaperId: string, title: string) => ({ wallpaperId, title, type: 'scene', bytes: 1 }) as never;
    const shuffled = [mk('w:mmm', 'MMM'), mk('w:aaa-video', 'AAA Video'), mk('w:zzz', 'ZZZ'), mk('w:aaa-scene', 'AAA Scene'), mk('w:bbb', 'BBB')];
    const asc = sortLibrary(shuffled, 'name').map((w) => w.title);
    expect(asc).toEqual(['AAA Scene', 'AAA Video', 'BBB', 'MMM', 'ZZZ']);
    expect(sortLibrary(shuffled, 'title_desc').map((w) => w.title)).toEqual([...asc].reverse());
    expect(sortLibrary(shuffled, 'bogus' as never).map((w) => w.title)).toEqual([...asc].reverse());
    expect(sortLibrary([...shuffled].reverse(), 'title_desc').map((w) => w.title)).toEqual([...asc].reverse());
  });

  it('round-51 #96: sortLibrary ASCII-fold + tie-break — A–Z folds ONLY ASCII case (É/Ä stay unfolded and sort by UTF-8 bytes after z, never locale-collated next to e/a); fold-equal titles fall to the BINARY wallpaperId tie-break (byte order: 1 < 10 < 2); size ties break by the same name comparator; title_desc negates title AND tie-break', () => {
    const mk = (wallpaperId: string, title: string, bytes = 1) => ({ wallpaperId, title, type: 'scene', bytes }) as never;
    // ASCII fold: 'Zebra' folds to 'zebra' (after apple); 'Éclair' does NOT
    // fold to 'eclair' — its UTF-8 bytes (0xC3…) sort after 'z'.
    const folded = sortLibrary([
      mk('w:eclair', 'Éclair'),
      mk('w:zebra', 'Zebra'),
      mk('w:apple', 'apple'),
      mk('w:apfel', 'Äpfel'),
    ], 'name').map((w) => w.wallpaperId);
    expect(folded).toEqual(['w:apple', 'w:zebra', 'w:apfel', 'w:eclair']);
    // Fold-equal titles ('Rain'/'RAIN'/'rain') → binary id order.
    const tied = [
      mk('workshop:2', 'Rain'),
      mk('workshop:10', 'RAIN'),
      mk('workshop:1', 'rain'),
    ];
    expect(sortLibrary(tied, 'name').map((w) => w.wallpaperId)).toEqual(['workshop:1', 'workshop:10', 'workshop:2']);
    // title_desc negates the tie-break too (exact reverse).
    expect(sortLibrary(tied, 'title_desc').map((w) => w.wallpaperId)).toEqual(['workshop:2', 'workshop:10', 'workshop:1']);
    // Size ties break by the same fold+id comparator; larger bytes first.
    const sized = [
      mk('workshop:2', 'Rain', 10),
      mk('workshop:1', 'rain', 10),
      mk('workshop:9', 'Aardvark', 99),
    ];
    expect(sortLibrary(sized, 'size').map((w) => w.wallpaperId)).toEqual(['workshop:9', 'workshop:1', 'workshop:2']);
    // Digit titles compare bytewise, not numerically ('10cc' < '2cc').
    expect(sortLibrary([mk('w:2cc', '2cc'), mk('w:10cc', '10cc')], 'name').map((w) => w.wallpaperId))
      .toEqual(['w:10cc', 'w:2cc']);
  });

  it('round-50 #96: Library sort SELECTED default — fresh prefs, legacy recent, and bogus persisted sorts all select Title Z–A in the Sort library dropdown', async () => {
    const comboText = () => screen.getByRole('combobox', { name: 'Sort library' }).textContent;
    localStorage.removeItem('truongpaper.library');
    await act(async () => { render(<App />); });
    await screen.findByRole('button', { name: 'Details for Neon Rain City' });
    expect(comboText()).toContain('Title Z–A');
    cleanup();
    localStorage.setItem('truongpaper.library', JSON.stringify({ filter: 'all', sort: 'recent' }));
    await act(async () => { render(<App />); });
    await screen.findByRole('button', { name: 'Details for Neon Rain City' });
    expect(comboText()).toContain('Title Z–A');
    cleanup();
    localStorage.setItem('truongpaper.library', JSON.stringify({ filter: 'all', sort: 'bogus-sort' }));
    await act(async () => { render(<App />); });
    await screen.findByRole('button', { name: 'Details for Neon Rain City' });
    expect(comboText()).toContain('Title Z–A');
  });
});

describe('round-52 #96 improvements legs', () => {
  it('mixed diagnostics RENDER: non-string entries (number/null/object/NaN) never reach the drawer — only strings render, the count is the string count; an in-place same-length mutation re-filters via the content fingerprint', async () => {
    await act(async () => { render(<App />); });
    await act(async () => { fireEvent.click(await screen.findByRole('button', { name: 'Details for Neon Rain City' })); });
    const mixed: unknown[] = ['Shader foo52 skipped', 42, null, 'Texture bar52 missing', { bad: 52 }, Number.NaN];
    await act(async () => {
      useAppStore.setState({ diagnosticsByWallpaper: { [NEON]: mixed } as never });
    });
    await act(async () => {});
    const summary = screen.getByText('Scene report (2)');
    const details = summary.closest('details')!;
    expect(within(details).getByText('Shader foo52 skipped')).toBeTruthy();
    expect(within(details).getByText('Texture bar52 missing')).toBeTruthy();
    expect(details.textContent).not.toContain('42');
    expect(details.textContent).not.toContain('[object');
    // Same array identity + length, one element swapped string→number:
    // the fingerprint must miss and re-filter (identity+length alone
    // would serve the stale 2-string copy).
    mixed[0] = 4242;
    await act(async () => {
      useAppStore.setState((s) => ({ diagnosticsByWallpaper: { ...s.diagnosticsByWallpaper } }));
    });
    await act(async () => {});
    expect(screen.getByText('Scene report (1)')).toBeTruthy();
    expect(screen.queryByText('Shader foo52 skipped')).toBeNull();
    expect(screen.getByText('Texture bar52 missing')).toBeTruthy();
    // NaN-carrying array: Object.is fingerprint keeps identity stable —
    // a forced re-render neither loops nor drops the string entry.
    const withNaN: unknown[] = [Number.NaN, 'Gamma52 diag'];
    await act(async () => {
      useAppStore.setState({ diagnosticsByWallpaper: { [NEON]: withNaN } as never });
    });
    await act(async () => {});
    expect(screen.getByText('Scene report (1)')).toBeTruthy();
    expect(screen.getByText('Gamma52 diag')).toBeTruthy();
    await act(async () => {
      useAppStore.setState((s) => ({ diagnosticsByWallpaper: { ...s.diagnosticsByWallpaper } }));
    });
    await act(async () => {});
    expect(screen.getByText('Gamma52 diag')).toBeTruthy();
  });

  it('round-52 #96: sortLibrary ASTRAL-vs-BMP — UTF-8 byte order puts every astral title after the BMP edge (U+E000 < U+FFFF < U+10000), where UTF-16 code-unit order would interleave the lead surrogate (U+D800) before U+E000; desc is the exact reverse and the id tie-break is byte order too', () => {
    const mk = (wallpaperId: string, title: string, bytes = 1) => ({ wallpaperId, title, type: 'scene', bytes }) as never;
    const GRIN = '\u{1F600} grin52'; // astral: UTF-8 F0…, UTF-16 lead D83D
    const LINEAR = '\u{10000} linear52'; // astral: UTF-8 F0 90…, UTF-16 lead D800
    const PRIVATE = '\uE000 private52'; // BMP private use: UTF-8 EE…
    const BMP_EDGE = '\uFFFF edge52'; // BMP max: UTF-8 EF BF BF
    const items = [
      mk('w:grin', GRIN),
      mk('w:linear', LINEAR),
      mk('w:private', PRIVATE),
      mk('w:edge', BMP_EDGE),
      mk('w:zebra', 'zebra52'),
    ];
    // UTF-8 byte order of the first significant byte: 'z'(0x7A) <
    // U+E000(0xEE) < U+FFFF(0xEF) < U+10000(0xF0 0x90) < U+1F600(0xF0 0x9F).
    // JS string < would order both astrals (lead surrogates D800/D83D)
    // BEFORE U+E000.
    expect(sortLibrary(items, 'name').map((w) => w.wallpaperId)).toEqual([
      'w:zebra', 'w:private', 'w:edge', 'w:linear', 'w:grin',
    ]);
    const asc = sortLibrary(items, 'name').map((w) => w.wallpaperId);
    expect(sortLibrary(items, 'title_desc').map((w) => w.wallpaperId)).toEqual([...asc].reverse());
    // Fold-equal astral/BMP titles: the BINARY id tie-break is UTF-8 too.
    const tied = [
      mk('w:\u{10000}b', 'Rain'),
      mk('w:\uE000a', 'RAIN'),
    ];
    expect(sortLibrary(tied, 'name').map((w) => w.wallpaperId)).toEqual(['w:\uE000a', 'w:\u{10000}b']);
    expect(sortLibrary(tied, 'title_desc').map((w) => w.wallpaperId)).toEqual(['w:\u{10000}b', 'w:\uE000a']);
  });
});
