// @vitest-environment jsdom
// tests/round12.test.tsx — download cancel, single-flight migration, light tray load, Escape layering.
import { afterEach, beforeAll, beforeEach, describe, expect, it, vi } from 'vitest';
import { act, cleanup, fireEvent, render, screen, waitFor } from '@testing-library/react';
import React, { useRef } from 'react';

const invokeMock = vi.fn(async (_cmd: string, _args?: unknown): Promise<unknown> => null);
vi.mock('@tauri-apps/api/core', () => ({
  invoke: (cmd: string, args?: unknown) => invokeMock(cmd, args),
  convertFileSrc: (p: string) => p,
}));
vi.mock('@tauri-apps/api/event', () => ({ listen: vi.fn(async () => () => {}), emit: vi.fn(async () => undefined) }));
vi.mock('@tauri-apps/api/window', () => ({
  getCurrentWindow: () => ({
    minimize: vi.fn(async () => {}),
    toggleMaximize: vi.fn(async () => {}),
    isMaximized: vi.fn(async () => false),
    hide: vi.fn(async () => {}),
    onResized: vi.fn(async () => () => {}),
  }),
}));

import { App } from '../src/App';
import { VirtualGrid } from '../src/components/VirtualGrid';
import { useModalFocus } from '../src/lib/useModalFocus';
import {
  isCancelMessage,
  isCancelledDownload,
  legacyAlbumsToMigrate,
  pruneDownloads,
  replaceWallpaper,
  useAppStore,
} from '../src/store/useAppStore';
import type { WallpaperItem } from '../src/types/ipc';

const initial = useAppStore.getState();
const item = (id: string, title = id) => ({ wallpaperId: id, title }) as unknown as WallpaperItem;

beforeAll(() => {
  vi.spyOn(HTMLCanvasElement.prototype, 'getContext').mockImplementation(
    () =>
      new Proxy({}, { get: (_t, prop) => (prop === 'createRadialGradient' ? () => ({ addColorStop() {} }) : () => {}) }) as never
  );
});

beforeEach(() => {
  invokeMock.mockReset();
  invokeMock.mockImplementation(async () => null);
  localStorage.clear();
  useAppStore.setState(initial, true);
});
afterEach(() => cleanup());

describe('download cancel', () => {
  it('treats a cancelled download as a cancel, not a failure', () => {
    expect(isCancelledDownload({ state: 'cancelled' })).toBe(true);
    expect(isCancelledDownload({ state: 'error', error: 'Download cancelled.' })).toBe(true);
    expect(isCancelledDownload({ state: 'error', error: 'disk full' })).toBe(false);
    expect(isCancelledDownload({ state: 'downloading' })).toBe(false);
    // Round-34: a downloading card carrying a cancel MESSAGE is still not
    // a cancelled download — only state 'cancelled', or state 'error' with
    // the cancel message, counts (the message alone must not drop the card).
    expect(isCancelledDownload({ state: 'downloading', error: 'Download cancelled.' })).toBe(false);
    expect(isCancelMessage(new Error('Download cancelled.'))).toBe(true);
    // Round-35: the STRING form positive case — download paths reject with
    // bare strings too (errorMessage passes strings through), and the
    // cancel suppression in the download-missing batch keys off it.
    expect(isCancelMessage('Download cancelled.')).toBe(true);
    expect(isCancelMessage('download cancelled by user')).toBe(true);
    expect(isCancelMessage('disk full')).toBe(false);
    // Round-39 #22: `^`-ANCHOR negatives — the cancel phrase MID-string
    // (or after leading whitespace) is NOT a cancel: only a message
    // STARTING with it counts. An unanchored regex would pass every
    // positive above yet misclassify these as cancellations.
    expect(isCancelMessage('prefix Download cancelled.')).toBe(false);
    expect(isCancelMessage(' Download cancelled.')).toBe(false);
    expect(isCancelMessage(new Error('xx download cancelled by user'))).toBe(false);
    expect(isCancelMessage('...download cancelled')).toBe(false);
    // Message-variant positives on the same helper: case-insensitive,
    // exact, and prefix-with-suffix forms.
    expect(isCancelMessage('DOWNLOAD CANCELLED BY USER')).toBe(true);
    expect(isCancelMessage('download cancelled')).toBe(true);
    expect(isCancelMessage(new Error('Download cancelled: user aborted'))).toBe(true);
    // Round-39 #22: the same variants through the ERROR-STATE helper
    // (state 'error' + message): mid-string/leading-space negatives,
    // case/suffix positives, and the no-message fallbacks.
    expect(isCancelledDownload({ state: 'error', error: 'prefix Download cancelled.' })).toBe(false);
    expect(isCancelledDownload({ state: 'error', error: ' Download cancelled.' })).toBe(false);
    expect(isCancelledDownload({ state: 'error', error: 'DOWNLOAD CANCELLED' })).toBe(true);
    expect(isCancelledDownload({ state: 'error', error: 'download cancelled by user' })).toBe(true);
    expect(isCancelledDownload({ state: 'error', error: 'Download cancelled.' })).toBe(true);
    expect(isCancelledDownload({ state: 'error', error: null })).toBe(false);
    expect(isCancelledDownload({ state: 'error' })).toBe(false);
    expect(isCancelledDownload({ state: 'cancelled', error: 'disk full' })).toBe(true);
  });

  it('keeps unread failures when a new download starts', () => {
    // Round-43 #94 fixture: the cancelled states MUST be in the
    // fixture — prune drops 'cancelled' cards (and completed), keeps
    // 'downloading' and ALL 'error' cards by STATE alone (an
    // error-state card carrying the cancel message is dropped at
    // ingest by isCancelledDownload, not here — prune keeps it).
    const kept = pruneDownloads({
      a: { state: 'error' },
      b: { state: 'completed' },
      c: { state: 'downloading' },
      d: { state: 'cancelled' },
      e: { state: 'error', error: 'Download cancelled.' },
      f: { state: 'cancelled', error: 'disk full' },
    });
    expect(Object.keys(kept).sort()).toEqual(['a', 'c', 'e']);
    expect(kept.d).toBeUndefined();
    expect(kept.f).toBeUndefined();
    expect(kept.b).toBeUndefined();
  });
});

describe('replaceWallpaper', () => {
  it('swaps only the named item', () => {
    const current = [item('a', 'edited'), item('b', 'old')];
    const out = replaceWallpaper(current, [item('a', 'server'), item('b', 'new')], 'b');
    expect(out.map((w) => w.title)).toEqual(['edited', 'new']);
    expect(replaceWallpaper(current, [], 'b')).toBe(current);
    // Round-34: a title change RE-SORTS (re-inserted at its sorted
    // position), it does not stay in its old slot — Bravo→Zebra moves
    // the item from the middle to the end.
    const sorted = [item('a', 'Alpha'), item('b', 'Bravo'), item('c', 'Charlie')];
    const moved = replaceWallpaper(sorted, [item('b', 'Zebra')], 'b');
    expect(moved.map((w) => w.wallpaperId)).toEqual(['a', 'c', 'b']);
    expect(moved.map((w) => w.title)).toEqual(['Alpha', 'Charlie', 'Zebra']);
  });

  it('round-55 #94 HOSTILE replaceWallpaper: hostile CURRENT entries are kept (upsert guard, passes today), but hostile LISTED entries and a non-array listed must degrade to no-match — currently `listed.find((w) => w.wallpaperId === id)` reads ids UNGUARDED, so a throwing/null entry ahead of the target (or a null listed) throws out of the replacer instead of replacing — KEPT prod-owned failure', () => {
    const throwingEntry: Record<string, unknown> = { title: 'Hostile55' };
    Object.defineProperty(throwingEntry, 'wallpaperId', {
      configurable: true,
      get() { throw new Error('hostile replace55'); },
    });
    const current = [throwingEntry, item('a', 'Alpha'), item('b', 'Bravo')] as never[];
    // Hostile in CURRENT: upsert's guarded filter keeps it (this leg passes).
    const kept = replaceWallpaper(current as never, [item('b', 'BravoNew')], 'b');
    expect(kept.indexOf(throwingEntry as never)).toBeGreaterThanOrEqual(0);
    expect(kept.map((w) => { try { return w.wallpaperId; } catch { return 'hostile'; } }))
      .toEqual(expect.arrayContaining(['hostile', 'a', 'b']));
    expect(kept.find((w) => { try { return w.wallpaperId === 'b'; } catch { return false; } })?.title).toBe('BravoNew');
    // Hostile in LISTED ahead of the target: must read as no-match and still replace.
    const replaced = replaceWallpaper(current as never, [throwingEntry, item('b', 'BravoNew2')] as never, 'b');
    expect(replaced.find((w) => { try { return w.wallpaperId === 'b'; } catch { return false; } })?.title).toBe('BravoNew2');
    // Null/primitive listed entries ahead of the target: skipped, target replaced.
    const skipped = replaceWallpaper(current as never, [null, 'primitive55', item('b', 'BravoNew3')] as never, 'b');
    expect(skipped.find((w) => { try { return w.wallpaperId === 'b'; } catch { return false; } })?.title).toBe('BravoNew3');
    // Non-array listed: current returned unchanged (identity, like the empty-list leg).
    expect(replaceWallpaper(current as never, null as never, 'b')).toBe(current);
  });
});

describe('load', () => {
  it('light load fetches status, monitors, library and settings, and skips the rest', async () => {
    const photoStatus = { filterMode: 'all', cachedBytes: 12345, marker: 'light-status' };
    // Round-35: TWO monitors with a seeded VALID NON-FIRST selection — a
    // light landing that "repairs" the selection to monitors[0] would
    // pass a single-monitor fixture (first IS the only choice).
    const monitors = [
      { monitorId: 'M-light-first', name: 'First Monitor', userPaused: false },
      { monitorId: 'M-light', name: 'Light Monitor', userPaused: false },
    ];
    const wallpapers = [{ wallpaperId: 'w-light', userProperties: {}, adjustments: {} }];
    const settings = { fpsCap: 77, marker: 'light-settings' };
    invokeMock.mockImplementation(async (cmd) => {
      if (cmd === 'photo_get_status') return photoStatus;
      if (cmd === 'monitors_list') return monitors;
      if (cmd === 'library_list_wallpapers') return wallpapers;
      if (cmd === 'settings_get') return settings;
      return {};
    });
    localStorage.setItem('truongpaper.savedAlbums', JSON.stringify([{ albumSlug: 'never-migrated' }]));
    // Round-32: seed the slices the light path must NOT touch, with
    // non-default values — the landed-slice asserts below (from the
    // empty initial state) cannot distinguish "preserved" from "never
    // written". Playlists (+selection/gate), saved albums, presets and
    // the Steam account must all SURVIVE a light load byte-identical.
    const seededPlaylists = [{ playlistId: 'keep-pl', name: 'Keep' } as never];
    const seededAlbums = [{ albumSlug: 'keep-album', displayName: 'Keep Album', albumUrl: '', isEnabled: true, addedAt: 7 } as never];
    const seededPresets = { 'w-light': [{ presetId: 'keep-preset', wallpaperId: 'w-light', name: 'Keep', properties: {}, adjustments: {} } as never] };
    useAppStore.setState({
      selectedMonitorId: 'M-light', // valid, non-first: must survive the light load
      playlists: seededPlaylists, playlistsLoaded: true, selectedPlaylistId: 'keep-pl',
      savedAlbums: seededAlbums, presetsByWallpaper: seededPresets, steamAccount: 'keep-user',
      // Round-34: seed the per-slice loaded gates too (true) — the light
      // path must preserve them, not reset them to the initial false.
      savedAlbumsLoaded: true, presetsLoaded: true,
    });
    await useAppStore.getState().refreshAll({ light: true });
    const cmds = invokeMock.mock.calls.map((c) => c[0]);
    // Exact invoke set: the four light fetches, nothing else (in particular
    // no steam_account — the light tray load must not touch Steam state).
    expect([...cmds].sort()).toEqual(['library_list_wallpapers', 'monitors_list', 'photo_get_status', 'settings_get']);
    expect(cmds).not.toContain('steam_account');
    expect(useAppStore.getState().photoStatus).toBe(photoStatus);
    expect(useAppStore.getState().monitors).toEqual(monitors);
    expect(useAppStore.getState().selectedMonitorId).toBe('M-light');
    expect(useAppStore.getState().wallpapers).toEqual(wallpapers);
    expect(useAppStore.getState().settings).toEqual(settings); // round-53: landings publish a guarded snapshot copy
    expect(useAppStore.getState().settings).not.toBe(settings);
    // Negative: no playlists, albums, presets — and no legacy migration writes.
    expect(cmds).not.toContain('playlist_list');
    expect(cmds).not.toContain('photo_list_albums');
    expect(cmds).not.toContain('wallpaper_list_presets');
    expect(cmds).not.toContain('photo_add_album');
    // LEGACY KEY SURVIVAL: the light load neither migrates NOR consumes the
    // pre-backend localStorage albums — the seeded key is byte-identical
    // afterwards, so a later FULL load can still migrate it exactly once.
    // (Asserting only "no photo_add_album call" would pass even if the
    // light path silently deleted the un-migrated albums.)
    expect(localStorage.getItem('truongpaper.savedAlbums')).toBe(JSON.stringify([{ albumSlug: 'never-migrated' }]));
    expect(useAppStore.getState().loaded).toBe(true);
    // Seeded slices survive the light load untouched (not wiped to the
    // initial []/{}/null by a light landing that rewrote them).
    expect(useAppStore.getState().playlists).toEqual(seededPlaylists);
    expect(useAppStore.getState().playlistsLoaded).toBe(true);
    expect(useAppStore.getState().selectedPlaylistId).toBe('keep-pl');
    expect(useAppStore.getState().savedAlbums).toEqual(seededAlbums);
    expect(useAppStore.getState().presetsByWallpaper).toEqual(seededPresets);
    // Round-34: the seeded loaded gates survive the light load (a light
    // landing resetting them to false would pass every assert above).
    expect(useAppStore.getState().savedAlbumsLoaded).toBe(true);
    expect(useAppStore.getState().presetsLoaded).toBe(true);
    expect(useAppStore.getState().steamAccount).toBe('keep-user');
  });

  it('round-44 #94 (round12): light load REPAIRS an invalid selection to the first monitor — unknown id, known-but-removed id, and null all land on monitors[0]', async () => {
    const monitors = [
      { monitorId: 'M-first', name: 'First Monitor', userPaused: false },
      { monitorId: 'M-second', name: 'Second Monitor', userPaused: false },
    ];
    invokeMock.mockImplementation(async (cmd) => {
      if (cmd === 'photo_get_status') return { filterMode: 'all', cachedBytes: 1 };
      if (cmd === 'monitors_list') return monitors;
      if (cmd === 'library_list_wallpapers') return [];
      if (cmd === 'settings_get') return { fpsCap: 60 };
      return {};
    });
    const runLeg = async (seed: Record<string, unknown>, expected: string, label: string) => {
      invokeMock.mockClear();
      useAppStore.setState(seed as never);
      await useAppStore.getState().refreshAll({ light: true });
      const cmds = invokeMock.mock.calls.map((c) => c[0]);
      expect([...cmds].sort(), label).toEqual(['library_list_wallpapers', 'monitors_list', 'photo_get_status', 'settings_get']);
      expect(useAppStore.getState().selectedMonitorId, label).toBe(expected);
      expect(useAppStore.getState().monitors.map((m) => m.monitorId), label).toEqual(['M-first', 'M-second']);
    };
    // Unknown selection (never in the store's list): repaired to first
    // (the valid non-first selection preservation leg above covers the
    // keep-branch; an always-first mutant fails THAT leg, an
    // always-keep mutant fails THIS one).
    await runLeg({ selectedMonitorId: 'M-gone', monitors: [] }, 'M-first', 'unknown selection repaired');
    // Known-but-removed: the selected display was in the store list
    // before the landing and is gone from the snapshot.
    await runLeg(
      { selectedMonitorId: 'M-gone', monitors: [{ monitorId: 'M-gone', name: 'Gone', userPaused: false }] },
      'M-first',
      'known-but-removed selection repaired',
    );
    // Null selection: seeded to the first monitor.
    await runLeg({ selectedMonitorId: null, monitors: [] }, 'M-first', 'null selection seeded to first');
  });

  it('flags a failed load and clears it on the next success', async () => {
    invokeMock.mockImplementation(async (cmd) => { if (cmd === 'settings_get') throw new Error('boom'); return []; });
    await expect(useAppStore.getState().refreshAll()).rejects.toThrow('boom');
    expect(useAppStore.getState().loadFailed).toBe(true);
    invokeMock.mockImplementation(async (cmd) => (cmd === 'settings_get' ? { fpsCap: 60 } : []));
    await useAppStore.getState().refreshAll();
    expect(useAppStore.getState().loadFailed).toBe(false);
  });

  it('round-34: overlapping loads seq guard — a stale success cannot clear a newer failure, and a stale failure cannot flag a newer success', async () => {
    // Only the NEWEST load may clear/set loadFailed (refreshAll captures
    // the loadAll seq and guards both paths on it; loadAll drops a stale
    // snapshot outright). Sequential legs above cannot see a missing
    // guard — both directions are raced here with gated settings_get.
    // Direction 1: stale SUCCESS landing after a NEWER failure.
    let releaseFirst!: () => void;
    const firstGate = new Promise<void>((resolve) => { releaseFirst = resolve; });
    let settingsCalls = 0;
    invokeMock.mockImplementation(async (cmd) => {
      if (cmd === 'settings_get') {
        settingsCalls += 1;
        if (settingsCalls === 1) { await firstGate; return { fpsCap: 111 }; }
        throw new Error('newer load failed');
      }
      return [];
    });
    const first = useAppStore.getState().refreshAll();
    await vi.waitFor(() => expect(settingsCalls).toBe(1));
    const second = useAppStore.getState().refreshAll();
    await expect(second).rejects.toThrow('newer load failed');
    expect(useAppStore.getState().loadFailed).toBe(true);
    releaseFirst();
    await first; // stale success resolves (dropped), never throws
    // …and must NOT clear the newer failure's flag (nor land its snapshot).
    expect(useAppStore.getState().loadFailed).toBe(true);
    expect(useAppStore.getState().loaded).toBe(false);

    // Direction 2: stale FAILURE landing after a NEWER success.
    settingsCalls = 0;
    let rejectFirst!: (error: Error) => void;
    const firstFailGate = new Promise<unknown>((_resolve, reject) => { rejectFirst = reject; });
    invokeMock.mockImplementation(async (cmd) => {
      if (cmd === 'settings_get') {
        settingsCalls += 1;
        if (settingsCalls === 1) return firstFailGate;
        return { fpsCap: 222 };
      }
      return [];
    });
    const staleFirst = useAppStore.getState().refreshAll();
    const staleAssert = expect(staleFirst).rejects.toThrow('stale load failed');
    await vi.waitFor(() => expect(settingsCalls).toBe(1));
    await useAppStore.getState().refreshAll(); // newer success lands
    expect(useAppStore.getState().loadFailed).toBe(false);
    expect(useAppStore.getState().settings).toEqual({ fpsCap: 222 });
    rejectFirst(new Error('stale load failed'));
    await staleAssert; // the stale caller still sees its own failure…
    // …but it must NOT flag loadFailed over the newer success.
    expect(useAppStore.getState().loadFailed).toBe(false);
    expect(useAppStore.getState().settings).toEqual({ fpsCap: 222 });
  });

  it('runs one album migration at a time and counts "not found" albums as done', async () => {
    localStorage.setItem('truongpaper.savedAlbums', JSON.stringify([{ albumSlug: 'gone' }, { albumSlug: 'ok' }]));
    let release: () => void = () => {};
    const gate = new Promise<void>((r) => { release = r; });
    invokeMock.mockImplementation(async (cmd, args) => {
      if (cmd === 'photo_list_albums') return [];
      if (cmd === 'photo_add_album') {
        await gate;
        if ((args as { urlOrSlug: string }).urlOrSlug === 'gone') throw new Error("Album 'gone' not found or has no public photos");
        return {};
      }
      return [];
    });
    // Sequential overlap: start the first load, wait until its migration is
    // actually in flight (gated inside photo_add_album), then start the
    // second load while the first migration is still running.
    const first = useAppStore.getState().refreshAll();
    await vi.waitFor(() => expect(invokeMock.mock.calls.some((c) => c[0] === 'photo_add_album')).toBe(true));
    const second = useAppStore.getState().refreshAll();
    // Round-35: EXACTLY ONE add in flight while gated — the second load,
    // started mid-migration, must join the single-flight migration, not
    // issue a parallel first add of its own. (Give the second load a full
    // macrotask of microtask draining to attempt it before counting.)
    await new Promise((resolve) => setTimeout(resolve, 0));
    await Promise.resolve();
    const addsInFlight = invokeMock.mock.calls.filter((c) => c[0] === 'photo_add_album');
    expect(addsInFlight).toHaveLength(1);
    expect(addsInFlight.map((c) => (c[1] as { urlOrSlug: string }).urlOrSlug)).toEqual(['gone']);
    release();
    await Promise.all([first, second]);
    // Settle first, then recount: the migration writes its flag only after
    // every album is done, and the single-flight promise clears in the same
    // microtask chain. Waiting for the flag plus one macrotask of settling
    // means a duplicate (double-write) migration would already have issued
    // its extra photo_add_album calls by the time we count — a transient
    // "length is 2" poll could pass moments before the second write lands.
    await vi.waitFor(() => expect(localStorage.getItem('truongpaper.backendListsMigrated')).toBe('true'));
    await new Promise((resolve) => setTimeout(resolve, 0));
    await Promise.resolve();
    const adds = invokeMock.mock.calls.filter((c) => c[0] === 'photo_add_album');
    expect(adds.map((c) => (c[1] as { urlOrSlug: string }).urlOrSlug)).toEqual(['gone', 'ok']); // exactly one migration, no double-write
    expect(localStorage.getItem('truongpaper.savedAlbums')).toBeNull();
  });

  it('round-41 #33: TRANSIENT 404 twin — "endpoint not found (HTTP 404)" is retryable: flag NOT written, legacy keys kept verbatim, retry succeeds', async () => {
    // Negative twin of the permanent "Album '<slug>' not found or has no
    // public photos" shape above: a loose /not found/i classification
    // would also exempt this TRANSIENT endpoint error, write the
    // migrated flag, and DELETE the legacy keys — losing every saved
    // album permanently instead of retrying next launch.
    const legacyAlbums = JSON.stringify([{ albumSlug: 'transient-album', displayName: 'Transient', albumUrl: '', isEnabled: true, addedAt: 1 }]);
    const legacyPresets = JSON.stringify([{ presetId: 'legacy-p404' }]);
    localStorage.setItem('truongpaper.savedAlbums', legacyAlbums);
    localStorage.setItem('truongpaper.presets', legacyPresets);
    let endpointDown = true;
    invokeMock.mockImplementation(async (cmd: string) => {
      if (cmd === 'photo_list_albums') return [];
      if (cmd === 'photo_add_album') {
        if (endpointDown) throw new Error('endpoint not found (HTTP 404)');
        return {};
      }
      return [];
    });
    await useAppStore.getState().refreshAll();
    // Flag NOT written; BOTH legacy keys kept byte-identical for retry.
    expect(localStorage.getItem('truongpaper.backendListsMigrated')).toBeNull();
    expect(localStorage.getItem('truongpaper.savedAlbums')).toBe(legacyAlbums);
    expect(localStorage.getItem('truongpaper.presets')).toBe(legacyPresets);
    expect(invokeMock.mock.calls.filter((c) => c[0] === 'photo_add_album').map((c) => (c[1] as { urlOrSlug: string }).urlOrSlug))
      .toEqual(['transient-album']);
    // Retry next launch (endpoint healed): migration runs again from the
    // KEPT legacy keys, writes the flag, and removes them.
    endpointDown = false;
    invokeMock.mockClear();
    await useAppStore.getState().refreshAll();
    expect(invokeMock.mock.calls.filter((c) => c[0] === 'photo_add_album').map((c) => (c[1] as { urlOrSlug: string }).urlOrSlug))
      .toEqual(['transient-album']);
    expect(localStorage.getItem('truongpaper.backendListsMigrated')).toBe('true');
    expect(localStorage.getItem('truongpaper.savedAlbums')).toBeNull();
    expect(localStorage.getItem('truongpaper.presets')).toBeNull();
  });

  it('round-45 #94 (round12): non-array albums round12 leg — resolved non-array soft-fails DISTINCTLY (savedAlbumsLoaded false), prior albums survive, no flag/legacy delete', async () => {
    const priorAlbums = [{ albumSlug: 'keep-45', displayName: 'Keep 45', albumUrl: '', isEnabled: true, addedAt: 1 } as never];
    const legacyJson = JSON.stringify([{ albumSlug: 'legacy-45', displayName: 'Legacy 45', albumUrl: '', isEnabled: true, addedAt: 1 }]);
    localStorage.setItem('truongpaper.savedAlbums', legacyJson);
    useAppStore.setState({ savedAlbums: priorAlbums, savedAlbumsLoaded: true, albumsLoadFailed: false });
    invokeMock.mockImplementation(async (cmd: string) => {
      if (cmd === 'photo_list_albums') return { not: 'an-array' };
      return [];
    });
    await expect(useAppStore.getState().refreshAll()).resolves.toBeUndefined();
    const s = useAppStore.getState();
    expect(s.loaded).toBe(true);
    expect(s.savedAlbumsLoaded).toBe(false);
    expect(s.albumsLoadFailed).toBe(true);
    expect(s.savedAlbums).toEqual(priorAlbums);
    expect(invokeMock.mock.calls.some((c) => c[0] === 'photo_add_album')).toBe(false);
    expect(localStorage.getItem('truongpaper.backendListsMigrated')).toBeNull();
    expect(localStorage.getItem('truongpaper.savedAlbums')).toBe(legacyJson);
  });

  it('round-46 #94 (round12): albums malformed-ENTRY legs — null / slug-less / numeric-slug entries shape-fail DISTINCTLY (savedAlbumsLoaded false), prior albums survive, no flag/legacy delete', async () => {
    const priorAlbums = [{ albumSlug: 'keep-46', displayName: 'Keep 46', albumUrl: '', isEnabled: true, addedAt: 1 } as never];
    const legacyJson = JSON.stringify([{ albumSlug: 'legacy-46', displayName: 'Legacy 46', albumUrl: '', isEnabled: true, addedAt: 1 }]);
    const malformedPayloads: unknown[] = [
      [null],
      [{ displayName: 'Slug-less 46', albumUrl: '', isEnabled: true, addedAt: 1 }],
      [{ albumSlug: 42, displayName: 'Numeric 46', albumUrl: '', isEnabled: true, addedAt: 1 }],
      [{ albumSlug: 'good-46', displayName: 'Good 46', albumUrl: '', isEnabled: true, addedAt: 1 }, null],
    ];
    for (const payload of malformedPayloads) {
      invokeMock.mockClear();
      localStorage.clear();
      localStorage.setItem('truongpaper.savedAlbums', legacyJson);
      useAppStore.setState({ savedAlbums: priorAlbums, savedAlbumsLoaded: true, albumsLoadFailed: false });
      invokeMock.mockImplementation(async (cmd: string) => {
        if (cmd === 'photo_list_albums') return payload;
        return [];
      });
      await expect(useAppStore.getState().refreshAll()).resolves.toBeUndefined();
      const s = useAppStore.getState();
      expect(s.loaded).toBe(true);
      // Whole-payload shape failure: the slice does NOT claim loaded
      // (distinct from the caught-reject leg), prior albums survive.
      expect(s.savedAlbumsLoaded).toBe(false);
      expect(s.albumsLoadFailed).toBe(true);
      expect(s.savedAlbums).toEqual(priorAlbums);
      expect(invokeMock.mock.calls.some((c) => c[0] === 'photo_add_album')).toBe(false);
      expect(localStorage.getItem('truongpaper.backendListsMigrated')).toBeNull();
      expect(localStorage.getItem('truongpaper.savedAlbums')).toBe(legacyJson);
    }
  });

  it('round-47 #94 (round12): presets MALFORMED resolved legs — string/array/null-entry/non-array-list/id-less entries soft-fail the presets slice DISTINCTLY (presetsLoadFailed, prior preserved, not loaded-claimed), whole load still lands', async () => {
    const priorPresets = { 'workshop:1': [{ presetId: 'keep-p47', wallpaperId: 'workshop:1', name: 'Keep47', properties: {}, adjustments: {} }] } as never;
    const malformedPayloads: unknown[] = [
      'not-an-object',
      [{ presetId: 'array-p47' }],
      { 'workshop:1': [null] },
      { 'workshop:1': 'not-a-list' },
      { 'workshop:1': [{ name: 'Id-less47', properties: {}, adjustments: {} }] },
      { 'workshop:1': [{ presetId: 42, wallpaperId: 'workshop:1', name: 'Numeric47', properties: {}, adjustments: {} }] },
    ];
    for (const payload of malformedPayloads) {
      invokeMock.mockClear();
      useAppStore.setState({
        presetsByWallpaper: priorPresets, presetsLoaded: true, presetsLoadFailed: false,
        loaded: false, loadFailed: false,
      });
      invokeMock.mockImplementation(async (cmd: string) => {
        if (cmd === 'wallpaper_list_presets') return payload;
        if (cmd === 'monitors_list') return [{ monitorId: 'M1', userPaused: false }];
        if (cmd === 'library_list_wallpapers') return [item('workshop:1')];
        if (cmd === 'photo_get_status') return { filterMode: 'all', cachedBytes: 47 };
        if (cmd === 'settings_get') return { fpsCap: 47 };
        if (cmd === 'photo_list_albums') return [];
        if (cmd === 'playlist_list') return [];
        return null;
      });
      await expect(useAppStore.getState().refreshAll()).resolves.toBeUndefined();
      const s = useAppStore.getState();
      expect(s.loaded).toBe(true);
      expect(s.loadFailed).toBe(false);
      // Presets slice soft-failed: failure flagged, loaded NOT claimed
      // (distinct shape-failure semantics, albums twin), prior map intact.
      expect(s.presetsLoadFailed).toBe(true);
      expect(s.presetsLoaded).toBe(false);
      expect(s.presetsByWallpaper).toEqual(priorPresets);
      // Other slices land their distinct values.
      expect(s.wallpapers.map((w) => w.wallpaperId)).toEqual(['workshop:1']);
      expect(s.settings).toMatchObject({ fpsCap: 47 });
    }
  });

  it('round-47 #94 (round12): playlists RESOLVED-malformed leg — malformed entries/non-array soft-fail ONLY the playlists slice (prior + selection survive, playlistsLoaded false), whole load still lands', async () => {
    const priorPlaylists = [{ playlistId: 'keep47pl', name: 'Keep47pl', mode: 'mixed', intervalSeconds: 60, items: [] }];
    const malformedPayloads: unknown[] = [
      [null],
      [{ name: 'Id-less47pl', mode: 'mixed', intervalSeconds: 60, items: [] }],
      [{ playlistId: 42, name: 'Numeric47pl', mode: 'mixed', intervalSeconds: 60, items: [] }],
      'not-an-array',
      [{ playlistId: 'good47pl', name: 'Good47pl', mode: 'mixed', intervalSeconds: 60, items: [] }, null],
    ];
    for (const payload of malformedPayloads) {
      invokeMock.mockClear();
      useAppStore.setState({
        playlists: priorPlaylists as never, playlistsLoaded: true, selectedPlaylistId: 'keep47pl',
        loaded: false, loadFailed: false,
      });
      invokeMock.mockImplementation(async (cmd: string) => {
        if (cmd === 'playlist_list') return payload;
        if (cmd === 'monitors_list') return [{ monitorId: 'M1', userPaused: false }];
        if (cmd === 'library_list_wallpapers') return [item('workshop:1')];
        if (cmd === 'photo_get_status') return { filterMode: 'all', cachedBytes: 48 };
        if (cmd === 'settings_get') return { fpsCap: 48 };
        if (cmd === 'photo_list_albums') return [];
        if (cmd === 'wallpaper_list_presets') return {};
        return null;
      });
      await expect(useAppStore.getState().refreshAll()).resolves.toBeUndefined();
      const s = useAppStore.getState();
      expect(s.loaded).toBe(true);
      expect(s.loadFailed).toBe(false);
      // Soft-fail slice, not whole load: gate reads false (never proven
      // loaded by this malformed read), prior list + selection survive.
      expect(s.playlistsLoaded).toBe(false);
      expect(s.playlists).toEqual(priorPlaylists);
      expect(s.selectedPlaylistId).toBe('keep47pl');
      expect(s.settings).toMatchObject({ fpsCap: 48 });
      expect(s.wallpapers.map((w) => w.wallpaperId)).toEqual(['workshop:1']);
    }
  });

  it('round-46 #94 (round12): light-load REJECTING invoke — a rejected light fetch flags loadFailed, lands NO slices (all-or-nothing), keeps prior state; the next light success clears it', async () => {
    const priorMonitors = [{ monitorId: 'M-prior46', userPaused: false, name: 'Prior' } as never];
    const priorWallpapers = [item('workshop:prior46')];
    const priorSettings = { fpsCap: 30, marker: 'prior-settings46' } as never;
    const priorPhotoStatus = { filterMode: 'all', cachedBytes: 4242, marker: 'prior-photo46' } as never;
    useAppStore.setState({
      loaded: false, loadFailed: false,
      monitors: priorMonitors, wallpapers: priorWallpapers, settings: priorSettings, photoStatus: priorPhotoStatus,
      selectedMonitorId: 'M-prior46',
    });
    invokeMock.mockImplementation(async (cmd: string) => {
      if (cmd === 'photo_get_status') throw new Error('light photo down46');
      if (cmd === 'monitors_list') return [{ monitorId: 'M-new46', userPaused: false }];
      if (cmd === 'library_list_wallpapers') return [item('workshop:new46')];
      if (cmd === 'settings_get') return { fpsCap: 60 };
      return null;
    });
    await expect(useAppStore.getState().refreshAll({ light: true })).rejects.toThrow('light photo down46');
    const s = useAppStore.getState();
    expect(s.loadFailed).toBe(true);
    expect(s.loaded).toBe(false);
    // All-or-nothing: the three RESOLVED light slices did not land either.
    expect(s.monitors).toEqual(priorMonitors);
    expect(s.wallpapers).toEqual(priorWallpapers);
    expect(s.settings).toBe(priorSettings);
    expect(s.photoStatus).toBe(priorPhotoStatus);
    // Recovery: a healthy light load lands every slice and clears the flag.
    invokeMock.mockImplementation(async (cmd: string) => {
      if (cmd === 'photo_get_status') return { filterMode: 'all', cachedBytes: 777, marker: 'light-recovered46' };
      if (cmd === 'monitors_list') return [{ monitorId: 'M-new46', userPaused: false }];
      if (cmd === 'library_list_wallpapers') return [item('workshop:new46')];
      if (cmd === 'settings_get') return { fpsCap: 60 };
      return null;
    });
    await useAppStore.getState().refreshAll({ light: true });
    const recovered = useAppStore.getState();
    expect(recovered.loadFailed).toBe(false);
    expect(recovered.loaded).toBe(true);
    expect(recovered.photoStatus).toMatchObject({ cachedBytes: 777 });
    expect(recovered.monitors.map((m) => m.monitorId)).toContain('M-new46');
    expect(recovered.wallpapers.map((w) => w.wallpaperId)).toContain('workshop:new46');
    expect(recovered.settings).toMatchObject({ fpsCap: 60 });
  });

  it('round-46 #94 (round12): light seq DROP — a stale light snapshot cannot land over a newer light load (values stay the newer load’s)', async () => {
    let releaseFirst!: () => void;
    const firstGate = new Promise<void>((resolve) => { releaseFirst = resolve; });
    let photoCalls = 0;
    invokeMock.mockImplementation(async (cmd: string) => {
      if (cmd === 'photo_get_status') {
        photoCalls += 1;
        if (photoCalls === 1) await firstGate;
        return { filterMode: 'all', cachedBytes: photoCalls === 1 ? 11146 : 22246, marker: `photo-${photoCalls}` };
      }
      if (cmd === 'monitors_list') return [{ monitorId: photoCalls <= 1 ? 'M-stale46' : 'M-fresh46', userPaused: false }];
      if (cmd === 'library_list_wallpapers') return [];
      if (cmd === 'settings_get') return { fpsCap: photoCalls <= 1 ? 11 : 22 };
      return null;
    });
    const first = useAppStore.getState().refreshAll({ light: true });
    await vi.waitFor(() => expect(photoCalls).toBe(1));
    // Newer light load lands completely while the first is gated.
    await useAppStore.getState().refreshAll({ light: true });
    expect(useAppStore.getState().photoStatus).toMatchObject({ cachedBytes: 22246 });
    expect(useAppStore.getState().settings).toMatchObject({ fpsCap: 22 });
    // The stale light snapshot resolves now — the light-path seq check
    // must DROP it whole (no slice may regress to the stale values).
    releaseFirst();
    await first;
    expect(useAppStore.getState().photoStatus).toMatchObject({ cachedBytes: 22246 });
    expect(useAppStore.getState().settings).toMatchObject({ fpsCap: 22 });
    expect(useAppStore.getState().monitors.map((m) => m.monitorId)).toEqual(['M-fresh46']);
    expect(photoCalls).toBe(2);
  });

  it('round-45 #94 (round12): truthy migration flag legs — stored 1 and "true" do NOT count as migrated; migration runs and writes boolean true', async () => {
    for (const flagValue of ['1', '"true"']) {
      invokeMock.mockClear();
      localStorage.clear();
      localStorage.setItem('truongpaper.backendListsMigrated', flagValue);
      localStorage.setItem('truongpaper.savedAlbums', JSON.stringify([{ albumSlug: 'transient-album', displayName: 'Transient 45', albumUrl: '', isEnabled: true, addedAt: 1 }]));
      useAppStore.setState({ savedAlbums: [], savedAlbumsLoaded: false, albumsLoadFailed: false });
      invokeMock.mockImplementation(async (cmd: string) => {
        if (cmd === 'photo_list_albums') return [];
        if (cmd === 'photo_add_album') return {};
        return [];
      });
      await useAppStore.getState().refreshAll();
      await vi.waitFor(() => expect(localStorage.getItem('truongpaper.backendListsMigrated')).toBe('true'));
      expect(invokeMock.mock.calls.filter((c) => c[0] === 'photo_add_album').map((c) => (c[1] as { urlOrSlug: string }).urlOrSlug), flagValue)
        .toEqual(['transient-album']);
      expect(localStorage.getItem('truongpaper.savedAlbums'), flagValue).toBeNull();
    }
  });

  it('round-45 #94 (round12): light-load persist/emit + empty-null legs — known-removed repair persists+emits; unknown/null and empty-list landings persist/emit nothing', async () => {
    const { emit } = await import('@tauri-apps/api/event');
    const emitMock = vi.mocked(emit);
    const monitors = [
      { monitorId: 'M-first', name: 'First Monitor', userPaused: false },
      { monitorId: 'M-second', name: 'Second Monitor', userPaused: false },
    ];
    const lightImpl = (monitorsList: unknown) => async (cmd: string) => {
      if (cmd === 'photo_get_status') return { filterMode: 'all', cachedBytes: 1 };
      if (cmd === 'monitors_list') return monitorsList;
      if (cmd === 'library_list_wallpapers') return [];
      if (cmd === 'settings_get') return { fpsCap: 60 };
      return {};
    };
    // Known-but-removed: repair PERSISTS (localStorage) and EMITS.
    invokeMock.mockImplementation(lightImpl(monitors));
    emitMock.mockClear();
    localStorage.setItem('truongpaper.selectedMonitor', JSON.stringify('M-gone'));
    useAppStore.setState({
      selectedMonitorId: 'M-gone',
      monitors: [{ monitorId: 'M-gone', name: 'Gone', userPaused: false }] as never,
    });
    await useAppStore.getState().refreshAll({ light: true });
    expect(useAppStore.getState().selectedMonitorId).toBe('M-first');
    expect(JSON.parse(localStorage.getItem('truongpaper.selectedMonitor')!)).toBe('M-first');
    expect(emitMock.mock.calls.filter(([e]) => e === 'ui://selected-monitor'))
      .toEqual([['ui://selected-monitor', expect.objectContaining({ monitorId: 'M-first', seq: expect.any(Number) })]]);
    // Unknown selection (never known): local repair only — NO persist,
    // NO emit (the backend migrated selection must not be overwritten).
    invokeMock.mockImplementation(lightImpl(monitors));
    emitMock.mockClear();
    localStorage.setItem('truongpaper.selectedMonitor', JSON.stringify('M-gone'));
    useAppStore.setState({ selectedMonitorId: 'M-gone', monitors: [] });
    await useAppStore.getState().refreshAll({ light: true });
    expect(useAppStore.getState().selectedMonitorId).toBe('M-first');
    expect(JSON.parse(localStorage.getItem('truongpaper.selectedMonitor')!)).toBe('M-gone');
    expect(emitMock.mock.calls.filter(([e]) => e === 'ui://selected-monitor')).toEqual([]);
    // Null selection: seeded to first locally, still no persist/emit.
    emitMock.mockClear();
    useAppStore.setState({ selectedMonitorId: null, monitors: [] });
    await useAppStore.getState().refreshAll({ light: true });
    expect(useAppStore.getState().selectedMonitorId).toBe('M-first');
    expect(JSON.parse(localStorage.getItem('truongpaper.selectedMonitor')!)).toBe('M-gone');
    expect(emitMock.mock.calls.filter(([e]) => e === 'ui://selected-monitor')).toEqual([]);
    // Empty-null: an empty monitor list lands selection null (known id
    // removed into nothing) with no persist/emit.
    invokeMock.mockImplementation(lightImpl([]));
    emitMock.mockClear();
    useAppStore.setState({
      selectedMonitorId: 'M-known',
      monitors: [{ monitorId: 'M-known', name: 'Known', userPaused: false }] as never,
    });
    await useAppStore.getState().refreshAll({ light: true });
    expect(useAppStore.getState().monitors).toEqual([]);
    expect(useAppStore.getState().selectedMonitorId).toBeNull();
    expect(useAppStore.getState().loaded).toBe(true);
    expect(JSON.parse(localStorage.getItem('truongpaper.selectedMonitor')!)).toBe('M-gone');
    expect(emitMock.mock.calls.filter(([e]) => e === 'ui://selected-monitor')).toEqual([]);
  });
});

describe('VirtualGrid first render', () => {
  it('mounts exactly a first screenful before it is measured', () => {
    const items = Array.from({ length: 300 }, (_, i) => ({ id: `i${i}` }));
    const { container } = render(
      <VirtualGrid items={items} getKey={(i) => i.id} label="Big" renderItem={(i) => <div>{i.id}</div>} />,
    );
    const cells = container.querySelectorAll('[data-grid-index]');
    // Round-35: ABSOLUTE pins (24 cells, indices 0..23), not the imported
    // FIRST_RENDER_CAP constant — a relative assert moves with the
    // constant and cannot catch the cap itself changing.
    expect(cells.length).toBe(24);
    expect(cells[0].getAttribute('data-grid-index')).toBe('0');
    expect(cells[cells.length - 1].getAttribute('data-grid-index')).toBe('23');
    expect(container.textContent).toContain('i0');
    expect(container.textContent).toContain('i23');
    expect(container.textContent).not.toContain('i24');
  });
});

describe('Escape layering', () => {
  const Modal: React.FC<{ onClose: () => void }> = ({ onClose }) => {
    const ref = useRef<HTMLDivElement>(null);
    useModalFocus(true, ref, onClose);
    return <div ref={ref} role="dialog"><button type="button">ok</button></div>;
  };

  it('does not reach the real App inspector when a modal handles Escape', async () => {
    const photo = {
      id: 'p-light', albumSlug: 'cape-horn-11-7', albumUrl: 'https://iantruongphotography.com/album/cape-horn-11-7',
      filePath: '', width: 6000, height: 4000, bytes: 1024, featured: false, isFavorite: false,
      downloadedAt: 0, lastShownAt: null,
    };
    const monitor = {
      monitorId: 'DISPLAY-1', name: 'Monitor 1', width: 3840, height: 2160, scaleFactor: 2, refreshRateHz: 60,
      isPrimary: true, isPortrait: false, userPaused: false,
      activeSource: { kind: 'photo_api' }, activeWallpaperId: null, volume: 1,
    };
    const photoStatus = {
      filterMode: 'all', featuredOnly: false, unusedQueue: [], favoritePhotos: [],
      currentPhotoByMonitor: { 'DISPLAY-1': photo },
      cachedBytes: 1024, maxCacheBytes: 2 * 1024 * 1024, historyCount: 1, blacklistCount: 0,
      isRefilling: false, rateLimitRemaining: 100, offline: false, showingCachedOnly: false,
      downloadsToday: 0, downloadsPerDay: 48, albumTitles: {},
    };
    const settings = {
      rotationIntervalSeconds: 1800, transitionType: 'crossfade', transitionDurationSeconds: 1,
      skipMismatchedOrientation: true, defaultFitMode: 'fill', exhaustionAutoReset: true,
      maxPhotoCacheBytes: 2 * 1024 * 1024, fpsCap: 60, qualityPreset: 'high',
      pauseOnFullscreen: true, pauseOnMaximized: false, batteryPolicy: 'pause_animations',
      launchAtLogin: false, syncLockScreen: false, multiMonitorMode: 'independent',
      nextHotkey: 'CmdOrCtrl+Alt+Right', pauseHotkey: 'CmdOrCtrl+Alt+P', renderGpu: 'auto',
      adjustWindowsColor: true, photoDownloadsPerDay: 48,
      photoShowTime: false, photoShowAlbum: false, photoShowExif: false, photoCaptionByMonitor: {}, photoSchemeColor: '',
    };
    useAppStore.setState({ monitors: [monitor as never], selectedMonitorId: 'DISPLAY-1', photoStatus: photoStatus as never, settings: settings as never });
    invokeMock.mockImplementation(async (cmd: string) => {
      if (cmd === 'photo_get_status') return photoStatus;
      if (cmd === 'monitors_list') return [monitor];
      if (cmd === 'library_list_wallpapers') return [];
      if (cmd === 'settings_get') return settings;
      if (cmd === 'playlist_list' || cmd === 'photo_list_albums') return [];
      if (cmd === 'wallpaper_list_presets') return {};
      if (cmd === 'runtime_get_memory_usage') return { residentBytes: 16 * 1024 * 1024 };
      return null;
    });
    render(<App />);
    // Open the real inspector drawer from the header button.
    await act(async () => { fireEvent.click(await screen.findByRole('button', { name: 'Current wallpaper' })); });
    await waitFor(() => expect(document.querySelector('.inspector-scrim')).not.toBeNull());
    // Open the real Steam sign-in modal over it.
    await act(async () => { useAppStore.setState({ authModalOpen: true }); });
    await screen.findByRole('dialog', { name: 'Sign in to Steam' });
    // Round-31 #33: initial focus lands EXACTLY on the QR tab button (the
    // modal's firstRef target) — a not-body pin alone would pass with
    // focus stranded on the close button or a tabbable heading.
    expect(document.activeElement).not.toBe(document.body);
    expect(document.activeElement).toBe(screen.getByRole('button', { name: 'Steam app (QR)' }));
    fireEvent.keyDown(document.activeElement!, { key: 'Escape' });
    // The modal (capture listener) took the Escape; the drawer's App-level
    // bubble listener must not also fire.
    await waitFor(() => expect(useAppStore.getState().authModalOpen).toBe(false));
    expect(screen.queryByRole('dialog', { name: 'Sign in to Steam' })).toBeNull();
    expect(document.querySelector('.inspector-scrim')).not.toBeNull();
    // Round-44 #94 (round12): HELD-Escape auto-repeat — repeats of the
    // SAME physical press that just closed the modal must not cascade
    // into the App inspector now that it is top again (the drawer
    // handler stands down on event.repeat). Two repeats: still open.
    fireEvent.keyDown(document.body, { key: 'Escape', repeat: true });
    expect(document.querySelector('.inspector-scrim'), 'repeat Escape must not cascade-close the inspector').not.toBeNull();
    fireEvent.keyDown(document.body, { key: 'Escape', repeat: true });
    expect(document.querySelector('.inspector-scrim'), 'second repeat still held').not.toBeNull();
    // A second FRESH Escape, with no modal open, releases the repeat
    // suppression and reaches the App inspector, closing it.
    fireEvent.keyDown(document.body, { key: 'Escape' });
    await waitFor(() => expect(document.querySelector('.inspector-scrim')).toBeNull());
  });

  it('keeps focus when the caller passes a new onClose each render', () => {
    const { getByText, rerender } = render(<Modal onClose={() => {}} />);
    const button = getByText('ok');
    expect(document.activeElement).toBe(button);
    button.blur();
    expect(document.activeElement).toBe(document.body);
    rerender(<Modal onClose={() => {}} />);
    // Round-39 #24: focus STAYS on <body> — the onClose identity change
    // must not re-run the focus-in effect and yank focus back into the
    // container (not merely "not the button": a container-refocus
    // mutant landing on the dialog/button fails the body pin).
    expect(document.activeElement).toBe(document.body);
    expect(document.activeElement).not.toBe(button);
  });
});

describe('round-48 #94 round12 legs (light-load malformed + empty-string id validators)', () => {
  const photoBase = {
    filterMode: 'all', featuredOnly: false, unusedQueue: [], favoritePhotos: [],
    currentPhotoByMonitor: {}, cachedBytes: 1, maxCacheBytes: 10, historyCount: 0,
    blacklistCount: 0, isRefilling: false, rateLimitRemaining: 1, offline: false, showingCachedOnly: false,
  };

  it('loadAll LIGHT malformed photo/settings legs: null/array/string slices soft-fail in place (priors kept, other slices land distinct, loaded settles)', async () => {
    const priorPhoto = { ...photoBase, cachedBytes: 11148 } as never;
    const priorSettings = { fpsCap: 30, transitionType: 'crossfade' } as never;
    const landedWallpapers = [{ wallpaperId: 'w-light48', title: 'Light48', userProperties: {}, adjustments: {} }];
    const landedMonitors = [{ monitorId: 'M-light48', userPaused: false }];
    for (const garbage of [null, [], 'not-a-status']) {
      useAppStore.setState({
        photoStatus: priorPhoto, settings: priorSettings, wallpapers: [], monitors: [], loaded: false, loadFailed: false,
      });
      invokeMock.mockImplementation(async (cmd: string) => {
        if (cmd === 'photo_get_status') return garbage;
        if (cmd === 'settings_get') return { fpsCap: 61, transitionType: 'blur_dissolve' };
        if (cmd === 'library_list_wallpapers') return landedWallpapers;
        if (cmd === 'monitors_list') return landedMonitors;
        return null;
      });
      await expect(useAppStore.getState().refreshAll({ light: true })).resolves.toBeUndefined();
      const s = useAppStore.getState();
      expect(s.loaded, JSON.stringify(garbage)).toBe(true);
      expect(s.photoStatus).toBe(priorPhoto);
      expect(s.settings).toMatchObject({ fpsCap: 61 });
      expect(s.wallpapers.map((w) => w.wallpaperId)).toEqual(['w-light48']);
      expect(s.monitors.map((m) => m.monitorId)).toEqual(['M-light48']);
    }
    for (const garbage of [null, 42]) {
      const landedPhoto = { ...photoBase, cachedBytes: 22248 };
      useAppStore.setState({
        photoStatus: null, settings: priorSettings, wallpapers: [], monitors: [], loaded: false, loadFailed: false,
      });
      invokeMock.mockImplementation(async (cmd: string) => {
        if (cmd === 'photo_get_status') return landedPhoto;
        if (cmd === 'settings_get') return garbage;
        if (cmd === 'library_list_wallpapers') return landedWallpapers;
        if (cmd === 'monitors_list') return landedMonitors;
        return null;
      });
      await expect(useAppStore.getState().refreshAll({ light: true })).resolves.toBeUndefined();
      const s = useAppStore.getState();
      expect(s.loaded).toBe(true);
      expect(s.settings).toBe(priorSettings);
      expect(s.photoStatus).toEqual(landedPhoto);
    }
  });

  it('loadAll LIGHT malformed monitors/library legs: malformed entries (null, numeric id, EMPTY-STRING id) soft-fail only their slice — prior monitors/policy/selection and prior wallpapers survive while photo+settings land', async () => {
    const priorMonitors = [{ monitorId: 'M-prior48', userPaused: false, name: 'Prior48' } as never];
    const priorPolicy = { 'M-prior48': { paused: true } } as never;
    const priorWallpapers = [{ wallpaperId: 'w-prior48', title: 'Prior48', userProperties: {}, adjustments: {} } as never];
    const landedPhoto = { ...photoBase, cachedBytes: 33348 };
    const landedSettings = { fpsCap: 77, transitionType: 'liquid_glass' };
    const runLeg = async (label: string, monitors: unknown, wallpapers: unknown, expectMonitorsKept: boolean, expectWallpapersKept: boolean) => {
      useAppStore.setState({
        monitors: priorMonitors, policyStateByMonitor: priorPolicy, selectedMonitorId: 'M-prior48',
        wallpapers: priorWallpapers, photoStatus: null, settings: null, loaded: false, loadFailed: false,
      });
      invokeMock.mockImplementation(async (cmd: string) => {
        if (cmd === 'photo_get_status') return landedPhoto;
        if (cmd === 'settings_get') return landedSettings;
        if (cmd === 'library_list_wallpapers') return wallpapers;
        if (cmd === 'monitors_list') return monitors;
        return null;
      });
      await expect(useAppStore.getState().refreshAll({ light: true }), label).resolves.toBeUndefined();
      const s = useAppStore.getState();
      expect(s.loaded, label).toBe(true);
      expect(s.photoStatus, label).toEqual(landedPhoto);
      expect(s.settings, label).toMatchObject({ fpsCap: 77 });
      if (expectMonitorsKept) {
        expect(s.monitors, label).toEqual(priorMonitors);
        expect(s.policyStateByMonitor, label).toEqual(priorPolicy);
        expect(s.selectedMonitorId, label).toBe('M-prior48');
      }
      if (expectWallpapersKept) {
        expect(s.wallpapers, label).toEqual(priorWallpapers);
      }
      // Round-49 #94: the GOOD slice must actually LAND (not merely
      // "not kept") — malformed monitors => the good wallpapers land;
      // malformed wallpapers => the good monitors land and the
      // selection repairs to the first landed monitor.
      if (!expectMonitorsKept) {
        expect(s.monitors.map((m) => m.monitorId), label).toEqual(['M-new48']);
        expect(s.selectedMonitorId, label).toBe('M-new48');
      }
      if (!expectWallpapersKept) {
        expect(s.wallpapers.map((w) => [w.wallpaperId, w.title]), label).toEqual([['w-new48', 'New48']]);
      }
    };
    const goodMonitors = [{ monitorId: 'M-new48', userPaused: false }];
    const goodWallpapers = [{ wallpaperId: 'w-new48', title: 'New48', userProperties: {}, adjustments: {} }];
    // Malformed monitors (incl. empty-string id), good wallpapers land.
    await runLeg('monitors [good,null]', [{ monitorId: 'M-new48', userPaused: false }, null], goodWallpapers, true, false);
    await runLeg('monitors numeric id', [{ monitorId: 42, userPaused: false }], goodWallpapers, true, false);
    await runLeg('monitors EMPTY-STRING id', [{ monitorId: '', userPaused: false }], goodWallpapers, true, false);
    // Malformed wallpapers (incl. empty-string id), good monitors land.
    await runLeg('wallpapers numeric title', goodMonitors, [{ wallpaperId: 'w-new48', title: 42 }], false, true);
    await runLeg('wallpapers EMPTY-STRING id', goodMonitors, [{ wallpaperId: '', title: 'Empty48' }], false, true);
    await runLeg('wallpapers [good,null]', goodMonitors, [{ wallpaperId: 'w-new48', title: 'New48' }, null], false, true);
  });

  it('empty-string id validator legs: legacyAlbumsToMigrate drops empty/blank slugs; isCancelledDownload/pruneDownloads/replaceWallpaper empty-string cells', () => {
    const album = (albumSlug: string, displayName = 'A48') => ({ albumSlug, displayName, albumUrl: '', isEnabled: true, addedAt: 0 } as never);
    // Empty and whitespace-only slugs can never migrate (the backend
    // rejects them on every launch — including them would wedge the
    // migrated flag forever, like the non-string displayName guard).
    expect(legacyAlbumsToMigrate([album(''), album('   '), album('good-48')] as never, [])).toEqual([album('good-48')]);
    expect(legacyAlbumsToMigrate([album('')] as never, [album('')])).toEqual([]);
    // Cancel classification: an empty error string is NOT a cancel
    // message (state arm still classifies cancelled state).
    expect(isCancelledDownload({ state: 'error', error: '' })).toBe(false);
    expect(isCancelledDownload({ state: 'error', error: null })).toBe(false);
    expect(isCancelledDownload({ state: 'cancelled', error: '' })).toBe(true);
    // Prune keys purely by state: an empty-string workshop id key is
    // kept while downloading, dropped when completed.
    expect(Object.keys(pruneDownloads({ '': { state: 'downloading' }, done48: { state: 'completed' } }))).toEqual(['']);
    // replaceWallpaper is a strict-equality replacer with no length
    // validation at this layer (upstream list guards reject '' ids):
    // an absent '' id is an identity no-op; a present '' row swaps.
    const current = [item('a', 'Alpha')];
    expect(replaceWallpaper(current, [], '')).toBe(current);
    expect(replaceWallpaper(current, [item('', 'Empty48')], '').map((w) => w.wallpaperId)).toEqual(['a', '']);
  });
});
