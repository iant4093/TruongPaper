// @vitest-environment jsdom
// tests/store.test.ts — Zustand store actions must call the commands with the exact arg keys.
import { readFileSync } from 'node:fs';
import { dirname, join } from 'node:path';
import { fileURLToPath } from 'node:url';
import { beforeEach, describe, expect, it, vi } from 'vitest';

const invokeMock = vi.fn();
const listeners = new Map<string, (e: { payload: unknown }) => void>();
const unlistenSpies: Array<ReturnType<typeof vi.fn>> = [];

vi.mock('@tauri-apps/api/core', () => ({
  invoke: (cmd: string, args?: unknown) => invokeMock(cmd, args),
  convertFileSrc: (p: string) => p,
}));

vi.mock('@tauri-apps/api/event', () => ({
  listen: vi.fn(async (event: string, cb: (e: { payload: unknown }) => void) => {
    listeners.set(event, cb);
    const un = vi.fn();
    unlistenSpies.push(un);
    return un;
  }),
  emit: vi.fn(async () => undefined),
}));

import { listen as listenMockImport } from '@tauri-apps/api/event';
import { compareSavedAlbums, currentWallpaperForMonitor, legacyAlbumsToMigrate, mergeNewWallpapers, upsertWallpaper, useAppStore } from '../src/store/useAppStore';
import { useFeedback } from '../src/store/feedback';
import { IPC_COMMANDS } from '../src/types/ipc';

const status = { filterMode: 'all' as const, featuredOnly: false, unusedQueue: [], favoritePhotos: [], currentPhotoByMonitor: {}, cachedBytes: 0, maxCacheBytes: 1, historyCount: 0, blacklistCount: 0, isRefilling: false, rateLimitRemaining: 100, offline: false, showingCachedOnly: false };
const initial = useAppStore.getState();
const initialFeedback = useFeedback.getState();

const responses: Record<string, unknown> = {
  photo_get_status: status,
  monitors_list: [{ monitorId: 'M1', userPaused: false }],
  library_list_wallpapers: [{ wallpaperId: 'workshop:1', userProperties: {}, adjustments: {} }],
  settings_get: { transitionType: 'crossfade' },
  playlist_list: [],
  photo_add_album: { albumSlug: 'cape-horn-11-7', displayName: 'Cape Horn', albumUrl: '', isEnabled: true, addedAt: 0 },
  steam_inspect_url: { workshopId: '2841928371', title: 'Neon' },
  photo_fetch_public_catalog: [{ slug: 'a' }],
  steam_sync_local_folders: [],
  wallpaper_save_preset: { presetId: 'p1', wallpaperId: 'workshop:1', name: 'Night', properties: { a: 1 }, adjustments: {} },
  playlist_save: { playlistId: 'pl1', name: 'P', mode: 'mixed', intervalSeconds: 60, items: [] },
};
/** Deep snapshot of the shared `responses` table as defined above, so a test
 *  that mutates/adds a canned response cannot leak it into the next test. */
const initialResponses = structuredClone(responses);

beforeEach(() => {
  invokeMock.mockReset();
  invokeMock.mockImplementation(async (cmd: string) => responses[cmd] ?? null);
  listeners.clear();
  unlistenSpies.length = 0;
  localStorage.clear();
  // Restore the canned-response table to its module-level definition:
  // delete keys a prior test added, and undo mutations to shared values.
  for (const key of Object.keys(responses)) {
    if (!(key in initialResponses)) delete responses[key];
  }
  Object.assign(responses, structuredClone(initialResponses));
  useAppStore.setState(initial, true);
  useFeedback.setState(initialFeedback, true);
  // Acknowledged residue that CANNOT be reset from the test side: the store
  // module keeps private closure state with no exported reset seam —
  // `deletedWallpaperTombstones`, per-monitor apply/landed seqs
  // (`applySeqByMonitor`, `monitorsLandedSeqByMonitor`), the landed-epoch
  // counters, `queuedUntrustedApplications`, the in-flight confirm-trust
  // map, and the debounced `wallpaperWrites` WriteQueue (whose pending
  // timers, if a prior test left any, are not reachable from here).
  // Tests that depend on those must use FRESH wallpaper/monitor ids (so a
  // prior test's tombstone/seq can never match) rather than assuming a
  // clean closure — the tombstone-only pins below already do this.
});

const calls = () => invokeMock.mock.calls.map(([cmd, args]) => [cmd, args]);

it('sleep and unlock keep manual pause and overlapping system pause reasons', async () => {
  await useAppStore.getState().initAppListeners();
  listeners.get('playback://pause-changed')!({ payload: { monitorId: 'M1', paused: true } });
  const power = listeners.get('system-power')!;
  power({ payload: { kind: 'pause', reason: 'lock' } });
  power({ payload: { kind: 'pause', reason: 'sleep' } });
  power({ payload: { kind: 'resume', reason: 'sleep' } });
  expect(useAppStore.getState().systemPowerReasons).toEqual(['lock']);
  expect(useAppStore.getState().monitors[0].userPaused).toBe(true);
  power({ payload: { kind: 'resume', reason: 'lock' } });
  expect(useAppStore.getState().systemPowerReasons).toEqual([]);
  expect(useAppStore.getState().monitors[0].userPaused).toBe(true);
});

describe('store → invoke() contract', () => {
  it('refreshAll loads status, monitors, library, settings, playlists and the Steam account', async () => {
    // Seed a stale selection first: with the library below not containing it,
    // refresh must repair it to null (asserting null after refresh from the
    // initial null would pass even if the repair were deleted).
    // Round-32: seed a STALE non-null steamAccount too, with the backend
    // returning a DISTINCT non-null login — asserting the landed value
    // below then proves the steam_account slice really landed (from the
    // initial null, a missing landing would also read null).
    // Round-33: same sentinel treatment for photoStatus — seed a stale
    // status whose identifying fields differ from the backend's landed
    // status in BOTH directions, so a dropped photo_get_status landing
    // (leaving the seed in place) fails the landed asserts below.
    useAppStore.setState({ selectedWallpaperId: 'workshop:does-not-exist', steamAccount: 'stale-account-before-refresh' });
    responses.steam_account = 'refreshed-user';
    const stalePhotoStatus = { ...status, cachedBytes: 999001, historyCount: 888001 };
    const landedPhotoStatus = { ...status, cachedBytes: 424242, historyCount: 777002 };
    responses.photo_get_status = landedPhotoStatus;
    useAppStore.setState({ photoStatus: stalePhotoStatus });
    await useAppStore.getState().refreshAll();
    expect(calls().map((c) => c[0]).sort()).toEqual(
      ['library_list_wallpapers', 'monitors_list', 'photo_get_status', 'photo_list_albums', 'playlist_list', 'settings_get', 'steam_account', 'wallpaper_list_presets'].sort()
    );
    expect(useAppStore.getState().selectedMonitorId).toBe('M1');
    expect(useAppStore.getState().selectedWallpaperId).toBeNull();
    // playlist_list succeeded ([]) in this load: the exact gate views use to
    // normalize a stored playlist filter must be set (a load that leaves it
    // false after a successful read would block that normalization forever).
    expect(useAppStore.getState().playlistsLoaded).toBe(true);
    expect(useAppStore.getState().steamAccount).toBe('refreshed-user'); // seeded stale non-null replaced by the landing
    // photoStatus sentinel landed: the stale seed is gone, replaced by
    // the backend's distinct status (asserted against the landed object,
    // not merely "non-null" — the seed was non-null too).
    expect(useAppStore.getState().photoStatus).toEqual(landedPhotoStatus);
    expect(useAppStore.getState().photoStatus?.cachedBytes).toBe(424242);
    expect(useAppStore.getState().photoStatus?.cachedBytes).not.toBe(stalePhotoStatus.cachedBytes);
    expect(useAppStore.getState().photoStatus?.historyCount).toBe(777002);
    delete responses.steam_account;
  });

  it('refreshAll soft-fails playlist_list: playlistsLoaded stays false and the prior playlists/filter survive', async () => {
    const prior = [{ playlistId: 'keep', name: 'Keep' } as never];
    useAppStore.setState({ playlists: prior, playlistsLoaded: true, selectedPlaylistId: 'keep' });
    invokeMock.mockImplementation(async (cmd: string) => {
      if (cmd === 'playlist_list') throw new Error('playlist backend down');
      return responses[cmd] ?? null;
    });
    // Soft slice: the load as a whole still succeeds and lands loaded=true…
    await useAppStore.getState().refreshAll();
    expect(useAppStore.getState().loaded).toBe(true);
    // …but the playlist gate must read false (never proven loaded this load),
    // and the prior list + its selection must survive instead of being wiped
    // to [] by the failed read.
    expect(useAppStore.getState().playlistsLoaded).toBe(false);
    expect(useAppStore.getState().playlists).toEqual(prior);
    expect(useAppStore.getState().selectedPlaylistId).toBe('keep');
  });

  it('round-37 #1: refreshAll soft-fails photo_list_albums alone — albums flag settles failed, prior albums survive, every other slice lands', async () => {
    const priorAlbums = [{ albumSlug: 'keep-album', displayName: 'Keep Album', albumUrl: '', isEnabled: true, addedAt: 1 } as never];
    const landedPreset = { presetId: 'p-landed-albums-leg', wallpaperId: 'workshop:1', name: 'Landed', properties: {}, adjustments: {} };
    responses.photo_get_status = { ...status, cachedBytes: 31337 };
    responses.settings_get = { transitionType: 'blur_dissolve', fpsCap: 120 };
    responses.photo_list_albums = [{ albumSlug: 'should-not-land', displayName: 'Nope', albumUrl: '', isEnabled: true, addedAt: 2 }];
    responses.wallpaper_list_presets = { 'workshop:1': [landedPreset] };
    responses.steam_account = 'albums-leg-user';
    responses.playlist_list = [{ playlistId: 'pl-landed', name: 'Landed PL', mode: 'mixed', intervalSeconds: 60, items: [] }];
    useAppStore.setState({
      savedAlbums: priorAlbums, savedAlbumsLoaded: false, albumsLoadFailed: false,
      presetsByWallpaper: {}, presetsLoaded: false, presetsLoadFailed: false,
      steamAccount: 'prior-account', playlistsLoaded: false,
    });
    invokeMock.mockImplementation(async (cmd: string) => {
      if (cmd === 'photo_list_albums') throw new Error('albums backend down');
      return responses[cmd] ?? null;
    });
    await expect(useAppStore.getState().refreshAll()).resolves.toBeUndefined();
    const s = useAppStore.getState();
    expect(s.loaded).toBe(true);
    expect(s.loadFailed).toBe(false);
    // Albums slice: settled (loaded) but failed; the prior list is NOT wiped
    // to [] and the failed read's would-be rows never land.
    expect(s.savedAlbumsLoaded).toBe(true);
    expect(s.albumsLoadFailed).toBe(true);
    expect(s.savedAlbums).toEqual(priorAlbums);
    // Every other slice lands its DISTINCT backend value.
    expect(s.presetsLoaded).toBe(true);
    expect(s.presetsLoadFailed).toBe(false);
    expect(s.presetsByWallpaper['workshop:1']).toEqual([landedPreset]);
    expect(s.steamAccount).toBe('albums-leg-user');
    expect(s.settings).toMatchObject({ transitionType: 'blur_dissolve', fpsCap: 120 });
    expect(s.photoStatus?.cachedBytes).toBe(31337);
    expect(s.playlistsLoaded).toBe(true);
    expect(s.playlists.map((p) => p.playlistId)).toEqual(['pl-landed']);
    delete responses.photo_list_albums;
    delete responses.wallpaper_list_presets;
    delete responses.steam_account;
    delete responses.playlist_list;
  });

  it('round-39 #4: successful full load clears seeded-true loadFailed + albumsLoadFailed + presetsLoadFailed (each seeded true, each lands false with its slice)', async () => {
    const landedAlbum = { albumSlug: 'clear-flags-album-39', displayName: 'Clear Flags Album', albumUrl: '', isEnabled: true, addedAt: 39 };
    const landedPreset = { presetId: 'p-clear-flags-39', wallpaperId: 'workshop:1', name: 'ClearFlags39', properties: {}, adjustments: {} };
    responses.photo_get_status = { ...status, cachedBytes: 987001 };
    responses.photo_list_albums = [landedAlbum];
    responses.wallpaper_list_presets = { 'workshop:1': [landedPreset] };
    responses.steam_account = 'clear-flags-user-39';
    responses.playlist_list = [{ playlistId: 'pl-clear-39', name: 'Clear39', mode: 'mixed', intervalSeconds: 60, items: [] }];
    // Seed EVERY failed flag true (the round-37 legs seeded false, so their
    // false-after asserts pass even if the clear were deleted).
    useAppStore.setState({
      loaded: false, loadFailed: true,
      savedAlbums: [], savedAlbumsLoaded: false, albumsLoadFailed: true,
      presetsByWallpaper: {}, presetsLoaded: false, presetsLoadFailed: true,
      steamAccount: 'prior-account-39', playlistsLoaded: false,
    });
    await expect(useAppStore.getState().refreshAll()).resolves.toBeUndefined();
    const s = useAppStore.getState();
    // All three seeded-true flags cleared by the successful reads, and each
    // slice landed its DISTINCT backend value (not the seeded empty state).
    expect(s.loadFailed).toBe(false);
    expect(s.albumsLoadFailed).toBe(false);
    expect(s.presetsLoadFailed).toBe(false);
    expect(s.loaded).toBe(true);
    expect(s.savedAlbumsLoaded).toBe(true);
    expect(s.savedAlbums).toEqual([landedAlbum]);
    expect(s.presetsLoaded).toBe(true);
    expect(s.presetsByWallpaper['workshop:1']).toEqual([landedPreset]);
    expect(s.steamAccount).toBe('clear-flags-user-39');
    expect(s.photoStatus?.cachedBytes).toBe(987001);
    expect(s.playlistsLoaded).toBe(true);
    delete responses.photo_list_albums;
    delete responses.wallpaper_list_presets;
    delete responses.steam_account;
  });

  it('round-37 #1: refreshAll soft-fails wallpaper_list_presets alone — presets flag settles failed, prior presets survive, every other slice lands', async () => {
    const priorPreset = { presetId: 'keep-preset', wallpaperId: 'workshop:1', name: 'Keep', properties: { a: 1 }, adjustments: {} };
    const landedAlbum = { albumSlug: 'landed-album', displayName: 'Landed Album', albumUrl: '', isEnabled: true, addedAt: 3 };
    responses.photo_get_status = { ...status, cachedBytes: 4242 };
    responses.settings_get = { transitionType: 'liquid_glass', fpsCap: 30 };
    responses.photo_list_albums = [landedAlbum];
    responses.wallpaper_list_presets = { 'workshop:1': [{ presetId: 'should-not-land', wallpaperId: 'workshop:1', name: 'Nope', properties: {}, adjustments: {} }] };
    responses.steam_account = 'presets-leg-user';
    useAppStore.setState({
      presetsByWallpaper: { 'workshop:1': [priorPreset as never] }, presetsLoaded: false, presetsLoadFailed: false,
      savedAlbums: [], savedAlbumsLoaded: false, albumsLoadFailed: false,
      steamAccount: 'prior-account', playlistsLoaded: false,
    });
    invokeMock.mockImplementation(async (cmd: string) => {
      if (cmd === 'wallpaper_list_presets') throw new Error('presets backend down');
      return responses[cmd] ?? null;
    });
    await expect(useAppStore.getState().refreshAll()).resolves.toBeUndefined();
    const s = useAppStore.getState();
    expect(s.loaded).toBe(true);
    expect(s.loadFailed).toBe(false);
    expect(s.presetsLoaded).toBe(true); // settled despite the soft failure…
    expect(s.presetsLoadFailed).toBe(true); // …and marked failed
    expect(s.presetsByWallpaper['workshop:1']).toEqual([priorPreset]); // prior survives, stale rows never land
    // Other slices land.
    expect(s.savedAlbumsLoaded).toBe(true);
    expect(s.albumsLoadFailed).toBe(false);
    expect(s.savedAlbums).toEqual([landedAlbum]);
    expect(s.steamAccount).toBe('presets-leg-user');
    expect(s.settings).toMatchObject({ transitionType: 'liquid_glass' });
    expect(s.photoStatus?.cachedBytes).toBe(4242);
    expect(s.playlistsLoaded).toBe(true);
    delete responses.photo_list_albums;
    delete responses.wallpaper_list_presets;
    delete responses.steam_account;
  });

  it('round-37 #1: refreshAll soft-fails steam_account alone — prior account survives (caught undefined), every other slice lands', async () => {
    const landedAlbum = { albumSlug: 'steam-leg-album', displayName: 'Steam Leg Album', albumUrl: '', isEnabled: false, addedAt: 4 };
    const landedPreset = { presetId: 'p-landed-steam-leg', wallpaperId: 'workshop:1', name: 'Landed', properties: {}, adjustments: {} };
    responses.photo_get_status = { ...status, cachedBytes: 5151 };
    responses.settings_get = { transitionType: 'crossfade', fpsCap: 60 };
    responses.photo_list_albums = [landedAlbum];
    responses.wallpaper_list_presets = { 'workshop:1': [landedPreset] };
    responses.steam_account = 'should-not-land-user';
    useAppStore.setState({
      steamAccount: 'prior-account',
      savedAlbums: [], savedAlbumsLoaded: false, albumsLoadFailed: false,
      presetsByWallpaper: {}, presetsLoaded: false, presetsLoadFailed: false,
      playlistsLoaded: false,
    });
    invokeMock.mockImplementation(async (cmd: string) => {
      if (cmd === 'steam_account') throw new Error('steam account backend down');
      return responses[cmd] ?? null;
    });
    await expect(useAppStore.getState().refreshAll()).resolves.toBeUndefined();
    const s = useAppStore.getState();
    expect(s.loaded).toBe(true);
    expect(s.loadFailed).toBe(false);
    // steam_account has no loaded/failed flag pair: the caught-undefined
    // must leave the PRIOR account standing (never null-wiped, never the
    // failed read's value).
    expect(s.steamAccount).toBe('prior-account');
    // Other slices land their distinct values + flags.
    expect(s.savedAlbumsLoaded).toBe(true);
    expect(s.albumsLoadFailed).toBe(false);
    expect(s.savedAlbums).toEqual([landedAlbum]);
    expect(s.presetsLoaded).toBe(true);
    expect(s.presetsLoadFailed).toBe(false);
    expect(s.presetsByWallpaper['workshop:1']).toEqual([landedPreset]);
    expect(s.settings).toMatchObject({ fpsCap: 60 });
    expect(s.photoStatus?.cachedBytes).toBe(5151);
    expect(s.playlistsLoaded).toBe(true);
    delete responses.photo_list_albums;
    delete responses.wallpaper_list_presets;
    delete responses.steam_account;
  });

  it.each([
    ['rotateNextPhoto', ['M1'], 'photo_rotate_next', { monitorId: 'M1' }],
    ['triggerPhotoRefill', [], 'photo_trigger_refill', undefined],
    ['fetchPublicCatalog', [], 'photo_fetch_public_catalog', undefined],
    ['addAlbum', ['cape-horn-11-7', 'Cape Horn'], 'photo_add_album', { urlOrSlug: 'cape-horn-11-7', displayName: 'Cape Horn' }],
    ['toggleAlbum', ['cape-horn-11-7', false], 'photo_toggle_album', { albumSlug: 'cape-horn-11-7', enabled: false }],
    ['removeAlbum', ['cape-horn-11-7'], 'photo_remove_album', { albumSlug: 'cape-horn-11-7' }],
    ['setPhotoFilter', ['albums', true], 'photo_set_filter', { mode: 'albums', featuredOnly: true }],
    ['setPhotoFavorite', ['p1', true], 'photo_set_favorite', { photoId: 'p1', favorite: true }],
    ['applyFavoritePhoto', ['M1', 'p1'], 'photo_apply_favorite', { monitorId: 'M1', photoId: 'p1' }],
    ['blacklistAndSkipPhoto', ['p1'], 'photo_blacklist_and_skip', { photoId: 'p1' }],
    ['setCacheLimit', [500], 'photo_set_cache_limit', { maxBytes: 500 }],
    ['clearPhotoCache', [], 'photo_clear_cache', undefined],
    ['resetPhotoHistory', ['a'], 'photo_reset_history', { albumSlug: 'a' }],
    ['inspectWorkshopUrl', ['2841928371'], 'steam_inspect_url', { urlOrId: '2841928371' }],
    ['downloadWorkshopItem', ['2841928371'], 'steam_download_workshop_item', { urlOrId: '2841928371' }],
    ['syncLocalSteamFolders', [], 'steam_sync_local_folders', undefined],
    ['deleteWallpaper', ['workshop:1'], 'library_delete_wallpaper', { wallpaperId: 'workshop:1' }],
    ['startSteamQrLogin', [], 'steam_login_qr', undefined],
    ['submitSteamCredentials', ['ian', 'pw'], 'steam_login_credentials', { username: 'ian', password: 'pw' }],
    ['submitSteam2FaCode', ['ABCDE'], 'steam_submit_2fa_code', { code: 'ABCDE' }],
    ['steamLogout', [], 'steam_logout', undefined],
    ['applyMonitorSource', ['M1', { kind: 'photo_api' }], 'monitor_apply_wallpaper', { monitorId: 'M1', source: { kind: 'photo_api' } }],
    ['updateWallpaperProperty', ['workshop:1', 'rain', 2], 'monitor_update_property', { wallpaperId: 'workshop:1', propKey: 'rain', propValue: 2 }],
    ['updateWallpaperAdjustments', ['workshop:1', { volume: 1 }], 'monitor_update_adjustments', { wallpaperId: 'workshop:1', adjustments: { volume: 1 } }],
    ['savePreset', ['workshop:1', 'Night'], 'wallpaper_save_preset', { wallpaperId: 'workshop:1', presetName: 'Night' }],
    ['applyPreset', ['workshop:1', 'p1'], 'wallpaper_apply_preset', { wallpaperId: 'workshop:1', presetId: 'p1' }],
    ['setPlaybackPaused', [true, 'M1'], 'playback_set_paused', { monitorId: 'M1', paused: true }],
    ['savePlaylist', [responses.playlist_save], 'playlist_save', { playlist: responses.playlist_save }],
    ['updateSettings', [{ fpsCap: 30 }], 'settings_update', { settings: { fpsCap: 30 } }],
  ] as const)('%s → %s', async (action, args, cmd, expectedArgs) => {
    const fn = useAppStore.getState()[action] as (...a: unknown[]) => Promise<unknown>;
    await fn(...args);
    expect(IPC_COMMANDS).toContain(cmd);
    expect(invokeMock.mock.calls[0]).toEqual([cmd, expectedArgs]);
  });

  it('playbackNext on a photo_api display routes to rotateNextPhoto (photo_rotate_next + status refresh), not playback_next', async () => {
    useAppStore.setState({ monitors: [{ monitorId: 'M1', userPaused: false, activeSource: { kind: 'photo_api' } } as never] });
    await useAppStore.getState().playbackNext('M1');
    expect(calls()).toEqual([
      ['photo_rotate_next', { monitorId: 'M1' }],
      ['photo_get_status', undefined],
    ]);
  });

  it('playbackNext on a non-photo display routes to playback_next, never photo_rotate_next', async () => {
    useAppStore.setState({ monitors: [{ monitorId: 'M1', userPaused: false, activeSource: { kind: 'workshop', wallpaperId: 'workshop:1' } } as never] });
    await useAppStore.getState().playbackNext('M1');
    expect(calls()).toEqual([['playback_next', { monitorId: 'M1' }]]);
    // An unknown monitor has no photo_api source either: same playback_next route.
    invokeMock.mockClear();
    await useAppStore.getState().playbackNext('M-unknown');
    expect(calls()).toEqual([['playback_next', { monitorId: 'M-unknown' }]]);
  });

  it('applyMonitorSource parks an untrusted Application by fingerprint, and confirmApplicationTrust replays the apply', async () => {
    const appId = 'workshop:1100550912';
    useAppStore.setState({
      monitors: [{ monitorId: 'M1', userPaused: false, activeSource: { kind: 'photo_api' } } as never],
      wallpapers: [{ wallpaperId: appId, title: 'Desktop Aquarium (EXE)', type: 'application', userProperties: {}, adjustments: {} } as never],
    });
    let trusted = false;
    invokeMock.mockImplementation(async (cmd: string) => {
      if (cmd === 'application_is_trusted') return trusted;
      if (cmd === 'application_fingerprint') return 'fp-reviewed-bytes';
      if (cmd === 'application_set_trusted') { trusted = true; return null; }
      if (cmd === 'monitors_list') return [{ monitorId: 'M1', userPaused: false, activeSource: { kind: 'workshop', wallpaperId: appId }, activeWallpaperId: appId }];
      return responses[cmd] ?? null;
    });
    // Untrusted: the apply parks (CancelledError, no backend apply issued).
    await expect(useAppStore.getState().applyMonitorSource('M1', { kind: 'workshop', wallpaperId: appId }))
      .rejects.toMatchObject({ name: 'CancelledError' });
    expect(calls()).toEqual([
      ['application_is_trusted', { wallpaperId: appId }],
      ['application_fingerprint', { wallpaperId: appId }],
    ]);
    expect(useAppStore.getState().pendingUntrustedApplication).toMatchObject({
      wallpaperId: appId,
      monitorId: 'M1',
      source: { kind: 'workshop', wallpaperId: appId },
      fingerprint: 'fp-reviewed-bytes',
      expectedFingerprint: 'fp-reviewed-bytes',
    });
    // Confirm: trust is recorded bound to the parked fingerprint, then the
    // exact parked apply replays (re-checking trust, now granted).
    invokeMock.mockClear();
    await useAppStore.getState().confirmApplicationTrust(appId);
    expect(calls()).toContainEqual(['application_set_trusted', { wallpaperId: appId, expectedFingerprint: 'fp-reviewed-bytes' }]);
    expect(calls()).toContainEqual(['monitor_apply_wallpaper', { monitorId: 'M1', source: { kind: 'workshop', wallpaperId: appId } }]);
    expect(useAppStore.getState().pendingUntrustedApplication).toBeNull();
    expect(useAppStore.getState().monitors[0].activeSource).toEqual({ kind: 'workshop', wallpaperId: appId });
  });

  it('trust occupant is EVICTED when a landing removes its monitor (empty queue: the dead prompt must not persist)', async () => {
    const appId = 'workshop:trust-gone-monitor-92h';
    const goneMonitor = 'M-gone-92h';
    useAppStore.setState({
      monitors: [{ monitorId: goneMonitor, userPaused: false, activeSource: { kind: 'photo_api' } } as never],
      wallpapers: [{ wallpaperId: appId, title: 'Gone Monitor App', type: 'application', userProperties: {}, adjustments: {} } as never],
    });
    invokeMock.mockImplementation(async (cmd: string) => {
      if (cmd === 'application_is_trusted') return false;
      if (cmd === 'application_fingerprint') return 'fp-gone-monitor-92h';
      if (cmd === 'monitors_list') return [{ monitorId: 'M1', userPaused: false }]; // the parked display is GONE
      return responses[cmd] ?? null;
    });
    await expect(useAppStore.getState().applyMonitorSource(goneMonitor, { kind: 'workshop', wallpaperId: appId }))
      .rejects.toMatchObject({ name: 'CancelledError' });
    expect(useAppStore.getState().pendingUntrustedApplication).toMatchObject({
      wallpaperId: appId, monitorId: goneMonitor, fingerprint: 'fp-gone-monitor-92h',
    });
    // A full landing whose monitor list no longer contains the parked
    // display: promoteQueuedUntrustedApplication runs after the landing set
    // and must evict the occupant even with NOTHING queued behind it — the
    // loop-only eviction it replaces would leave this dead prompt forever.
    await useAppStore.getState().refreshAll();
    expect(useAppStore.getState().monitors.map((m) => m.monitorId)).toEqual(['M1']);
    expect(useAppStore.getState().pendingUntrustedApplication).toBeNull();
  });

  it('trust queue PROMOTION: a second park queued behind the occupant surfaces when the occupant settles (seq/tombstone rechecks pass)', async () => {
    // Fresh ids (closure seq/tombstone residue cannot be reset test-side).
    const appA = 'workshop:trust-queue-promote-92j-a';
    const appB = 'workshop:trust-queue-promote-92j-b';
    const monA = 'MQ1-92j';
    const monB = 'MQ2-92j';
    useAppStore.setState({
      monitors: [
        { monitorId: monA, userPaused: false, activeSource: { kind: 'photo_api' } } as never,
        { monitorId: monB, userPaused: false, activeSource: { kind: 'photo_api' } } as never,
      ],
      wallpapers: [
        { wallpaperId: appA, title: 'Queue App A', type: 'application', userProperties: {}, adjustments: {} } as never,
        { wallpaperId: appB, title: 'Queue App B', type: 'application', userProperties: {}, adjustments: {} } as never,
      ],
    });
    const trusted = new Set<string>();
    invokeMock.mockImplementation(async (cmd: string, args?: never) => {
      const a = (args ?? {}) as { wallpaperId?: string };
      if (cmd === 'application_is_trusted') return trusted.has(a.wallpaperId ?? '');
      if (cmd === 'application_fingerprint') return a.wallpaperId === appA ? 'fp-queue-a-92j' : 'fp-queue-b-92j';
      if (cmd === 'application_set_trusted') { trusted.add(a.wallpaperId ?? ''); return null; }
      if (cmd === 'monitors_list') return [
        { monitorId: monA, userPaused: false, activeSource: { kind: 'workshop', wallpaperId: appA }, activeWallpaperId: appA },
        { monitorId: monB, userPaused: false, activeSource: { kind: 'workshop', wallpaperId: appB }, activeWallpaperId: appB },
      ];
      return responses[cmd] ?? null;
    });
    // Park A on monA (occupant), then park B on monB: B must QUEUE behind
    // A (different monitor) — the visible slot stays A, B is not shown.
    await expect(useAppStore.getState().applyMonitorSource(monA, { kind: 'workshop', wallpaperId: appA }))
      .rejects.toMatchObject({ name: 'CancelledError' });
    expect(useAppStore.getState().pendingUntrustedApplication).toMatchObject({ wallpaperId: appA, monitorId: monA });
    await expect(useAppStore.getState().applyMonitorSource(monB, { kind: 'workshop', wallpaperId: appB }))
      .rejects.toMatchObject({ name: 'CancelledError' });
    expect(useAppStore.getState().pendingUntrustedApplication).toMatchObject({ wallpaperId: appA, monitorId: monA });
    // The occupant settles via a successful confirm (trust recorded bound
    // to A's fp, parked apply replayed): freeing the slot must PROMOTE
    // the queued head B — its applySeq is still monB's latest and it is
    // not tombstoned, so the promotion rechecks pass and B surfaces.
    await useAppStore.getState().confirmApplicationTrust(appA);
    expect(useAppStore.getState().pendingUntrustedApplication).toMatchObject({
      wallpaperId: appB,
      monitorId: monB,
      fingerprint: 'fp-queue-b-92j',
      expectedFingerprint: 'fp-queue-b-92j',
    });
    // Exact source (not a subset) and exact applySeq: monB is a fresh
    // monitor id, so B's park is that monitor's FIRST apply — seq 1. A
    // type-only check would pass a wrong-monitor/wrong-seq promotion.
    expect(useAppStore.getState().pendingUntrustedApplication?.source).toEqual({ kind: 'workshop', wallpaperId: appB });
    expect(useAppStore.getState().pendingUntrustedApplication?.applySeq).toBe(1);
  });

  it('round-37 #3: trust promotion SKIPS a seq-stale queued head and promotes the valid prompt behind it (superseded during the queue wait)', async () => {
    const appA = 'workshop:trust-skip-seq37-a';
    const appB = 'workshop:trust-skip-seq37-b';
    const appC = 'workshop:trust-skip-seq37-c';
    const monA = 'MSQ1-37';
    const monB = 'MSQ2-37';
    const monC = 'MSQ3-37';
    useAppStore.setState({
      monitors: [
        { monitorId: monA, userPaused: false, activeSource: { kind: 'photo_api' } } as never,
        { monitorId: monB, userPaused: false, activeSource: { kind: 'photo_api' } } as never,
        { monitorId: monC, userPaused: false, activeSource: { kind: 'photo_api' } } as never,
      ],
      wallpapers: [
        { wallpaperId: appA, title: 'SkipSeq App A', type: 'application', userProperties: {}, adjustments: {} } as never,
        { wallpaperId: appB, title: 'SkipSeq App B', type: 'application', userProperties: {}, adjustments: {} } as never,
        { wallpaperId: appC, title: 'SkipSeq App C', type: 'application', userProperties: {}, adjustments: {} } as never,
      ],
    });
    invokeMock.mockImplementation(async (cmd: string, args?: never) => {
      const a = (args ?? {}) as { wallpaperId?: string };
      if (cmd === 'application_is_trusted') return false;
      if (cmd === 'application_fingerprint') return `fp-${a.wallpaperId}`;
      if (cmd === 'monitors_list') return [
        { monitorId: monA, userPaused: false, activeSource: { kind: 'photo_api' } },
        { monitorId: monB, userPaused: false, activeSource: { kind: 'photo_api' } },
        { monitorId: monC, userPaused: false, activeSource: { kind: 'photo_api' } },
      ];
      return responses[cmd] ?? null;
    });
    // A occupies; B queues head; C queues behind B.
    await expect(useAppStore.getState().applyMonitorSource(monA, { kind: 'workshop', wallpaperId: appA }))
      .rejects.toMatchObject({ name: 'CancelledError' });
    await expect(useAppStore.getState().applyMonitorSource(monB, { kind: 'workshop', wallpaperId: appB }))
      .rejects.toMatchObject({ name: 'CancelledError' });
    await expect(useAppStore.getState().applyMonitorSource(monC, { kind: 'workshop', wallpaperId: appC }))
      .rejects.toMatchObject({ name: 'CancelledError' });
    expect(useAppStore.getState().pendingUntrustedApplication).toMatchObject({ wallpaperId: appA, monitorId: monA });
    // Supersede monB with a NEWER apply (photo_api lands): B's queued seq is
    // now stale for its monitor. The occupant A still owns the slot (its
    // monitor/seq are untouched) — B must NOT surface at this landing either.
    await useAppStore.getState().applyMonitorSource(monB, { kind: 'photo_api' });
    expect(useAppStore.getState().pendingUntrustedApplication).toMatchObject({ wallpaperId: appA, monitorId: monA });
    // Freeing the slot must SKIP the seq-stale head B and promote C (the
    // valid prompt behind it) — a promotion that blindly takes the head
    // would surface the dead B prompt here.
    useAppStore.getState().dismissUntrustedApplication();
    expect(useAppStore.getState().pendingUntrustedApplication).toMatchObject({
      wallpaperId: appC,
      monitorId: monC,
      fingerprint: `fp-${appC}`,
      expectedFingerprint: `fp-${appC}`,
    });
    expect(useAppStore.getState().pendingUntrustedApplication?.source).toEqual({ kind: 'workshop', wallpaperId: appC });
    expect(useAppStore.getState().pendingUntrustedApplication?.applySeq).toBe(1); // monC's first apply
    expect(useAppStore.getState().pendingUntrustedApplication?.wallpaperId).not.toBe(appB);
    // Round-38 #6: settling the promoted C clears the slot — the seq-stale
    // B, skipped at promotion, must never resurface behind it.
    useAppStore.getState().dismissUntrustedApplication();
    expect(useAppStore.getState().pendingUntrustedApplication).toBeNull();
  });

  it('round-37 #3: tombstoned OCCUPANT does not block promotion — deleting the occupant wallpaper promotes the valid queued prompt behind it', async () => {
    const appA = 'workshop:trust-skip-tomb37-a';
    const appB = 'workshop:trust-skip-tomb37-b';
    const monA = 'MTB1-37';
    const monB = 'MTB2-37';
    useAppStore.setState({
      monitors: [
        { monitorId: monA, userPaused: false, activeSource: { kind: 'photo_api' } } as never,
        { monitorId: monB, userPaused: false, activeSource: { kind: 'photo_api' } } as never,
      ],
      wallpapers: [
        { wallpaperId: appA, title: 'Tomb App A', type: 'application', userProperties: {}, adjustments: {} } as never,
        { wallpaperId: appB, title: 'Tomb App B', type: 'application', userProperties: {}, adjustments: {} } as never,
      ],
    });
    invokeMock.mockImplementation(async (cmd: string, args?: never) => {
      const a = (args ?? {}) as { wallpaperId?: string };
      if (cmd === 'application_is_trusted') return false;
      if (cmd === 'application_fingerprint') return `fp-${a.wallpaperId}`;
      return responses[cmd] ?? null;
    });
    await expect(useAppStore.getState().applyMonitorSource(monA, { kind: 'workshop', wallpaperId: appA }))
      .rejects.toMatchObject({ name: 'CancelledError' });
    await expect(useAppStore.getState().applyMonitorSource(monB, { kind: 'workshop', wallpaperId: appB }))
      .rejects.toMatchObject({ name: 'CancelledError' });
    expect(useAppStore.getState().pendingUntrustedApplication).toMatchObject({ wallpaperId: appA, monitorId: monA });
    // Deleting the OCCUPANT's wallpaper tombstones it: the dead occupant must
    // be evicted and the valid queued B promoted (not stranded behind null,
    // and never resurfaced as A).
    await useAppStore.getState().deleteWallpaper(appA);
    expect(useAppStore.getState().wallpapers.map((w) => w.wallpaperId)).not.toContain(appA);
    expect(useAppStore.getState().pendingUntrustedApplication).toMatchObject({
      wallpaperId: appB,
      monitorId: monB,
      fingerprint: `fp-${appB}`,
      expectedFingerprint: `fp-${appB}`,
    });
    expect(useAppStore.getState().pendingUntrustedApplication?.source).toEqual({ kind: 'workshop', wallpaperId: appB });
    expect(useAppStore.getState().pendingUntrustedApplication?.applySeq).toBe(1);
    // Settling B clears the slot — the tombstoned A never resurfaces.
    useAppStore.getState().dismissUntrustedApplication();
    expect(useAppStore.getState().pendingUntrustedApplication).toBeNull();
  });

  it('round-38 #3: canonical Application classifier — type " Application " (Rust-trim + ASCII-fold) parks for trust, never skips to a blind apply', async () => {
    const appId = 'workshop:trust-canonical-type38';
    const mon = 'MCT1-38';
    useAppStore.setState({
      monitors: [{ monitorId: mon, userPaused: false, activeSource: { kind: 'photo_api' } } as never],
      // The backend accepts this spelling as an Application; an exact
      // `type === 'application'` gate would skip the trust park entirely
      // and fall through to monitor_apply_wallpaper, which the backend
      // then refuses at spawn with no prompt.
      wallpapers: [{ wallpaperId: appId, title: 'Canonical Type App', type: ' Application ', userProperties: {}, adjustments: {} } as never],
    });
    invokeMock.mockImplementation(async (cmd: string, args?: never) => {
      const a = (args ?? {}) as { wallpaperId?: string };
      if (cmd === 'application_is_trusted') return false;
      if (cmd === 'application_fingerprint') return `fp-${a.wallpaperId}`;
      return responses[cmd] ?? null;
    });
    await expect(useAppStore.getState().applyMonitorSource(mon, { kind: 'workshop', wallpaperId: appId }))
      .rejects.toMatchObject({ name: 'CancelledError' });
    expect(useAppStore.getState().pendingUntrustedApplication).toMatchObject({
      wallpaperId: appId,
      monitorId: mon,
      fingerprint: `fp-${appId}`,
      expectedFingerprint: `fp-${appId}`,
    });
    expect(useAppStore.getState().pendingUntrustedApplication?.source).toEqual({ kind: 'workshop', wallpaperId: appId });
    // No blind backend apply for the canonical-Application spelling.
    expect(calls().filter(([cmd]) => cmd === 'monitor_apply_wallpaper')).toEqual([]);
    // The park is the LOCAL-known shape (no list fetch/probe was needed).
    expect(calls()).toEqual([
      ['application_is_trusted', { wallpaperId: appId }],
      ['application_fingerprint', { wallpaperId: appId }],
    ]);
    useAppStore.getState().dismissUntrustedApplication();
    expect(useAppStore.getState().pendingUntrustedApplication).toBeNull();
  });

  it('round-39 #5: canonical classifier U+0085 (NEL) padded Application parks for trust (Rust trim removes NEL; JS trim would miss it and blind-apply)', async () => {
    const appId = 'workshop:trust-nel-39';
    const mon = 'M-NEL-39';
    useAppStore.setState({
      monitors: [{ monitorId: mon, userPaused: false, activeSource: { kind: 'photo_api' } } as never],
      wallpapers: [{ wallpaperId: appId, title: 'NEL Type App', type: '\u0085APPLICATION\u0085', userProperties: {}, adjustments: {} } as never],
    });
    invokeMock.mockImplementation(async (cmd: string, args?: never) => {
      const a = (args ?? {}) as { wallpaperId?: string };
      if (cmd === 'application_is_trusted') return false;
      if (cmd === 'application_fingerprint') return `fp-${a.wallpaperId}`;
      return responses[cmd] ?? null;
    });
    await expect(useAppStore.getState().applyMonitorSource(mon, { kind: 'workshop', wallpaperId: appId }))
      .rejects.toMatchObject({ name: 'CancelledError' });
    expect(useAppStore.getState().pendingUntrustedApplication).toMatchObject({
      wallpaperId: appId,
      monitorId: mon,
      fingerprint: `fp-${appId}`,
      expectedFingerprint: `fp-${appId}`,
    });
    expect(calls()).toEqual([
      ['application_is_trusted', { wallpaperId: appId }],
      ['application_fingerprint', { wallpaperId: appId }],
    ]);
    useAppStore.getState().dismissUntrustedApplication();
    expect(useAppStore.getState().pendingUntrustedApplication).toBeNull();
  });

  it('round-39 #5: canonical classifier U+FEFF padded application does NOT park (Rust trim keeps FEFF; JS trim would wrongly park) — direct apply, zero trust/probe invokes', async () => {
    const appId = 'workshop:trust-feff-39';
    const mon = 'M-FEFF-39';
    useAppStore.setState({
      monitors: [{ monitorId: mon, userPaused: false, activeSource: { kind: 'photo_api' } } as never],
      wallpapers: [{ wallpaperId: appId, title: 'FEFF Type App', type: '\uFEFFapplication\uFEFF', userProperties: {}, adjustments: {} } as never],
    });
    invokeMock.mockImplementation(async (cmd: string) => {
      if (cmd === 'monitors_list') return [{ monitorId: mon, userPaused: false, activeSource: { kind: 'workshop', wallpaperId: appId }, activeWallpaperId: appId }];
      return responses[cmd] ?? null;
    });
    await expect(useAppStore.getState().applyMonitorSource(mon, { kind: 'workshop', wallpaperId: appId })).resolves.toBeUndefined();
    expect(useAppStore.getState().pendingUntrustedApplication).toBeNull();
    // Direct backend apply + the post-apply monitor list refresh — and NOT
    // ONE trust/probe/library invoke (a JS-trim classifier would park here).
    expect(calls()).toEqual([
      ['monitor_apply_wallpaper', { monitorId: mon, source: { kind: 'workshop', wallpaperId: appId } }],
      ['monitors_list', undefined],
    ]);
  });

  it('round-39 #6: KNOWN non-Application (local type "video") applies directly — zero trust checks, zero fingerprint probes, zero library fetches', async () => {
    const videoId = 'workshop:known-video-39';
    const mon = 'M-VIDEO-39';
    useAppStore.setState({
      monitors: [{ monitorId: mon, userPaused: false, activeSource: { kind: 'photo_api' } } as never],
      wallpapers: [{ wallpaperId: videoId, title: 'Known Video', type: 'video', userProperties: {}, adjustments: {} } as never],
    });
    invokeMock.mockImplementation(async (cmd: string) => {
      if (cmd === 'monitors_list') return [{ monitorId: mon, userPaused: false, activeSource: { kind: 'workshop', wallpaperId: videoId }, activeWallpaperId: videoId }];
      return responses[cmd] ?? null;
    });
    await expect(useAppStore.getState().applyMonitorSource(mon, { kind: 'workshop', wallpaperId: videoId })).resolves.toBeUndefined();
    expect(useAppStore.getState().pendingUntrustedApplication).toBeNull();
    // Exactly the direct apply (+ monitors refresh): the known-local
    // non-Application shape must never enter the trust gate or the
    // unknown-id probe path (no list fetch, no fingerprint, no trust read).
    expect(calls()).toEqual([
      ['monitor_apply_wallpaper', { monitorId: mon, source: { kind: 'workshop', wallpaperId: videoId } }],
      ['monitors_list', undefined],
    ]);
    expect(calls().filter(([cmd]) => cmd === 'application_is_trusted' || cmd === 'application_fingerprint' || cmd === 'library_list_wallpapers')).toEqual([]);
  });

  it('round-39 #5: savePreset seq key is Rust-trimmed — U+0085-padded name SHARES the plain counter (older save superseded), U+FEFF-padded name is DISTINCT (older lands)', async () => {
    // Leg A — NEL-padded vs plain: ONE seq space. The plain save lands
    // first (seq 2); the older NEL save (seq 1, released after) must be
    // supersededByLanded and NOT append. A JS-trim (or verbatim) key would
    // give the NEL save its own counter and it would append here.
    const wpA = 'workshop:preset-nel-39';
    const presetOldA = { presetId: 'p-nel-old-39', wallpaperId: wpA, name: 'Night39', properties: { old: 1 }, adjustments: {} };
    const presetNewA = { presetId: 'p-nel-new-39', wallpaperId: wpA, name: 'Night39', properties: { fresh: 2 }, adjustments: {} };
    let releaseA!: () => void;
    const gateA = new Promise<void>((resolve) => { releaseA = resolve; });
    invokeMock.mockImplementation(async (cmd: string, args?: unknown) => {
      if (cmd === 'wallpaper_save_preset') {
        const presetName = (args as { presetName: string }).presetName;
        if (presetName.includes('\u0085')) { await gateA; return presetOldA; }
        return presetNewA;
      }
      return responses[cmd] ?? null;
    });
    const firstA = useAppStore.getState().savePreset(wpA, '\u0085Night39\u0085');
    await vi.waitFor(() => expect(invokeMock.mock.calls.filter(([cmd]) => cmd === 'wallpaper_save_preset')).toHaveLength(1));
    await useAppStore.getState().savePreset(wpA, 'Night39');
    expect(useAppStore.getState().presetsByWallpaper[wpA]).toEqual([presetNewA]);
    releaseA();
    await expect(firstA).resolves.toEqual(presetOldA); // returns its preset, but must not LAND it
    expect(useAppStore.getState().presetsByWallpaper[wpA]).toEqual([presetNewA]);
    // Leg B — FEFF-padded vs plain: DISTINCT seq spaces (Rust trim keeps
    // FEFF). The plain save lands first; the older FEFF save then LANDS
    // alongside it. A JS-trim key would share the counter and suppress it.
    const wpB = 'workshop:preset-feff-39';
    const presetOldB = { presetId: 'p-feff-old-39', wallpaperId: wpB, name: 'Night39', properties: { old: 1 }, adjustments: {} };
    const presetNewB = { presetId: 'p-feff-new-39', wallpaperId: wpB, name: 'Night39', properties: { fresh: 2 }, adjustments: {} };
    let releaseB!: () => void;
    const gateB = new Promise<void>((resolve) => { releaseB = resolve; });
    invokeMock.mockImplementation(async (cmd: string, args?: unknown) => {
      if (cmd === 'wallpaper_save_preset') {
        const presetName = (args as { presetName: string }).presetName;
        if (presetName.includes('\uFEFF')) { await gateB; return presetOldB; }
        return presetNewB;
      }
      return responses[cmd] ?? null;
    });
    invokeMock.mockClear();
    const firstB = useAppStore.getState().savePreset(wpB, '\uFEFFNight39\uFEFF');
    await vi.waitFor(() => expect(invokeMock.mock.calls.filter(([cmd]) => cmd === 'wallpaper_save_preset')).toHaveLength(1));
    await useAppStore.getState().savePreset(wpB, 'Night39');
    expect(useAppStore.getState().presetsByWallpaper[wpB]).toEqual([presetNewB]);
    releaseB();
    await expect(firstB).resolves.toEqual(presetOldB);
    expect(useAppStore.getState().presetsByWallpaper[wpB]).toEqual([presetNewB, presetOldB]);
  });

  it('round-39 #5: savePlaylist seq key is Rust-trimmed — U+0085-padded id SHARES the plain counter (older superseded), U+FEFF-padded id is DISTINCT (older lands)', async () => {
    // Leg A — NEL-padded id vs plain id: ONE seq space (the backend trims
    // ids, so the padded save's ack carries the plain saved id). The plain
    // save lands first; the older padded save must not upsert over it.
    const savedOldA = { playlistId: 'pl-nel-39', name: 'Nel Old39', mode: 'mixed', intervalSeconds: 60, items: [] };
    const savedNewA = { playlistId: 'pl-nel-39', name: 'Nel New39', mode: 'mixed', intervalSeconds: 60, items: [] };
    let releaseA!: () => void;
    const gateA = new Promise<void>((resolve) => { releaseA = resolve; });
    invokeMock.mockImplementation(async (cmd: string, args?: unknown) => {
      if (cmd === 'playlist_save') {
        const pid = (args as { playlist: { playlistId: string } }).playlist.playlistId;
        if (pid.includes('\u0085')) { await gateA; return savedOldA; }
        return savedNewA;
      }
      return responses[cmd] ?? null;
    });
    useAppStore.setState({ playlists: [] });
    const firstA = useAppStore.getState().savePlaylist({ playlistId: '\u0085pl-nel-39\u0085', name: 'Nel Old39', mode: 'mixed', intervalSeconds: 60, items: [] } as never);
    await vi.waitFor(() => expect(invokeMock.mock.calls.filter(([cmd]) => cmd === 'playlist_save')).toHaveLength(1));
    await useAppStore.getState().savePlaylist({ playlistId: 'pl-nel-39', name: 'Nel New39', mode: 'mixed', intervalSeconds: 60, items: [] } as never);
    expect(useAppStore.getState().playlists).toEqual([savedNewA]);
    releaseA();
    await expect(firstA).resolves.toEqual(savedOldA);
    // Superseded by the landed newer save: the stale padded ack must not
    // overwrite the newer playlist row.
    expect(useAppStore.getState().playlists).toEqual([savedNewA]);
    // Leg B — FEFF-padded id vs plain id: DISTINCT seq spaces (the backend
    // keeps FEFF, so the saved id carries it verbatim). Both saves land.
    const savedOldB = { playlistId: '\uFEFFpl-feff-39\uFEFF', name: 'Feff Old39', mode: 'mixed', intervalSeconds: 60, items: [] };
    const savedNewB = { playlistId: 'pl-feff-39', name: 'Feff New39', mode: 'mixed', intervalSeconds: 60, items: [] };
    let releaseB!: () => void;
    const gateB = new Promise<void>((resolve) => { releaseB = resolve; });
    invokeMock.mockImplementation(async (cmd: string, args?: unknown) => {
      if (cmd === 'playlist_save') {
        const pid = (args as { playlist: { playlistId: string } }).playlist.playlistId;
        if (pid.includes('\uFEFF')) { await gateB; return savedOldB; }
        return savedNewB;
      }
      return responses[cmd] ?? null;
    });
    invokeMock.mockClear();
    useAppStore.setState({ playlists: [] });
    const firstB = useAppStore.getState().savePlaylist({ playlistId: '\uFEFFpl-feff-39\uFEFF', name: 'Feff Old39', mode: 'mixed', intervalSeconds: 60, items: [] } as never);
    await vi.waitFor(() => expect(invokeMock.mock.calls.filter(([cmd]) => cmd === 'playlist_save')).toHaveLength(1));
    await useAppStore.getState().savePlaylist({ playlistId: 'pl-feff-39', name: 'Feff New39', mode: 'mixed', intervalSeconds: 60, items: [] } as never);
    expect(useAppStore.getState().playlists).toEqual([savedNewB]);
    releaseB();
    await expect(firstB).resolves.toEqual(savedOldB);
    const landedIds = useAppStore.getState().playlists.map((p) => p.playlistId).sort();
    expect(useAppStore.getState().playlists).toHaveLength(2);
    expect(landedIds).toEqual(['pl-feff-39', '\uFEFFpl-feff-39\uFEFF'].sort());
  });

  it('round-36 #8: dismissUntrustedApplication PROMOTES the queued prompt (occupant dismissed → queued surfaces; second dismiss clears)', async () => {
    const appA = 'workshop:trust-dismiss36-a';
    const appB = 'workshop:trust-dismiss36-b';
    const monA = 'MD1-36';
    const monB = 'MD2-36';
    useAppStore.setState({
      monitors: [
        { monitorId: monA, userPaused: false, activeSource: { kind: 'photo_api' } } as never,
        { monitorId: monB, userPaused: false, activeSource: { kind: 'photo_api' } } as never,
      ],
      wallpapers: [
        { wallpaperId: appA, title: 'Dismiss36 App A', type: 'application', userProperties: {}, adjustments: {} } as never,
        { wallpaperId: appB, title: 'Dismiss36 App B', type: 'application', userProperties: {}, adjustments: {} } as never,
      ],
    });
    invokeMock.mockImplementation(async (cmd: string, args?: never) => {
      const a = (args ?? {}) as { wallpaperId?: string };
      if (cmd === 'application_is_trusted') return false;
      if (cmd === 'application_fingerprint') return a.wallpaperId === appA ? 'fp-dismiss36-a' : 'fp-dismiss36-b';
      return responses[cmd] ?? null;
    });
    await expect(useAppStore.getState().applyMonitorSource(monA, { kind: 'workshop', wallpaperId: appA }))
      .rejects.toMatchObject({ name: 'CancelledError' });
    await expect(useAppStore.getState().applyMonitorSource(monB, { kind: 'workshop', wallpaperId: appB }))
      .rejects.toMatchObject({ name: 'CancelledError' });
    expect(useAppStore.getState().pendingUntrustedApplication).toMatchObject({ wallpaperId: appA, monitorId: monA });
    // Dismissing the OCCUPANT must promote the queued B (not leave the slot
    // empty with B stranded in the queue): B surfaces with its own shape.
    useAppStore.getState().dismissUntrustedApplication();
    expect(useAppStore.getState().pendingUntrustedApplication).toMatchObject({
      wallpaperId: appB, monitorId: monB, fingerprint: 'fp-dismiss36-b', expectedFingerprint: 'fp-dismiss36-b',
    });
    expect(useAppStore.getState().pendingUntrustedApplication?.source).toEqual({ kind: 'workshop', wallpaperId: appB });
    // Dismissing the promoted prompt with an empty queue clears the slot.
    useAppStore.getState().dismissUntrustedApplication();
    expect(useAppStore.getState().pendingUntrustedApplication).toBeNull();
  });

  it('applyMonitorSource probe-parks a locally-unknown Application (list miss + readable fingerprint); confirm replays the apply', async () => {
    const appId = 'workshop:trust-probe-92a';
    useAppStore.setState({
      monitors: [{ monitorId: 'M1', userPaused: false, activeSource: { kind: 'photo_api' } } as never],
      wallpapers: [], // locally unknown: neither mirror nor backend list carries it
    });
    let trusted = false;
    invokeMock.mockImplementation(async (cmd: string) => {
      if (cmd === 'library_list_wallpapers') return [];
      if (cmd === 'application_fingerprint') return 'fp-probe-bytes-92a';
      if (cmd === 'application_is_trusted') return trusted;
      if (cmd === 'application_set_trusted') { trusted = true; return null; }
      if (cmd === 'monitors_list') return [{ monitorId: 'M1', userPaused: false, activeSource: { kind: 'workshop', wallpaperId: appId }, activeWallpaperId: appId }];
      return responses[cmd] ?? null;
    });
    // Probe-parked: list fetch (miss, not failure) → fingerprint probe →
    // trust check → park with probeParked, NO backend apply issued.
    await expect(useAppStore.getState().applyMonitorSource('M1', { kind: 'workshop', wallpaperId: appId }))
      .rejects.toMatchObject({ name: 'CancelledError' });
    expect(calls()).toEqual([
      ['library_list_wallpapers', undefined],
      ['application_fingerprint', { wallpaperId: appId }],
      ['application_is_trusted', { wallpaperId: appId }],
    ]);
    expect(useAppStore.getState().pendingUntrustedApplication).toMatchObject({
      wallpaperId: appId,
      monitorId: 'M1',
      source: { kind: 'workshop', wallpaperId: appId },
      fingerprint: 'fp-probe-bytes-92a',
      expectedFingerprint: 'fp-probe-bytes-92a',
      probeParked: true,
    });
    // Confirm works for a probe-parked (locally-unknown) prompt too: trust
    // binds to the probed fingerprint and the parked apply replays (its
    // re-probe now reads trusted and falls through to the backend apply).
    invokeMock.mockClear();
    await useAppStore.getState().confirmApplicationTrust(appId);
    expect(calls()).toContainEqual(['application_set_trusted', { wallpaperId: appId, expectedFingerprint: 'fp-probe-bytes-92a' }]);
    expect(calls()).toContainEqual(['monitor_apply_wallpaper', { monitorId: 'M1', source: { kind: 'workshop', wallpaperId: appId } }]);
    expect(useAppStore.getState().pendingUntrustedApplication).toBeNull();
  });

  it('round-34: applyMonitorSource fetched-found branch — the list RETURNS the Application: upsert + trust gate, park is NOT probeParked, no spurious fingerprint', async () => {
    const appId = 'workshop:trust-fetched-34f';
    const mon = 'M-fetched-34f';
    useAppStore.setState({
      monitors: [{ monitorId: mon, userPaused: false, activeSource: { kind: 'photo_api' } } as never],
      wallpapers: [], // local miss: the backend list fetch must find it
    });
    invokeMock.mockImplementation(async (cmd: string) => {
      if (cmd === 'library_list_wallpapers') return [{ wallpaperId: appId, title: 'Fetched App', type: 'application', userProperties: { trust_probe: 'fetched-distinct' }, adjustments: { volume: 0.42 } }];
      if (cmd === 'application_is_trusted') return false;
      if (cmd === 'application_fingerprint') return 'fp-fetched-34f';
      if (cmd === 'monitors_list') return [{ monitorId: mon, userPaused: false, activeSource: { kind: 'workshop', wallpaperId: appId }, activeWallpaperId: appId }];
      return responses[cmd] ?? null;
    });
    await expect(useAppStore.getState().applyMonitorSource(mon, { kind: 'workshop', wallpaperId: appId }))
      .rejects.toMatchObject({ name: 'CancelledError' });
    // Fetched-KNOWN path (contrast the probe-park above): list fetch →
    // trust check → ONE park-capture fingerprint. No probe fingerprint
    // before the trust check, no second fingerprint, no backend apply.
    expect(calls()).toEqual([
      ['library_list_wallpapers', undefined],
      ['application_is_trusted', { wallpaperId: appId }],
      ['application_fingerprint', { wallpaperId: appId }],
    ]);
    // The fetched item upserted into the local mirror as the FULL listed
    // row — distinct title/type/properties/adjustments from the payload
    // (a bare {wallpaperId} stub upsert would pass an id-only assert).
    const landedRow = useAppStore.getState().wallpapers.find((w) => w.wallpaperId === appId)!;
    expect(landedRow).toBeTruthy();
    expect(landedRow.title).toBe('Fetched App');
    expect(landedRow.type).toBe('application');
    expect(landedRow.userProperties).toEqual({ trust_probe: 'fetched-distinct' });
    expect(landedRow.adjustments).toEqual({ volume: 0.42 });
    // …and the park carries the fetched-known shape: NOT probeParked.
    expect(useAppStore.getState().pendingUntrustedApplication).toMatchObject({
      wallpaperId: appId,
      monitorId: mon,
      source: { kind: 'workshop', wallpaperId: appId },
      fingerprint: 'fp-fetched-34f',
      expectedFingerprint: 'fp-fetched-34f',
    });
    expect(useAppStore.getState().pendingUntrustedApplication?.probeParked).toBeUndefined();
    useAppStore.getState().dismissUntrustedApplication();
    expect(useAppStore.getState().pendingUntrustedApplication).toBeNull();
  });

  it('round-34: applyMonitorSource PRE-APPLY rechecks — supersede/delete/unplug during the library/trust awaits never invoke monitor_apply_wallpaper', async () => {
    // Leg 1 — SUPERSEDE (seq) during the gated LIBRARY fetch: the newer
    // photo apply for the same monitor lands; when the stale fetch
    // resolves (fetched + trusted), the pre-apply seq recheck cancels
    // the stale apply before any backend apply for its source.
    const supApp = 'workshop:preapply-supersede-34b';
    const supMon = 'M-preapply-sup-34b';
    useAppStore.setState({
      monitors: [{ monitorId: supMon, userPaused: false, activeSource: { kind: 'photo_api' } } as never],
      wallpapers: [],
    });
    let releaseList!: (listed: unknown) => void;
    const listGate = new Promise<unknown>((resolve) => { releaseList = resolve; });
    let listStarted = false;
    invokeMock.mockImplementation(async (cmd: string) => {
      if (cmd === 'library_list_wallpapers') { listStarted = true; return listGate; }
      if (cmd === 'application_is_trusted') return true;
      if (cmd === 'application_fingerprint') return 'fp-preapply-sup-34b';
      if (cmd === 'monitors_list') return [{ monitorId: supMon, userPaused: false, activeSource: { kind: 'photo_api' }, activeWallpaperId: null }];
      return responses[cmd] ?? null;
    });
    const staleApply = useAppStore.getState().applyMonitorSource(supMon, { kind: 'workshop', wallpaperId: supApp });
    const staleAssert = expect(staleApply).rejects.toMatchObject({ name: 'CancelledError' });
    await vi.waitFor(() => expect(listStarted).toBe(true));
    // The superseding apply for the SAME monitor lands completely.
    await useAppStore.getState().applyMonitorSource(supMon, { kind: 'photo_api' });
    expect(calls().filter(([cmd]) => cmd === 'monitor_apply_wallpaper')).toEqual([
      ['monitor_apply_wallpaper', { monitorId: supMon, source: { kind: 'photo_api' } }],
    ]);
    releaseList([{ wallpaperId: supApp, title: 'Superseded App', type: 'application', userProperties: {}, adjustments: {} }]);
    await staleAssert;
    // Still exactly the superseding apply: the stale one never invoked.
    expect(calls().filter(([cmd]) => cmd === 'monitor_apply_wallpaper')).toEqual([
      ['monitor_apply_wallpaper', { monitorId: supMon, source: { kind: 'photo_api' } }],
    ]);

    // Leg 2 — DELETE (tombstone) during the gated TRUST await: trusted
    // resolves true, but the tombstone recheck cancels before the invoke.
    const delApp = 'workshop:preapply-delete-34b';
    const delMon = 'M-preapply-del-34b';
    useAppStore.setState({
      monitors: [{ monitorId: delMon, userPaused: false, activeSource: { kind: 'photo_api' } } as never],
      wallpapers: [{ wallpaperId: delApp, title: 'Doomed App', type: 'application', userProperties: {}, adjustments: {} } as never],
    });
    invokeMock.mockClear();
    let releaseTrust!: (trusted: boolean) => void;
    const trustGate = new Promise<boolean>((resolve) => { releaseTrust = resolve; });
    let trustStarted = false;
    invokeMock.mockImplementation(async (cmd: string) => {
      if (cmd === 'application_is_trusted') { trustStarted = true; return trustGate; }
      if (cmd === 'application_fingerprint') return 'fp-preapply-del-34b';
      return responses[cmd] ?? null;
    });
    const delApply = useAppStore.getState().applyMonitorSource(delMon, { kind: 'workshop', wallpaperId: delApp });
    const delAssert = expect(delApply).rejects.toMatchObject({ name: 'CancelledError' });
    await vi.waitFor(() => expect(trustStarted).toBe(true));
    await useAppStore.getState().deleteWallpaper(delApp);
    expect(useAppStore.getState().wallpapers.map((w) => w.wallpaperId)).not.toContain(delApp);
    releaseTrust(true);
    await delAssert;
    expect(calls().filter(([cmd]) => cmd === 'monitor_apply_wallpaper')).toEqual([]);

    // Leg 3 — UNPLUG (same monitor gone) during the gated TRUST await:
    // the existence recheck cancels before the invoke.
    const unplugApp = 'workshop:preapply-unplug-34b';
    const unplugMon = 'M-preapply-unplug-34b';
    useAppStore.setState({
      monitors: [{ monitorId: unplugMon, userPaused: false, activeSource: { kind: 'photo_api' } } as never],
      wallpapers: [{ wallpaperId: unplugApp, title: 'Unplugged App', type: 'application', userProperties: {}, adjustments: {} } as never],
    });
    invokeMock.mockClear();
    let releaseTrust3!: (trusted: boolean) => void;
    const trustGate3 = new Promise<boolean>((resolve) => { releaseTrust3 = resolve; });
    let trustStarted3 = false;
    invokeMock.mockImplementation(async (cmd: string) => {
      if (cmd === 'application_is_trusted') { trustStarted3 = true; return trustGate3; }
      if (cmd === 'application_fingerprint') return 'fp-preapply-unplug-34b';
      return responses[cmd] ?? null;
    });
    const unplugApply = useAppStore.getState().applyMonitorSource(unplugMon, { kind: 'workshop', wallpaperId: unplugApp });
    const unplugAssert = expect(unplugApply).rejects.toMatchObject({ name: 'CancelledError' });
    await vi.waitFor(() => expect(trustStarted3).toBe(true));
    useAppStore.setState({ monitors: [] }); // the display unplugs mid-flight
    releaseTrust3(true);
    await unplugAssert;
    expect(calls().filter(([cmd]) => cmd === 'monitor_apply_wallpaper')).toEqual([]);
  });

  it('applyMonitorSource aborts blind when the list fetch FAILED and no fingerprint is readable (no apply, no park, no trust prompt)', async () => {
    const appId = 'workshop:trust-blind-92b';
    useAppStore.setState({
      monitors: [{ monitorId: 'M1', userPaused: false, activeSource: { kind: 'photo_api' } } as never],
      wallpapers: [],
    });
    invokeMock.mockImplementation(async (cmd: string) => {
      if (cmd === 'library_list_wallpapers') throw new Error('list backend down');
      if (cmd === 'application_fingerprint') return null;
      return responses[cmd] ?? null;
    });
    await expect(useAppStore.getState().applyMonitorSource('M1', { kind: 'workshop', wallpaperId: appId }))
      .rejects.toThrow(/Could not read the current executable fingerprint of .*trust-blind-92b/);
    // Only the failed list fetch and the fingerprint probe ran: no trust
    // check, no park, and above all NO blind monitor_apply_wallpaper.
    expect(calls()).toEqual([
      ['library_list_wallpapers', undefined],
      ['application_fingerprint', { wallpaperId: appId }],
    ]);
    expect(useAppStore.getState().pendingUntrustedApplication).toBeNull();
  });

  it('applyMonitorSource aborts before prompting when a KNOWN Application fingerprint is unreadable', async () => {
    const appId = 'workshop:trust-blind-92c';
    useAppStore.setState({
      monitors: [{ monitorId: 'M1', userPaused: false, activeSource: { kind: 'photo_api' } } as never],
      wallpapers: [{ wallpaperId: appId, title: 'Known App', type: 'application', userProperties: {}, adjustments: {} } as never],
    });
    invokeMock.mockImplementation(async (cmd: string) => {
      if (cmd === 'application_is_trusted') return false;
      if (cmd === 'application_fingerprint') throw new Error('exe unreadable');
      return responses[cmd] ?? null;
    });
    await expect(useAppStore.getState().applyMonitorSource('M1', { kind: 'workshop', wallpaperId: appId }))
      .rejects.toThrow(/Could not read the current executable fingerprint of .*Known App.*refusing to ask/);
    expect(calls()).toEqual([
      ['application_is_trusted', { wallpaperId: appId }],
      ['application_fingerprint', { wallpaperId: appId }],
    ]);
    // Never parked a null fingerprint — consent cannot bind to unread bytes.
    expect(useAppStore.getState().pendingUntrustedApplication).toBeNull();
  });

  it('round-38 #1: fingerprint-failure exit PROMOTES the queued prompt — a superseding apply whose fingerprint throws evicts the stale occupant and surfaces the valid queue', async () => {
    const appA = 'workshop:trust-fp-promote38-a';
    const appB = 'workshop:trust-fp-promote38-b';
    const appC = 'workshop:trust-fp-promote38-c';
    const monA = 'MFP1-38';
    const monB = 'MFP2-38';
    useAppStore.setState({
      monitors: [
        { monitorId: monA, userPaused: false, activeSource: { kind: 'photo_api' } } as never,
        { monitorId: monB, userPaused: false, activeSource: { kind: 'photo_api' } } as never,
      ],
      wallpapers: [
        { wallpaperId: appA, title: 'FpPromote App A', type: 'application', userProperties: {}, adjustments: {} } as never,
        { wallpaperId: appB, title: 'FpPromote App B', type: 'application', userProperties: {}, adjustments: {} } as never,
        { wallpaperId: appC, title: 'FpPromote App C', type: 'application', userProperties: {}, adjustments: {} } as never,
      ],
    });
    invokeMock.mockImplementation(async (cmd: string, args?: never) => {
      const a = (args ?? {}) as { wallpaperId?: string };
      if (cmd === 'application_is_trusted') return false;
      if (cmd === 'application_fingerprint') {
        if (a.wallpaperId === appC) throw new Error('exe unreadable');
        return `fp-${a.wallpaperId}`;
      }
      return responses[cmd] ?? null;
    });
    // A occupies monA's slot; B queues behind it on monB.
    await expect(useAppStore.getState().applyMonitorSource(monA, { kind: 'workshop', wallpaperId: appA }))
      .rejects.toMatchObject({ name: 'CancelledError' });
    await expect(useAppStore.getState().applyMonitorSource(monB, { kind: 'workshop', wallpaperId: appB }))
      .rejects.toMatchObject({ name: 'CancelledError' });
    expect(useAppStore.getState().pendingUntrustedApplication).toMatchObject({ wallpaperId: appA, monitorId: monA });
    // A NEWER apply on monA (appC) supersedes the occupant's seq, then its
    // fingerprint read THROWS out of the known-Application path. The throw
    // exit must promote FIRST: the now-stale A is evicted and the valid
    // queued B surfaces — throwing straight out would strand B behind the
    // dead A (and never park C on a null fingerprint).
    await expect(useAppStore.getState().applyMonitorSource(monA, { kind: 'workshop', wallpaperId: appC }))
      .rejects.toThrow(/Could not read the current executable fingerprint of .*FpPromote App C.*refusing to ask/);
    expect(useAppStore.getState().pendingUntrustedApplication).toMatchObject({
      wallpaperId: appB,
      monitorId: monB,
      fingerprint: `fp-${appB}`,
      expectedFingerprint: `fp-${appB}`,
    });
    expect(useAppStore.getState().pendingUntrustedApplication?.source).toEqual({ kind: 'workshop', wallpaperId: appB });
    expect(useAppStore.getState().pendingUntrustedApplication?.wallpaperId).not.toBe(appA);
    expect(useAppStore.getState().pendingUntrustedApplication?.wallpaperId).not.toBe(appC);
    // C never reached a backend apply.
    expect(calls().filter(([cmd]) => cmd === 'monitor_apply_wallpaper')).toEqual([]);
    useAppStore.getState().dismissUntrustedApplication();
    expect(useAppStore.getState().pendingUntrustedApplication).toBeNull();
  });

  it('a CONFIRMED list miss with no fingerprint falls through to the backend apply (only fetch-failure aborts blind)', async () => {
    const appId = 'workshop:trust-fall-92d';
    useAppStore.setState({
      monitors: [{ monitorId: 'M1', userPaused: false, activeSource: { kind: 'photo_api' } } as never],
      wallpapers: [],
    });
    invokeMock.mockImplementation(async (cmd: string) => {
      if (cmd === 'library_list_wallpapers') return [];
      if (cmd === 'application_fingerprint') return null;
      if (cmd === 'monitors_list') return [{ monitorId: 'M1', userPaused: false, activeSource: { kind: 'workshop', wallpaperId: appId }, activeWallpaperId: appId }];
      return responses[cmd] ?? null;
    });
    // Contrast with the fetch-fail abort above: here the backend list
    // CONFIRMED the miss, so no-fingerprint cannot hide an Application —
    // the apply proceeds and the backend surfaces its own error if any.
    await useAppStore.getState().applyMonitorSource('M1', { kind: 'workshop', wallpaperId: appId });
    expect(calls()).toContainEqual(['monitor_apply_wallpaper', { monitorId: 'M1', source: { kind: 'workshop', wallpaperId: appId } }]);
    expect(useAppStore.getState().pendingUntrustedApplication).toBeNull();
  });

  it('confirmApplicationTrust generic failure RESTORES the pending prompt (same fingerprint) for retry', async () => {
    const appId = 'workshop:trust-confirm-generic-92e';
    useAppStore.setState({
      monitors: [{ monitorId: 'M1', userPaused: false, activeSource: { kind: 'photo_api' } } as never],
      pendingUntrustedApplication: {
        wallpaperId: appId, monitorId: 'M1', source: { kind: 'workshop', wallpaperId: appId },
        fingerprint: 'fp-generic-92e', expectedFingerprint: 'fp-generic-92e',
      } as never,
    });
    let failTrust = true;
    invokeMock.mockImplementation(async (cmd: string) => {
      if (cmd === 'application_is_trusted') return !failTrust;
      if (cmd === 'application_set_trusted') {
        if (failTrust) throw new Error('trust backend generic refusal');
        return null;
      }
      return responses[cmd] ?? null;
    });
    await expect(useAppStore.getState().confirmApplicationTrust(appId)).rejects.toThrow('trust backend generic refusal');
    expect(calls()).toContainEqual(['application_set_trusted', { wallpaperId: appId, expectedFingerprint: 'fp-generic-92e' }]);
    // Restored (not cleared, not refreshed): the user can retry the prompt.
    // Round-31 #3: pin the WHOLE parked shape — including the replay
    // `source` — not just an id/fingerprint subset (a restore that dropped
    // or rebuilt the source would pass toMatchObject but retry wrong).
    expect(useAppStore.getState().pendingUntrustedApplication).toMatchObject({
      wallpaperId: appId, monitorId: 'M1', fingerprint: 'fp-generic-92e', expectedFingerprint: 'fp-generic-92e',
    });
    expect(useAppStore.getState().pendingUntrustedApplication?.source).toEqual({ kind: 'workshop', wallpaperId: appId });
    expect(useAppStore.getState().pendingUntrustedApplication?.probeParked).toBeUndefined(); // hand-seeded park, not a probe park
    expect(calls().some(([cmd]) => cmd === 'monitor_apply_wallpaper')).toBe(false);
    // Retry the restored prompt with the backend now accepting: trust is
    // recorded and the parked source replays onto its monitor.
    // Round-33: mockClear between the failure and the retry so the
    // set_trusted assert after the retry pins the RETRY's write — without
    // the clear, the first (failed) attempt's call alone would satisfy it
    // even if the retry never reached the backend.
    invokeMock.mockClear();
    failTrust = false;
    await useAppStore.getState().confirmApplicationTrust(appId);
    expect(calls()).toContainEqual(['application_set_trusted', { wallpaperId: appId, expectedFingerprint: 'fp-generic-92e' }]);
    expect(useAppStore.getState().pendingUntrustedApplication).toBeNull();
    expect(calls()).toContainEqual(['monitor_apply_wallpaper', { monitorId: 'M1', source: { kind: 'workshop', wallpaperId: appId } }]);
  });

  it('round-36 #5: generic-failure restore BEHIND an occupant — occupied slot queues the restored candidate (occupant intact, candidate promoted after)', async () => {
    const appA = 'workshop:trust-restore-occ36-a';
    const appB = 'workshop:trust-restore-occ36-b';
    const monA = 'MRO1-36';
    const monB = 'MRO2-36';
    useAppStore.setState({
      monitors: [
        { monitorId: monA, userPaused: false, activeSource: { kind: 'photo_api' } } as never,
        { monitorId: monB, userPaused: false, activeSource: { kind: 'photo_api' } } as never,
      ],
      wallpapers: [
        { wallpaperId: appA, title: 'Restore Occ36 A', type: 'application', userProperties: {}, adjustments: {} } as never,
        { wallpaperId: appB, title: 'Restore Occ36 B', type: 'application', userProperties: {}, adjustments: {} } as never,
      ],
    });
    const trusted = new Set<string>();
    let failA = true;
    let releaseSetA!: () => void;
    const setAGate = new Promise<void>((resolve) => { releaseSetA = resolve; });
    let gateArmed = true;
    invokeMock.mockImplementation(async (cmd: string, args?: never) => {
      const a = (args ?? {}) as { wallpaperId?: string };
      const id = a.wallpaperId ?? '';
      if (cmd === 'application_is_trusted') return trusted.has(id);
      if (cmd === 'application_fingerprint') return id === appA ? 'fp-restore-occ36-a' : 'fp-restore-occ36-b';
      if (cmd === 'application_set_trusted') {
        if (id === appA && gateArmed) { gateArmed = false; await setAGate; }
        if (id === appA && failA) throw new Error('trust backend generic refusal (occupant)');
        trusted.add(id);
        return null;
      }
      if (cmd === 'monitors_list') return [
        { monitorId: monA, userPaused: false, activeSource: { kind: 'workshop', wallpaperId: appA }, activeWallpaperId: appA },
        { monitorId: monB, userPaused: false, activeSource: { kind: 'workshop', wallpaperId: appB }, activeWallpaperId: appB },
      ];
      return responses[cmd] ?? null;
    });
    // Real park for A (seq-present, so the queued restore can promote).
    await expect(useAppStore.getState().applyMonitorSource(monA, { kind: 'workshop', wallpaperId: appA }))
      .rejects.toMatchObject({ name: 'CancelledError' });
    expect(useAppStore.getState().pendingUntrustedApplication).toMatchObject({ wallpaperId: appA, monitorId: monA });
    invokeMock.mockClear();
    // Start A's confirm; it hangs in the gated set_trusted (slot cleared).
    const confirming = useAppStore.getState().confirmApplicationTrust(appA);
    await vi.waitFor(() => expect(invokeMock.mock.calls.some(([cmd]) => cmd === 'application_set_trusted')).toBe(true));
    expect(useAppStore.getState().pendingUntrustedApplication).toBeNull();
    // B parks on a DIFFERENT monitor and OCCUPIES the freed slot.
    await expect(useAppStore.getState().applyMonitorSource(monB, { kind: 'workshop', wallpaperId: appB }))
      .rejects.toMatchObject({ name: 'CancelledError' });
    expect(useAppStore.getState().pendingUntrustedApplication).toMatchObject({ wallpaperId: appB, monitorId: monB });
    // Release A's failure: the generic restore must QUEUE A behind the
    // valid occupant B — not overwrite B, not drop A.
    releaseSetA();
    await expect(confirming).rejects.toThrow('trust backend generic refusal (occupant)');
    expect(useAppStore.getState().pendingUntrustedApplication).toMatchObject({
      wallpaperId: appB, monitorId: monB, fingerprint: 'fp-restore-occ36-b',
    });
    expect(calls().filter(([cmd]) => cmd === 'application_set_trusted')).toHaveLength(1);
    // Settling B (dismiss) promotes the queued restored A with its shape.
    useAppStore.getState().dismissUntrustedApplication();
    expect(useAppStore.getState().pendingUntrustedApplication).toMatchObject({
      wallpaperId: appA, monitorId: monA, fingerprint: 'fp-restore-occ36-a', expectedFingerprint: 'fp-restore-occ36-a',
    });
    expect(useAppStore.getState().pendingUntrustedApplication?.source).toEqual({ kind: 'workshop', wallpaperId: appA });
    // Retry the restored A now that the backend accepts: single fresh write + replay.
    invokeMock.mockClear();
    failA = false;
    await useAppStore.getState().confirmApplicationTrust(appA);
    expect(calls().filter(([cmd]) => cmd === 'application_set_trusted')).toEqual([
      ['application_set_trusted', { wallpaperId: appA, expectedFingerprint: 'fp-restore-occ36-a' }],
    ]);
    expect(calls().filter(([cmd]) => cmd === 'monitor_apply_wallpaper')).toHaveLength(1);
    expect(useAppStore.getState().pendingUntrustedApplication).toBeNull();
  });

  it('round-30 #17 generic failure with a SEQ-PRESENT park (real applyMonitorSource park): restore carries the parked applySeq', async () => {
    // The generic leg above seeds `pendingUntrustedApplication` by hand
    // WITHOUT an applySeq, so `stillLatestParkedApply()` short-circuits
    // true and a broken seq-aware restore gate would pass. Here the park
    // comes from the REAL apply path (probe-park), carrying the latest
    // applySeq for its monitor — the restore must keep that exact seq.
    const appId = 'workshop:trust-seq-generic-30';
    const monitorId = 'M-trust-seq-generic-30';
    useAppStore.setState({
      monitors: [{ monitorId, userPaused: false, activeSource: { kind: 'photo_api' } } as never],
      wallpapers: [], // locally unknown: probe-park path
    });
    let trusted = false;
    let failTrust = true;
    invokeMock.mockImplementation(async (cmd: string) => {
      if (cmd === 'library_list_wallpapers') return [];
      if (cmd === 'application_fingerprint') return 'fp-seq-generic-30';
      if (cmd === 'application_is_trusted') return trusted;
      if (cmd === 'application_set_trusted') {
        if (failTrust) throw new Error('trust backend generic refusal (seq-present)');
        trusted = true;
        return null;
      }
      if (cmd === 'monitors_list') return [{ monitorId, userPaused: false, activeSource: { kind: 'workshop', wallpaperId: appId }, activeWallpaperId: appId }];
      return responses[cmd] ?? null;
    });
    await expect(useAppStore.getState().applyMonitorSource(monitorId, { kind: 'workshop', wallpaperId: appId }))
      .rejects.toMatchObject({ name: 'CancelledError' });
    const parked = useAppStore.getState().pendingUntrustedApplication;
    expect(parked).toMatchObject({ wallpaperId: appId, monitorId, fingerprint: 'fp-seq-generic-30' });
    const parkedSeq = parked?.applySeq;
    expect(typeof parkedSeq).toBe('number'); // seq-present park, unlike the hand-seeded legs
    invokeMock.mockClear();
    await expect(useAppStore.getState().confirmApplicationTrust(appId)).rejects.toThrow('trust backend generic refusal (seq-present)');
    expect(calls()).toContainEqual(['application_set_trusted', { wallpaperId: appId, expectedFingerprint: 'fp-seq-generic-30' }]);
    // Restored WITH its seq intact (same parked apply, still latest).
    expect(useAppStore.getState().pendingUntrustedApplication).toMatchObject({
      wallpaperId: appId, monitorId, fingerprint: 'fp-seq-generic-30', expectedFingerprint: 'fp-seq-generic-30', applySeq: parkedSeq,
    });
    // Round-31 #3: the WHOLE parked shape survives the restore — replay
    // `source` and the probe-park marker (this park came from the probe
    // path for a locally-unknown wallpaper), not just the id/fingerprint
    // subset a rebuilt pending would also satisfy.
    expect(useAppStore.getState().pendingUntrustedApplication?.source).toEqual({ kind: 'workshop', wallpaperId: appId });
    expect(useAppStore.getState().pendingUntrustedApplication?.probeParked).toBe(true);
    expect(calls().some(([cmd]) => cmd === 'monitor_apply_wallpaper')).toBe(false);
    // Retry the restored prompt with the backend now accepting: trust is
    // recorded bound to the SAME fingerprint and the parked apply replays.
    // Round-33: mockClear between the failure and the retry so the
    // set_trusted assert below pins the RETRY's write specifically (the
    // failed first attempt also recorded one under the hood).
    invokeMock.mockClear();
    failTrust = false;
    await useAppStore.getState().confirmApplicationTrust(appId);
    expect(useAppStore.getState().pendingUntrustedApplication).toBeNull();
    expect(calls()).toContainEqual(['application_set_trusted', { wallpaperId: appId, expectedFingerprint: 'fp-seq-generic-30' }]);
    expect(calls()).toContainEqual(['monitor_apply_wallpaper', { monitorId, source: { kind: 'workshop', wallpaperId: appId } }]);
  });

  it('confirmApplicationTrust SUPERSEDED mid-confirm cancels BEFORE recording trust (no application_set_trusted, no restore, no replay)', async () => {
    const appId = 'workshop:trust-superseded-92i';
    const monitorId = 'M-superseded-92i';
    useAppStore.setState({
      monitors: [{ monitorId, userPaused: false, activeSource: { kind: 'photo_api' } } as never],
      wallpapers: [{ wallpaperId: appId, title: 'Superseded App', type: 'application', userProperties: {}, adjustments: {} } as never],
    });
    let trusted = false;
    let releaseTrustCheck!: (v: boolean) => void;
    const trustCheckGate = new Promise<boolean>((resolve) => { releaseTrustCheck = resolve; });
    let gateArmed = false;
    invokeMock.mockImplementation(async (cmd: string) => {
      if (cmd === 'application_is_trusted') {
        if (gateArmed) { gateArmed = false; return trustCheckGate; }
        return trusted;
      }
      if (cmd === 'application_fingerprint') return 'fp-superseded-92i';
      if (cmd === 'application_set_trusted') { trusted = true; return null; }
      if (cmd === 'monitors_list') return [{ monitorId, userPaused: false, activeSource: { kind: 'workshop', wallpaperId: appId }, activeWallpaperId: appId }];
      return responses[cmd] ?? null;
    });
    // Park a REAL pending (carries applySeq) via the untrusted apply path.
    await expect(useAppStore.getState().applyMonitorSource(monitorId, { kind: 'workshop', wallpaperId: appId }))
      .rejects.toMatchObject({ name: 'CancelledError' });
    expect(useAppStore.getState().pendingUntrustedApplication).toMatchObject({ wallpaperId: appId, monitorId });
    // Confirm starts and hangs in its pre-trust recheck (slot already cleared).
    invokeMock.mockClear();
    gateArmed = true;
    const confirming = useAppStore.getState().confirmApplicationTrust(appId);
    await vi.waitFor(() => expect(invokeMock.mock.calls.some(([cmd]) => cmd === 'application_is_trusted')).toBe(true));
    expect(useAppStore.getState().pendingUntrustedApplication).toBeNull();
    // A NEWER apply for the same monitor supersedes the parked one while the
    // confirm's trust check is still in flight (entry bumps the apply seq).
    await useAppStore.getState().applyMonitorSource(monitorId, { kind: 'photo_api' });
    // The stale confirm now settles untrusted: canRestoreParked() is false, so
    // it must cancel BEFORE application_set_trusted — trust must never be
    // recorded for an apply the user is no longer confirming.
    releaseTrustCheck(false);
    await expect(confirming).rejects.toMatchObject({ name: 'CancelledError' });
    expect(calls().some(([cmd]) => cmd === 'application_set_trusted')).toBe(false);
    expect(trusted).toBe(false);
    // No restore of the superseded prompt and no replay of the parked apply:
    // the only monitor_apply is the superseding photo_api one.
    expect(useAppStore.getState().pendingUntrustedApplication).toBeNull();
    expect(calls().filter(([cmd]) => cmd === 'monitor_apply_wallpaper')).toEqual([
      ['monitor_apply_wallpaper', { monitorId, source: { kind: 'photo_api' } }],
    ]);
  });

  it('round-36 #4: POST-RECORD gates — seq/tombstone/monitor mutated DURING application_set_trusted cancels the replay (trust stands, no stale apply, no restore; occupant+queue undisturbed)', async () => {
    const runLeg = async (kind: 'seq' | 'tombstone' | 'monitor') => {
      const appA = `workshop:trust-postrec36-${kind}-a`;
      const appB = `workshop:trust-postrec36-${kind}-b`;
      const appC = `workshop:trust-postrec36-${kind}-c`;
      const monA = `MPR-A-${kind}36`;
      const monB = `MPR-B-${kind}36`;
      const monC = `MPR-C-${kind}36`;
      const fps = new Map<string, string>([[appA, `fp-postrec36-${kind}-a`], [appB, `fp-postrec36-${kind}-b`], [appC, `fp-postrec36-${kind}-c`]]);
      useAppStore.setState({
        monitors: [
          { monitorId: monA, userPaused: false, activeSource: { kind: 'photo_api' } } as never,
          { monitorId: monB, userPaused: false, activeSource: { kind: 'photo_api' } } as never,
          { monitorId: monC, userPaused: false, activeSource: { kind: 'photo_api' } } as never,
        ],
        wallpapers: [
          { wallpaperId: appA, title: `PostRec36 ${kind} A`, type: 'application', userProperties: {}, adjustments: {} } as never,
          { wallpaperId: appB, title: `PostRec36 ${kind} B`, type: 'application', userProperties: {}, adjustments: {} } as never,
          { wallpaperId: appC, title: `PostRec36 ${kind} C`, type: 'application', userProperties: {}, adjustments: {} } as never,
        ],
      });
      const trusted = new Set<string>();
      let releaseSet!: () => void;
      const setGate = new Promise<void>((resolve) => { releaseSet = resolve; });
      let gateArmed = true;
      invokeMock.mockImplementation(async (cmd: string, args?: never) => {
        const a = (args ?? {}) as { wallpaperId?: string; monitorId?: string; source?: { wallpaperId?: string } };
        if (cmd === 'application_is_trusted') return trusted.has(a.wallpaperId ?? '');
        if (cmd === 'application_fingerprint') return fps.get(a.wallpaperId ?? '') ?? null;
        if (cmd === 'application_set_trusted') {
          if (a.wallpaperId === appA && gateArmed) { gateArmed = false; await setGate; }
          trusted.add(a.wallpaperId ?? '');
          return null;
        }
        if (cmd === 'monitors_list') return [
          { monitorId: monA, userPaused: false, activeSource: { kind: 'workshop', wallpaperId: appA }, activeWallpaperId: appA },
          { monitorId: monB, userPaused: false, activeSource: { kind: 'workshop', wallpaperId: appB }, activeWallpaperId: appB },
          { monitorId: monC, userPaused: false, activeSource: { kind: 'workshop', wallpaperId: appC }, activeWallpaperId: appC },
        ];
        return responses[cmd] ?? null;
      });
      // Real seq-present park for the confirm target.
      await expect(useAppStore.getState().applyMonitorSource(monA, { kind: 'workshop', wallpaperId: appA }))
        .rejects.toMatchObject({ name: 'CancelledError' });
      expect(useAppStore.getState().pendingUntrustedApplication).toMatchObject({ wallpaperId: appA, monitorId: monA });
      invokeMock.mockClear();
      const confirming = useAppStore.getState().confirmApplicationTrust(appA);
      const confirmingAssert = expect(confirming).rejects.toMatchObject({ name: 'CancelledError' });
      await vi.waitFor(() => expect(invokeMock.mock.calls.some(([cmd]) => cmd === 'application_set_trusted')).toBe(true));
      expect(useAppStore.getState().pendingUntrustedApplication).toBeNull(); // confirm owns the cleared slot
      // Occupant B + queued C park behind the in-flight confirm.
      await expect(useAppStore.getState().applyMonitorSource(monB, { kind: 'workshop', wallpaperId: appB }))
        .rejects.toMatchObject({ name: 'CancelledError' });
      await expect(useAppStore.getState().applyMonitorSource(monC, { kind: 'workshop', wallpaperId: appC }))
        .rejects.toMatchObject({ name: 'CancelledError' });
      expect(useAppStore.getState().pendingUntrustedApplication).toMatchObject({ wallpaperId: appB, monitorId: monB });
      // Mutate the confirm's own gate DURING application_set_trusted (the
      // pre-record canRestoreParked check already passed — only the
      // post-record rechecks can stop the replay now).
      if (kind === 'seq') {
        await useAppStore.getState().applyMonitorSource(monA, { kind: 'photo_api' });
      } else if (kind === 'tombstone') {
        await useAppStore.getState().deleteWallpaper(appA);
      } else {
        useAppStore.setState((s) => ({ monitors: s.monitors.filter((m) => m.monitorId !== monA) }));
      }
      releaseSet();
      await confirmingAssert;
      // The trust STANDS (recorded for the confirmed bytes) …
      expect(trusted.has(appA)).toBe(true);
      expect(calls().filter(([cmd]) => cmd === 'application_set_trusted')).toEqual([
        ['application_set_trusted', { wallpaperId: appA, expectedFingerprint: fps.get(appA) }],
      ]);
      // …but the replay NEVER applies the stale source, and the prompt is
      // NOT restored: occupant B stands, queued C survives behind it.
      expect(calls().filter(([cmd, args]) => cmd === 'monitor_apply_wallpaper'
        && (args as { source?: { wallpaperId?: string } }).source?.wallpaperId === appA)).toEqual([]);
      expect(useAppStore.getState().pendingUntrustedApplication).toMatchObject({ wallpaperId: appB, monitorId: monB });
      useAppStore.getState().dismissUntrustedApplication();
      expect(useAppStore.getState().pendingUntrustedApplication).toMatchObject({ wallpaperId: appC, monitorId: monC });
      useAppStore.getState().dismissUntrustedApplication();
      expect(useAppStore.getState().pendingUntrustedApplication).toBeNull();
    };
    await runLeg('seq');
    await runLeg('tombstone');
    await runLeg('monitor');

    // Replay-rejects twin: gates pass, trust records, then the REPLAY apply
    // itself rejects — that error (not CancelledError) surfaces, the prompt
    // is not restored, and promotion leaves the occupant/queue correct.
    const appA = 'workshop:trust-postrec36-replay-a';
    const appB = 'workshop:trust-postrec36-replay-b';
    const appC = 'workshop:trust-postrec36-replay-c';
    const monA = 'MPRR-A36';
    const monB = 'MPRR-B36';
    const monC = 'MPRR-C36';
    const fps = new Map<string, string>([[appA, 'fp-postrec36-replay-a'], [appB, 'fp-postrec36-replay-b'], [appC, 'fp-postrec36-replay-c']]);
    useAppStore.setState({
      monitors: [
        { monitorId: monA, userPaused: false, activeSource: { kind: 'photo_api' } } as never,
        { monitorId: monB, userPaused: false, activeSource: { kind: 'photo_api' } } as never,
        { monitorId: monC, userPaused: false, activeSource: { kind: 'photo_api' } } as never,
      ],
      wallpapers: [
        { wallpaperId: appA, title: 'PostRec36 Replay A', type: 'application', userProperties: {}, adjustments: {} } as never,
        { wallpaperId: appB, title: 'PostRec36 Replay B', type: 'application', userProperties: {}, adjustments: {} } as never,
        { wallpaperId: appC, title: 'PostRec36 Replay C', type: 'application', userProperties: {}, adjustments: {} } as never,
      ],
    });
    const trusted = new Set<string>();
    let releaseReplay!: () => void;
    const replayGate = new Promise<void>((resolve) => { releaseReplay = resolve; });
    let replayGateArmed = true;
    invokeMock.mockImplementation(async (cmd: string, args?: never) => {
      const a = (args ?? {}) as { wallpaperId?: string; source?: { wallpaperId?: string } };
      if (cmd === 'application_is_trusted') return trusted.has(a.wallpaperId ?? '');
      if (cmd === 'application_fingerprint') return fps.get(a.wallpaperId ?? '') ?? null;
      if (cmd === 'application_set_trusted') { trusted.add(a.wallpaperId ?? ''); return null; }
      if (cmd === 'monitor_apply_wallpaper' && a.source?.wallpaperId === appA) {
        if (replayGateArmed) { replayGateArmed = false; await replayGate; }
        throw new Error('replay backend exploded');
      }
      if (cmd === 'monitors_list') return [
        { monitorId: monA, userPaused: false, activeSource: { kind: 'workshop', wallpaperId: appA }, activeWallpaperId: appA },
        { monitorId: monB, userPaused: false, activeSource: { kind: 'workshop', wallpaperId: appB }, activeWallpaperId: appB },
        { monitorId: monC, userPaused: false, activeSource: { kind: 'workshop', wallpaperId: appC }, activeWallpaperId: appC },
      ];
      return responses[cmd] ?? null;
    });
    await expect(useAppStore.getState().applyMonitorSource(monA, { kind: 'workshop', wallpaperId: appA }))
      .rejects.toMatchObject({ name: 'CancelledError' });
    invokeMock.mockClear();
    const confirming = useAppStore.getState().confirmApplicationTrust(appA);
    const confirmingAssert = expect(confirming).rejects.toThrow('replay backend exploded');
    await vi.waitFor(() => expect(invokeMock.mock.calls.some(([cmd]) => cmd === 'monitor_apply_wallpaper')).toBe(true));
    // During the gated replay: occupant B + queued C.
    await expect(useAppStore.getState().applyMonitorSource(monB, { kind: 'workshop', wallpaperId: appB }))
      .rejects.toMatchObject({ name: 'CancelledError' });
    await expect(useAppStore.getState().applyMonitorSource(monC, { kind: 'workshop', wallpaperId: appC }))
      .rejects.toMatchObject({ name: 'CancelledError' });
    expect(useAppStore.getState().pendingUntrustedApplication).toMatchObject({ wallpaperId: appB, monitorId: monB });
    releaseReplay();
    await confirmingAssert;
    expect(trusted.has(appA)).toBe(true);
    expect(calls().filter(([cmd]) => cmd === 'application_set_trusted')).toHaveLength(1);
    expect(calls().filter(([cmd, args]) => cmd === 'monitor_apply_wallpaper'
      && (args as { source?: { wallpaperId?: string } }).source?.wallpaperId === appA)).toHaveLength(1);
    // No restore of A; promotion in the replay finally leaves B standing,
    // and dismissing B promotes the queued C.
    expect(useAppStore.getState().pendingUntrustedApplication).toMatchObject({ wallpaperId: appB, monitorId: monB });
    useAppStore.getState().dismissUntrustedApplication();
    expect(useAppStore.getState().pendingUntrustedApplication).toMatchObject({ wallpaperId: appC, monitorId: monC });
    useAppStore.getState().dismissUntrustedApplication();
    expect(useAppStore.getState().pendingUntrustedApplication).toBeNull();
  });

  it('confirmApplicationTrust changed-since- reviewed REFRESHES the parked fingerprint and re-surfaces the prompt for the new bytes', async () => {
    const appId = 'workshop:trust-confirm-changed-92f';
    useAppStore.setState({
      monitors: [{ monitorId: 'M1', userPaused: false, activeSource: { kind: 'photo_api' } } as never],
      pendingUntrustedApplication: {
        wallpaperId: appId, monitorId: 'M1', source: { kind: 'workshop', wallpaperId: appId },
        fingerprint: 'fp-old-92f', expectedFingerprint: 'fp-old-92f',
      } as never,
    });
    invokeMock.mockImplementation(async (cmd: string) => {
      // Already trusted elsewhere, but the exe bytes are now fp-new: the
      // shortcut mismatch throws "changed since it was reviewed".
      if (cmd === 'application_is_trusted') return true;
      if (cmd === 'application_fingerprint') return 'fp-new-92f';
      if (cmd === 'application_set_trusted') throw new Error('set_trusted must not be reached on the changed-since shortcut path');
      return responses[cmd] ?? null;
    });
    await expect(useAppStore.getState().confirmApplicationTrust(appId)).rejects.toThrow(/changed since it was reviewed/);
    // Restored with the REFRESHED fingerprint (both fields), not the stale
    // fp-old a retry could only mismatch against again.
    expect(useAppStore.getState().pendingUntrustedApplication).toMatchObject({
      wallpaperId: appId, monitorId: 'M1', fingerprint: 'fp-new-92f', expectedFingerprint: 'fp-new-92f',
    });
    expect(calls().some(([cmd]) => cmd === 'application_set_trusted')).toBe(false);
    expect(calls().some(([cmd]) => cmd === 'monitor_apply_wallpaper')).toBe(false);
    // Fingerprint read twice: the shortcut compare + the refresh re-read.
    expect(calls().filter(([cmd]) => cmd === 'application_fingerprint')).toHaveLength(2);
    // Round-32: the WHOLE parked shape survives the refreshed restore —
    // the replay `source` included (a restore that rebuilt the pending
    // without it would pass the fingerprint pins above but replay wrong).
    expect(useAppStore.getState().pendingUntrustedApplication?.source).toEqual({ kind: 'workshop', wallpaperId: appId });
    // Retry replay: confirming the refreshed prompt (is_trusted true, the
    // fingerprint now reading fp-new) takes the already-trusted shortcut
    // and REPLAYS the parked source onto M1 — no set_trusted write.
    invokeMock.mockClear();
    await useAppStore.getState().confirmApplicationTrust(appId);
    expect(useAppStore.getState().pendingUntrustedApplication).toBeNull();
    expect(calls()).toContainEqual(['monitor_apply_wallpaper', { monitorId: 'M1', source: { kind: 'workshop', wallpaperId: appId } }]);
    expect(calls().some(([cmd]) => cmd === 'application_set_trusted')).toBe(false);
  });

  it('round-30 #17 changed-since with a SEQ-PRESENT park (real applyMonitorSource park): refreshed restore preserves the parked applySeq', async () => {
    // Twin of the hand-seeded changed-since leg above, but parked via the
    // REAL apply path so the pending carries an applySeq: the refreshed
    // restore (`{ ...pending, fingerprint: current }`) must preserve it.
    const appId = 'workshop:trust-seq-changed-30';
    const monitorId = 'M-trust-seq-changed-30';
    useAppStore.setState({
      monitors: [{ monitorId, userPaused: false, activeSource: { kind: 'photo_api' } } as never],
      wallpapers: [], // locally unknown: probe-park path
    });
    let trusted = false;
    let currentFingerprint = 'fp-seq-old-30';
    invokeMock.mockImplementation(async (cmd: string) => {
      if (cmd === 'library_list_wallpapers') return [];
      if (cmd === 'application_fingerprint') return currentFingerprint;
      if (cmd === 'application_is_trusted') return trusted;
      if (cmd === 'application_set_trusted') { trusted = true; return null; }
      if (cmd === 'monitors_list') return [{ monitorId, userPaused: false, activeSource: { kind: 'workshop', wallpaperId: appId }, activeWallpaperId: appId }];
      return responses[cmd] ?? null;
    });
    await expect(useAppStore.getState().applyMonitorSource(monitorId, { kind: 'workshop', wallpaperId: appId }))
      .rejects.toMatchObject({ name: 'CancelledError' });
    const parked = useAppStore.getState().pendingUntrustedApplication;
    expect(parked).toMatchObject({ wallpaperId: appId, monitorId, fingerprint: 'fp-seq-old-30' });
    const parkedSeq = parked?.applySeq;
    expect(typeof parkedSeq).toBe('number');
    // Bytes swap after the prompt; already trusted elsewhere, so the
    // shortcut mismatch throws "changed since it was reviewed".
    currentFingerprint = 'fp-seq-new-30';
    trusted = true;
    invokeMock.mockClear();
    await expect(useAppStore.getState().confirmApplicationTrust(appId)).rejects.toThrow(/changed since it was reviewed/);
    expect(useAppStore.getState().pendingUntrustedApplication).toMatchObject({
      wallpaperId: appId, monitorId, fingerprint: 'fp-seq-new-30', expectedFingerprint: 'fp-seq-new-30', applySeq: parkedSeq,
    });
    expect(calls().some(([cmd]) => cmd === 'application_set_trusted')).toBe(false);
    expect(calls().some(([cmd]) => cmd === 'monitor_apply_wallpaper')).toBe(false);
    // Round-32: the refreshed restore keeps the WHOLE parked shape — the
    // replay `source` and the probe-park marker (this real park came from
    // the probe path), not just id/fingerprint/seq.
    expect(useAppStore.getState().pendingUntrustedApplication?.source).toEqual({ kind: 'workshop', wallpaperId: appId });
    expect(useAppStore.getState().pendingUntrustedApplication?.probeParked).toBe(true);
    // Retry replay: confirming the refreshed prompt (already trusted, the
    // fingerprint now reading fp-seq-new-30) replays the parked source
    // onto its monitor and clears the slot — no set_trusted write.
    invokeMock.mockClear();
    await useAppStore.getState().confirmApplicationTrust(appId);
    expect(useAppStore.getState().pendingUntrustedApplication).toBeNull();
    expect(calls()).toContainEqual(['monitor_apply_wallpaper', { monitorId, source: { kind: 'workshop', wallpaperId: appId } }]);
    expect(calls().some(([cmd]) => cmd === 'application_set_trusted')).toBe(false);
  });

  it('round-36 #3: shortcut FALLTHROUGH — trusted recheck ok but fingerprint THROWS / returns EMPTY → atomic set_trusted path (not prompt-lost, not verified-replay shortcut)', async () => {
    const runLeg = async (kind: 'throws' | 'empty') => {
      invokeMock.mockClear();
      const appId = `workshop:trust-shortcut36-${kind}`;
      const monitorId = `M-shortcut36-${kind}`;
      useAppStore.setState({
        monitors: [{ monitorId, userPaused: false, activeSource: { kind: 'photo_api' } } as never],
        wallpapers: [],
        pendingUntrustedApplication: {
          wallpaperId: appId, monitorId, source: { kind: 'workshop', wallpaperId: appId },
          fingerprint: `fp-shortcut36-${kind}`, expectedFingerprint: `fp-shortcut36-${kind}`,
        } as never,
      });
      let fpCalls = 0;
      invokeMock.mockImplementation(async (cmd: string) => {
        if (cmd === 'application_is_trusted') return true;
        if (cmd === 'application_fingerprint') {
          fpCalls += 1;
          // First read = the shortcut compare: it THROWS / comes back empty,
          // so no verified shortcut can stand. Later reads (the replay's
          // own gate) read the reviewed bytes again.
          if (fpCalls === 1) {
            if (kind === 'throws') throw new Error('fingerprint read exploded');
            return '';
          }
          return `fp-shortcut36-${kind}`;
        }
        if (cmd === 'application_set_trusted') return null;
        if (cmd === 'library_list_wallpapers') return [];
        if (cmd === 'monitors_list') return [{ monitorId, userPaused: false, activeSource: { kind: 'workshop', wallpaperId: appId }, activeWallpaperId: appId }];
        return responses[cmd] ?? null;
      });
      await useAppStore.getState().confirmApplicationTrust(appId);
      // Atomic write path taken bound to the PARKED fingerprint — a
      // verified-replay shortcut mutant (treating the unreadable compare
      // as a match) would skip this write entirely.
      expect(calls().filter(([cmd]) => cmd === 'application_set_trusted')).toEqual([
        ['application_set_trusted', { wallpaperId: appId, expectedFingerprint: `fp-shortcut36-${kind}` }],
      ]);
      expect(calls().filter(([cmd]) => cmd === 'monitor_apply_wallpaper')).toEqual([
        ['monitor_apply_wallpaper', { monitorId, source: { kind: 'workshop', wallpaperId: appId } }],
      ]);
      expect(useAppStore.getState().pendingUntrustedApplication).toBeNull();
      // Shortcut attempt + replay gate probe.
      expect(fpCalls).toBe(2);
    };
    await runLeg('throws');
    await runLeg('empty');
  });

  it('round-36 #7a: changed-since REFRESH re-read throws / empty / null → slot stays CLEARED (no stale restore)', async () => {
    const runLeg = async (kind: 'throws' | 'empty' | 'null') => {
      invokeMock.mockClear();
      const appId = `workshop:trust-refresh36-${kind}`;
      const monitorId = `M-refresh36-${kind}`;
      useAppStore.setState({
        monitors: [{ monitorId, userPaused: false, activeSource: { kind: 'photo_api' } } as never],
        wallpapers: [],
        pendingUntrustedApplication: {
          wallpaperId: appId, monitorId, source: { kind: 'workshop', wallpaperId: appId },
          fingerprint: `fp-old-refresh36-${kind}`, expectedFingerprint: `fp-old-refresh36-${kind}`,
        } as never,
      });
      let fpCalls = 0;
      invokeMock.mockImplementation(async (cmd: string) => {
        if (cmd === 'application_is_trusted') return true;
        if (cmd === 'application_fingerprint') {
          fpCalls += 1;
          if (fpCalls === 1) return `fp-new-refresh36-${kind}`; // shortcut mismatch → changed-since
          if (kind === 'throws') throw new Error('refresh read exploded');
          if (kind === 'empty') return '';
          return null;
        }
        if (cmd === 'application_set_trusted') throw new Error('set_trusted must not be reached');
        return responses[cmd] ?? null;
      });
      await expect(useAppStore.getState().confirmApplicationTrust(appId)).rejects.toThrow(/changed since it was reviewed/);
      // No refreshed value could be read: the slot stays cleared instead
      // of restoring the STALE parked fingerprint (a retry against it
      // could only mismatch forever) — applying again re-parks fresh.
      expect(useAppStore.getState().pendingUntrustedApplication).toBeNull();
      expect(fpCalls).toBe(2); // shortcut compare + the failed refresh re-read
      expect(calls().some(([cmd]) => cmd === 'application_set_trusted')).toBe(false);
      expect(calls().some(([cmd]) => cmd === 'monitor_apply_wallpaper')).toBe(false);
    };
    await runLeg('throws');
    await runLeg('empty');
    await runLeg('null');
  });

  it('round-36 #7b: changed-since refresh POST-AWAIT recheck — seq/tombstone/monitor mutated DURING the refresh read → refreshed slot NOT restored', async () => {
    const runLeg = async (kind: 'seq' | 'tombstone' | 'monitor') => {
      const appId = `workshop:trust-refresh36-post-${kind}`;
      const monitorId = `M-refresh36-post-${kind}`;
      useAppStore.setState({
        monitors: [{ monitorId, userPaused: false, activeSource: { kind: 'photo_api' } } as never],
        wallpapers: [{ wallpaperId: appId, title: `Refresh36 Post ${kind}`, type: 'application', userProperties: {}, adjustments: {} } as never],
      });
      let trusted = false;
      let currentFp = `fp-old-post36-${kind}`;
      let refreshRelease!: (v: string) => void;
      const refreshGate = new Promise<string>((resolve) => { refreshRelease = resolve; });
      let fpCalls = 0;
      invokeMock.mockImplementation(async (cmd: string) => {
        if (cmd === 'application_is_trusted') return trusted;
        if (cmd === 'application_fingerprint') {
          fpCalls += 1;
          // Call 1 = park capture. Call 2 = shortcut compare (mismatch →
          // changed-since). Call 3 = the gated refresh re-read.
          if (fpCalls === 3) return refreshGate;
          return currentFp;
        }
        if (cmd === 'application_set_trusted') { trusted = true; return null; }
        if (cmd === 'monitors_list') return [{ monitorId, userPaused: false, activeSource: { kind: 'workshop', wallpaperId: appId }, activeWallpaperId: appId }];
        return responses[cmd] ?? null;
      });
      await expect(useAppStore.getState().applyMonitorSource(monitorId, { kind: 'workshop', wallpaperId: appId }))
        .rejects.toMatchObject({ name: 'CancelledError' });
      expect(useAppStore.getState().pendingUntrustedApplication).toMatchObject({ wallpaperId: appId, monitorId });
      // Bytes swap after the prompt; trusted elsewhere → shortcut mismatch.
      currentFp = `fp-new-post36-${kind}`;
      trusted = true;
      invokeMock.mockClear();
      fpCalls = 1; // count only confirm-phase reads from here (park read was #1)
      const confirming = useAppStore.getState().confirmApplicationTrust(appId);
      const confirmingAssert = expect(confirming).rejects.toThrow(/changed since it was reviewed/);
      await vi.waitFor(() => expect(fpCalls).toBe(3));
      // Mutate a restore gate WHILE the refresh read is in flight.
      if (kind === 'seq') {
        await useAppStore.getState().applyMonitorSource(monitorId, { kind: 'photo_api' });
      } else if (kind === 'tombstone') {
        await useAppStore.getState().deleteWallpaper(appId);
      } else {
        useAppStore.setState((s) => ({ monitors: s.monitors.filter((m) => m.monitorId !== monitorId) }));
      }
      refreshRelease(`fp-new-post36-${kind}`);
      await confirmingAssert;
      // Post-await canRestoreParked recheck: the refreshed candidate must
      // NOT resurface (a pre-await-only check would restore it here).
      expect(useAppStore.getState().pendingUntrustedApplication).toBeNull();
      expect(calls().some(([cmd]) => cmd === 'application_set_trusted')).toBe(false);
      expect(calls().filter(([cmd, args]) => cmd === 'monitor_apply_wallpaper'
        && (args as { source?: { wallpaperId?: string } }).source?.wallpaperId === appId)).toEqual([]);
    };
    await runLeg('seq');
    await runLeg('tombstone');
    await runLeg('monitor');
  });

  it('confirmApplicationTrust with a MISSING parked fingerprint stays cleared (require re-park; fingerprint never re-read at click time)', async () => {
    const appId = 'workshop:trust-confirm-missing-92g';
    useAppStore.setState({
      pendingUntrustedApplication: {
        wallpaperId: appId, monitorId: 'M1', source: { kind: 'workshop', wallpaperId: appId },
        // no fingerprint / expectedFingerprint captured when shown
      } as never,
    });
    invokeMock.mockImplementation(async (cmd: string) => {
      if (cmd === 'application_is_trusted') return false;
      if (cmd === 'application_fingerprint') return 'fp-should-not-be-read-92g';
      if (cmd === 'application_set_trusted') return null;
      return responses[cmd] ?? null;
    });
    await expect(useAppStore.getState().confirmApplicationTrust(appId))
      .rejects.toThrow(/No executable fingerprint was captured when this prompt was shown/);
    // Stays cleared (unlike the generic-failure restore): re-applying
    // re-parks with a fresh capture. Only the trust recheck ran — consent
    // must never bind to bytes re-read at click time.
    expect(useAppStore.getState().pendingUntrustedApplication).toBeNull();
    expect(calls()).toEqual([['application_is_trusted', { wallpaperId: appId }]]);
  });

  it('round-33: an is_trusted REJECTION parks a KNOWN Application (reject reads as untrusted, fingerprint still captured)', async () => {
    const appId = 'workshop:trust-isreject-known-33';
    const monitorId = 'M-isreject-known-33';
    useAppStore.setState({
      monitors: [{ monitorId, userPaused: false, activeSource: { kind: 'photo_api' } } as never],
      wallpapers: [{ wallpaperId: appId, title: 'Reject Known App', type: 'application', userProperties: {}, adjustments: {} } as never],
    });
    invokeMock.mockImplementation(async (cmd: string) => {
      if (cmd === 'application_is_trusted') throw new Error('is_trusted backend down');
      if (cmd === 'application_fingerprint') return 'fp-isreject-known-33';
      return responses[cmd] ?? null;
    });
    // The reject is caught as trusted=false (fail-closed): the apply must
    // park bound to the captured fingerprint — never fall through to a
    // blind backend apply, and never surface the IPC error as the outcome.
    await expect(useAppStore.getState().applyMonitorSource(monitorId, { kind: 'workshop', wallpaperId: appId }))
      .rejects.toMatchObject({ name: 'CancelledError' });
    expect(calls()).toEqual([
      ['application_is_trusted', { wallpaperId: appId }],
      ['application_fingerprint', { wallpaperId: appId }],
    ]);
    expect(useAppStore.getState().pendingUntrustedApplication).toMatchObject({
      wallpaperId: appId, monitorId, fingerprint: 'fp-isreject-known-33', expectedFingerprint: 'fp-isreject-known-33',
      source: { kind: 'workshop', wallpaperId: appId },
    });
    expect(useAppStore.getState().pendingUntrustedApplication?.probeParked).toBeUndefined(); // known-app park, not probe
    expect(calls().some(([cmd]) => cmd === 'monitor_apply_wallpaper')).toBe(false);
  });

  it('round-33: an is_trusted REJECTION probe-parks a locally-unknown Application (reject reads as untrusted)', async () => {
    const appId = 'workshop:trust-isreject-probe-33';
    const monitorId = 'M-isreject-probe-33';
    useAppStore.setState({
      monitors: [{ monitorId, userPaused: false, activeSource: { kind: 'photo_api' } } as never],
      wallpapers: [], // locally unknown: probe path
    });
    invokeMock.mockImplementation(async (cmd: string) => {
      if (cmd === 'library_list_wallpapers') return [];
      if (cmd === 'application_fingerprint') return 'fp-isreject-probe-33';
      if (cmd === 'application_is_trusted') throw new Error('is_trusted backend down');
      return responses[cmd] ?? null;
    });
    // Probe twin of the known-app leg: list miss → readable fingerprint →
    // is_trusted REJECTS → treated untrusted → probe-park, no blind apply.
    await expect(useAppStore.getState().applyMonitorSource(monitorId, { kind: 'workshop', wallpaperId: appId }))
      .rejects.toMatchObject({ name: 'CancelledError' });
    expect(calls()).toEqual([
      ['library_list_wallpapers', undefined],
      ['application_fingerprint', { wallpaperId: appId }],
      ['application_is_trusted', { wallpaperId: appId }],
    ]);
    expect(useAppStore.getState().pendingUntrustedApplication).toMatchObject({
      wallpaperId: appId, monitorId, fingerprint: 'fp-isreject-probe-33', expectedFingerprint: 'fp-isreject-probe-33',
      source: { kind: 'workshop', wallpaperId: appId }, probeParked: true,
    });
    expect(calls().some(([cmd]) => cmd === 'monitor_apply_wallpaper')).toBe(false);
  });

  it('round-33: a confirm-recheck is_trusted REJECTION fails CLOSED (no shortcut — the set_trusted write still runs)', async () => {
    const appId = 'workshop:trust-isreject-confirm-33';
    const monitorId = 'M-isreject-confirm-33';
    useAppStore.setState({
      monitors: [{ monitorId, userPaused: false, activeSource: { kind: 'photo_api' } } as never],
      wallpapers: [{ wallpaperId: appId, title: 'Reject Confirm App', type: 'application', userProperties: {}, adjustments: {} } as never],
      pendingUntrustedApplication: {
        wallpaperId: appId, monitorId, source: { kind: 'workshop', wallpaperId: appId },
        fingerprint: 'fp-recheck-reject-33', expectedFingerprint: 'fp-recheck-reject-33',
      } as never,
    });
    let trusted = false;
    let recheckRejected = false;
    invokeMock.mockImplementation(async (cmd: string) => {
      if (cmd === 'application_is_trusted') {
        // Only the FIRST read (confirm's recheck) rejects; reads after a
        // recorded trust succeed, so the replay's own gate can pass.
        if (!recheckRejected) { recheckRejected = true; throw new Error('is_trusted backend down'); }
        return trusted;
      }
      if (cmd === 'application_fingerprint') return 'fp-recheck-reject-33';
      if (cmd === 'application_set_trusted') { trusted = true; return null; }
      if (cmd === 'monitors_list') return [{ monitorId, userPaused: false, activeSource: { kind: 'workshop', wallpaperId: appId }, activeWallpaperId: appId }];
      return responses[cmd] ?? null;
    });
    await useAppStore.getState().confirmApplicationTrust(appId);
    // Fail-closed pin: the reject read as NOT trusted, so confirm could
    // not take the already-trusted shortcut — it recorded trust bound to
    // the parked fingerprint first, then replayed. A fail-open catch
    // (trusted=true on reject) would shortcut on the matching
    // fingerprint and never write.
    expect(calls()).toContainEqual(['application_set_trusted', { wallpaperId: appId, expectedFingerprint: 'fp-recheck-reject-33' }]);
    expect(calls().filter(([cmd]) => cmd === 'application_set_trusted')).toHaveLength(1);
    expect(calls()).toContainEqual(['monitor_apply_wallpaper', { monitorId, source: { kind: 'workshop', wallpaperId: appId } }]);
    expect(useAppStore.getState().pendingUntrustedApplication).toBeNull();
    expect(useAppStore.getState().monitors[0].activeSource).toEqual({ kind: 'workshop', wallpaperId: appId });
  });

  it('round-33: a set_trusted ATOMIC changed-since refusal takes the REFRESH path (refreshed fingerprint, not the stale generic restore)', async () => {
    const appId = 'workshop:trust-atomic-changed-33';
    const monitorId = 'M-atomic-changed-33';
    useAppStore.setState({
      monitors: [{ monitorId, userPaused: false, activeSource: { kind: 'photo_api' } } as never],
      pendingUntrustedApplication: {
        wallpaperId: appId, monitorId, source: { kind: 'workshop', wallpaperId: appId },
        fingerprint: 'fp-old-atomic-33', expectedFingerprint: 'fp-old-atomic-33',
      } as never,
    });
    invokeMock.mockImplementation(async (cmd: string) => {
      // Not trusted (no shortcut leg): the bytes swap lands right at the
      // write, so the BACKEND's atomic refusal is what throws changed-
      // since — distinct from the shortcut-mismatch legs above where
      // set_trusted is never reached.
      if (cmd === 'application_is_trusted') return false;
      if (cmd === 'application_fingerprint') return 'fp-new-atomic-33';
      if (cmd === 'application_set_trusted') throw new Error('The Application executable changed since it was reviewed; refusing to trust it');
      return responses[cmd] ?? null;
    });
    await expect(useAppStore.getState().confirmApplicationTrust(appId)).rejects.toThrow(/changed since it was reviewed/);
    // The refused write went out bound to the OLD reviewed fingerprint…
    expect(calls()).toContainEqual(['application_set_trusted', { wallpaperId: appId, expectedFingerprint: 'fp-old-atomic-33' }]);
    // …and the restore REFRESHED both fingerprint fields to the current
    // bytes (the changed-since branch), NOT the generic restore that
    // would re-surface the stale fp-old a retry could only mismatch on.
    expect(useAppStore.getState().pendingUntrustedApplication).toMatchObject({
      wallpaperId: appId, monitorId, fingerprint: 'fp-new-atomic-33', expectedFingerprint: 'fp-new-atomic-33',
    });
    expect(useAppStore.getState().pendingUntrustedApplication?.fingerprint).not.toBe('fp-old-atomic-33');
    expect(useAppStore.getState().pendingUntrustedApplication?.source).toEqual({ kind: 'workshop', wallpaperId: appId });
    // Exactly one fingerprint read: the refresh re-read (trusted=false
    // meant no shortcut compare read preceded it).
    expect(calls().filter(([cmd]) => cmd === 'application_fingerprint')).toHaveLength(1);
    expect(calls().some(([cmd]) => cmd === 'monitor_apply_wallpaper')).toBe(false);
  });

  it('round-33: concurrent confirmApplicationTrust for the SAME pending shares one run (one write, one replay)', async () => {
    const appId = 'workshop:trust-conc-same-33';
    const monitorId = 'M-conc-same-33';
    useAppStore.setState({
      monitors: [{ monitorId, userPaused: false, activeSource: { kind: 'photo_api' } } as never],
      wallpapers: [{ wallpaperId: appId, title: 'Concurrent Same App', type: 'application', userProperties: {}, adjustments: {} } as never],
      pendingUntrustedApplication: {
        wallpaperId: appId, monitorId, source: { kind: 'workshop', wallpaperId: appId },
        fingerprint: 'fp-conc-same-33', expectedFingerprint: 'fp-conc-same-33',
      } as never,
    });
    let trusted = false;
    let releaseRecheck!: () => void;
    const recheckGate = new Promise<void>((resolve) => { releaseRecheck = resolve; });
    let gateArmed = true;
    invokeMock.mockImplementation(async (cmd: string) => {
      if (cmd === 'application_is_trusted') {
        if (gateArmed) { gateArmed = false; await recheckGate; }
        return trusted;
      }
      if (cmd === 'application_fingerprint') return 'fp-conc-same-33';
      if (cmd === 'application_set_trusted') { trusted = true; return null; }
      if (cmd === 'monitors_list') return [{ monitorId, userPaused: false, activeSource: { kind: 'workshop', wallpaperId: appId }, activeWallpaperId: appId }];
      return responses[cmd] ?? null;
    });
    const first = useAppStore.getState().confirmApplicationTrust(appId);
    await vi.waitFor(() => expect(invokeMock.mock.calls.some(([cmd]) => cmd === 'application_is_trusted')).toBe(true));
    expect(useAppStore.getState().pendingUntrustedApplication).toBeNull(); // first run owns (and cleared) the slot
    // Second concurrent call for the same pending: the slot is already
    // cleared, so it must join the in-flight run, not start a second
    // confirm (which would double-write trust / double-replay).
    const second = useAppStore.getState().confirmApplicationTrust(appId);
    releaseRecheck();
    await expect(first).resolves.toBeUndefined();
    await expect(second).resolves.toBeUndefined();
    expect(calls().filter(([cmd]) => cmd === 'application_set_trusted')).toEqual([
      ['application_set_trusted', { wallpaperId: appId, expectedFingerprint: 'fp-conc-same-33' }],
    ]);
    expect(calls().filter(([cmd]) => cmd === 'monitor_apply_wallpaper')).toHaveLength(1);
    expect(calls().filter(([cmd]) => cmd === 'application_is_trusted')).toHaveLength(2); // recheck + replay gate
    expect(useAppStore.getState().pendingUntrustedApplication).toBeNull();
    expect(useAppStore.getState().monitors[0].activeSource).toEqual({ kind: 'workshop', wallpaperId: appId });
  });

  it('round-36 #1: CONCURRENT confirm failure-sharing — second same-pending caller joins the gated failing run; both reject with the SAME error, prompt restored ONCE, retry writes once', async () => {
    const appId = 'workshop:trust-conc-fail36';
    const monitorId = 'M-conc-fail36';
    useAppStore.setState({
      monitors: [{ monitorId, userPaused: false, activeSource: { kind: 'photo_api' } } as never],
      wallpapers: [{ wallpaperId: appId, title: 'Concurrent Fail36 App', type: 'application', userProperties: {}, adjustments: {} } as never],
      pendingUntrustedApplication: {
        wallpaperId: appId, monitorId, source: { kind: 'workshop', wallpaperId: appId },
        fingerprint: 'fp-conc-fail36', expectedFingerprint: 'fp-conc-fail36',
      } as never,
    });
    let trusted = false;
    let failTrust = true;
    let releaseRecheck!: () => void;
    const recheckGate = new Promise<void>((resolve) => { releaseRecheck = resolve; });
    let gateArmed = true;
    invokeMock.mockImplementation(async (cmd: string) => {
      if (cmd === 'application_is_trusted') {
        if (gateArmed) { gateArmed = false; await recheckGate; }
        return trusted;
      }
      if (cmd === 'application_fingerprint') return 'fp-conc-fail36';
      if (cmd === 'application_set_trusted') {
        if (failTrust) throw new Error('trust backend generic refusal (concurrent)');
        trusted = true;
        return null;
      }
      if (cmd === 'monitors_list') return [{ monitorId, userPaused: false, activeSource: { kind: 'workshop', wallpaperId: appId }, activeWallpaperId: appId }];
      return responses[cmd] ?? null;
    });
    const first = useAppStore.getState().confirmApplicationTrust(appId);
    await vi.waitFor(() => expect(invokeMock.mock.calls.some(([cmd]) => cmd === 'application_is_trusted')).toBe(true));
    expect(useAppStore.getState().pendingUntrustedApplication).toBeNull(); // first run owns (and cleared) the slot
    // Second caller for the SAME pending joins the in-flight run: it must
    // share the failure outcome, not start a second confirm attempt.
    const second = useAppStore.getState().confirmApplicationTrust(appId);
    // Capture rejections as values so identity (same error object) is pinned.
    const firstOutcome = first.then(() => null, (e: unknown) => e);
    const secondOutcome = second.then(() => null, (e: unknown) => e);
    releaseRecheck();
    const [firstError, secondError] = await Promise.all([firstOutcome, secondOutcome]);
    expect(firstError).toBeInstanceOf(Error);
    expect((firstError as Error).message).toBe('trust backend generic refusal (concurrent)');
    expect(secondError).toBe(firstError); // same failure object, shared run
    // Exactly ONE set_trusted attempt across both callers before the retry.
    expect(calls().filter(([cmd]) => cmd === 'application_set_trusted')).toEqual([
      ['application_set_trusted', { wallpaperId: appId, expectedFingerprint: 'fp-conc-fail36' }],
    ]);
    expect(calls().some(([cmd]) => cmd === 'monitor_apply_wallpaper')).toBe(false);
    // Prompt restored ONCE (visible again for retry, whole shape intact).
    expect(useAppStore.getState().pendingUntrustedApplication).toMatchObject({
      wallpaperId: appId, monitorId, fingerprint: 'fp-conc-fail36', expectedFingerprint: 'fp-conc-fail36',
    });
    expect(useAppStore.getState().pendingUntrustedApplication?.source).toEqual({ kind: 'workshop', wallpaperId: appId });
    // Retry the restored prompt with the backend now accepting: one more
    // write (second total) and the single replay.
    invokeMock.mockClear();
    failTrust = false;
    await useAppStore.getState().confirmApplicationTrust(appId);
    expect(calls().filter(([cmd]) => cmd === 'application_set_trusted')).toEqual([
      ['application_set_trusted', { wallpaperId: appId, expectedFingerprint: 'fp-conc-fail36' }],
    ]);
    expect(calls().filter(([cmd]) => cmd === 'monitor_apply_wallpaper')).toHaveLength(1);
    expect(useAppStore.getState().pendingUntrustedApplication).toBeNull();
  });

  it('round-33: concurrent confirmApplicationTrust for DIFFERENT ids serializes (B waits for A, then runs its own confirm)', async () => {
    const appA = 'workshop:trust-conc-a-33';
    const appB = 'workshop:trust-conc-b-33';
    const monA = 'M-conc-a-33';
    const monB = 'M-conc-b-33';
    useAppStore.setState({
      monitors: [
        { monitorId: monA, userPaused: false, activeSource: { kind: 'photo_api' } } as never,
        { monitorId: monB, userPaused: false, activeSource: { kind: 'photo_api' } } as never,
      ],
      wallpapers: [
        { wallpaperId: appA, title: 'Concurrent A', type: 'application', userProperties: {}, adjustments: {} } as never,
        { wallpaperId: appB, title: 'Concurrent B', type: 'application', userProperties: {}, adjustments: {} } as never,
      ],
      pendingUntrustedApplication: {
        wallpaperId: appA, monitorId: monA, source: { kind: 'workshop', wallpaperId: appA },
        fingerprint: 'fp-conc-a-33', expectedFingerprint: 'fp-conc-a-33',
      } as never,
    });
    const trustedIds = new Set<string>();
    const orderLog: string[] = [];
    let releaseA!: () => void;
    const gateA = new Promise<void>((resolve) => { releaseA = resolve; });
    let gateArmed = true;
    invokeMock.mockImplementation(async (cmd: string, args?: unknown) => {
      const id = (args as { wallpaperId?: string } | undefined)?.wallpaperId ?? '';
      if (cmd === 'application_is_trusted') {
        if (id === appA && gateArmed) { gateArmed = false; await gateA; }
        return trustedIds.has(id);
      }
      if (cmd === 'application_fingerprint') return id === appA ? 'fp-conc-a-33' : 'fp-conc-b-33';
      if (cmd === 'application_set_trusted') { trustedIds.add(id); orderLog.push(`set:${id}`); return null; }
      if (cmd === 'monitor_apply_wallpaper') {
        const sourceId = (args as { source?: { wallpaperId?: string } } | undefined)?.source?.wallpaperId ?? '';
        orderLog.push(`apply:${sourceId}`);
        return null;
      }
      if (cmd === 'monitors_list') return [
        { monitorId: monA, userPaused: false, activeSource: { kind: 'workshop', wallpaperId: appA }, activeWallpaperId: appA },
        { monitorId: monB, userPaused: false, activeSource: { kind: 'workshop', wallpaperId: appB }, activeWallpaperId: appB },
      ];
      return responses[cmd] ?? null;
    });
    const confirmA = useAppStore.getState().confirmApplicationTrust(appA);
    await vi.waitFor(() => expect(invokeMock.mock.calls.some(([cmd]) => cmd === 'application_is_trusted')).toBe(true));
    // A second pending surfaces while A is mid-confirm (slot was cleared).
    useAppStore.setState({
      pendingUntrustedApplication: {
        wallpaperId: appB, monitorId: monB, source: { kind: 'workshop', wallpaperId: appB },
        fingerprint: 'fp-conc-b-33', expectedFingerprint: 'fp-conc-b-33',
      } as never,
    });
    let bSettled = false;
    const confirmB = useAppStore.getState().confirmApplicationTrust(appB);
    void confirmB.then(() => { bSettled = true; }, () => { bSettled = true; });
    // B must WAIT for the running confirm: no B trust read/write and no
    // settle while A is gated — a parallel-runs mutant would race B's
    // write ahead of A's replay.
    await new Promise((resolve) => setTimeout(resolve, 0));
    await Promise.resolve();
    expect(bSettled).toBe(false);
    expect(orderLog).toEqual([]);
    expect(calls().filter(([, args]) => (args as { wallpaperId?: string } | undefined)?.wallpaperId === appB)).toEqual([]);
    releaseA();
    await expect(confirmA).resolves.toBeUndefined();
    await expect(confirmB).resolves.toBeUndefined();
    expect(bSettled).toBe(true);
    // Serialized, not parallel and not shared: A's write+replay land
    // strictly before B's own write+replay, each bound to its own
    // parked fingerprint.
    expect(orderLog).toEqual([`set:${appA}`, `apply:${appA}`, `set:${appB}`, `apply:${appB}`]);
    expect(calls().filter(([cmd]) => cmd === 'application_set_trusted')).toEqual([
      ['application_set_trusted', { wallpaperId: appA, expectedFingerprint: 'fp-conc-a-33' }],
      ['application_set_trusted', { wallpaperId: appB, expectedFingerprint: 'fp-conc-b-33' }],
    ]);
    expect(useAppStore.getState().pendingUntrustedApplication).toBeNull();
    expect(useAppStore.getState().monitors.find((m) => m.monitorId === monA)?.activeSource).toEqual({ kind: 'workshop', wallpaperId: appA });
    expect(useAppStore.getState().monitors.find((m) => m.monitorId === monB)?.activeSource).toEqual({ kind: 'workshop', wallpaperId: appB });
  });

  it.each([
    ['rotateNextPhoto', ['M1'], 'photo_rotate_next', { monitorId: 'M1' }],
    ['setPhotoFilter', ['albums', true], 'photo_set_filter', { mode: 'albums', featuredOnly: true }],
    ['setPhotoFavorite', ['p1', true], 'photo_set_favorite', { photoId: 'p1', favorite: true }],
    ['applyFavoritePhoto', ['M1', 'p1'], 'photo_apply_favorite', { monitorId: 'M1', photoId: 'p1' }],
    ['blacklistAndSkipPhoto', ['p1'], 'photo_blacklist_and_skip', { photoId: 'p1' }],
    ['setCacheLimit', [500], 'photo_set_cache_limit', { maxBytes: 500 }],
    ['clearPhotoCache', [], 'photo_clear_cache', undefined],
    ['resetPhotoHistory', ['a'], 'photo_reset_history', { albumSlug: 'a' }],
  ] as const)('%s refreshes the photo status after its command', async (action, args, cmd, expectedArgs) => {
    const fn = useAppStore.getState()[action] as (...a: unknown[]) => Promise<unknown>;
    await fn(...args);
    // The action's own command first, then the photo-status refresh that
    // brings the queue/history/cache counters back in sync.
    expect(calls()).toEqual([[cmd, expectedArgs], ['photo_get_status', undefined]]);
  });

  it('round-31 #28: toggleAlbum flips the CANONICAL row for a non-canonical (URL) spelling and refreshes photo status', async () => {
    const cape = { albumSlug: 'cape-horn-11-7', displayName: 'Cape Horn', albumUrl: '', isEnabled: true, addedAt: 1 };
    const bald = { albumSlug: 'bald-mountain-11-1', displayName: 'Bald Mountain', albumUrl: '', isEnabled: true, addedAt: 2 };
    useAppStore.setState({ savedAlbums: [cape, bald] as never, photoStatus: status as never });
    // Sentinel status: historyCount only changes if the post-toggle
    // photo_get_status refresh actually lands.
    responses.photo_get_status = { ...status, historyCount: 777 };
    const urlSpelling = 'https://iantruongphotography.com/album/CAPE-HORN-11-7/';
    await useAppStore.getState().toggleAlbum(urlSpelling, false);
    // The invoke carries the caller's spelling verbatim (the backend
    // canonicalizes), but the LOCAL flip must match by canonical slug.
    expect(calls()[0]).toEqual(['photo_toggle_album', { albumSlug: urlSpelling, enabled: false }]);
    const albums = useAppStore.getState().savedAlbums;
    expect(albums.find((a) => a.albumSlug === 'cape-horn-11-7')?.isEnabled).toBe(false);
    expect(albums.find((a) => a.albumSlug === 'bald-mountain-11-1')?.isEnabled).toBe(true);
    // Status refreshed after the toggle (not just the invoke).
    expect(calls().map(([cmd]) => cmd)).toEqual(['photo_toggle_album', 'photo_get_status']);
    expect(useAppStore.getState().photoStatus?.historyCount).toBe(777);
  });

  it('round-39 #1: addAlbum lands the refreshed photo status (sentinel) after its command — the updater-window refill emit cannot be relied on', async () => {
    const staleStatus = { ...status, cachedBytes: 111001, historyCount: 111002 };
    const landedStatus = { ...status, cachedBytes: 222001, historyCount: 222002 };
    const freshAlbum = { albumSlug: 'fresh-album-39', displayName: 'Fresh Album 39', albumUrl: '', isEnabled: true, addedAt: 39 };
    responses.photo_add_album = freshAlbum;
    responses.photo_get_status = landedStatus;
    useAppStore.setState({ photoStatus: staleStatus as never, savedAlbums: [] });
    await useAppStore.getState().addAlbum('fresh-album-39', 'Fresh Album 39');
    // Command first, then the status refresh — and the DISTINCT landed
    // counters replaced the stale seed (no refill event was delivered).
    expect(calls()).toEqual([
      ['photo_add_album', { urlOrSlug: 'fresh-album-39', displayName: 'Fresh Album 39' }],
      ['photo_get_status', undefined],
    ]);
    expect(useAppStore.getState().photoStatus).toEqual(landedStatus);
    expect(useAppStore.getState().photoStatus?.cachedBytes).toBe(222001);
    expect(useAppStore.getState().photoStatus?.cachedBytes).not.toBe(staleStatus.cachedBytes);
    expect(useAppStore.getState().photoStatus?.historyCount).toBe(222002);
    expect(useAppStore.getState().savedAlbums).toEqual([freshAlbum]);
  });

  it('round-39 #1: removeAlbum lands the refreshed photo status (sentinel) after its command', async () => {
    const staleStatus = { ...status, cachedBytes: 111101, historyCount: 111102 };
    const landedStatus = { ...status, cachedBytes: 222101, historyCount: 222102 };
    const doomed = { albumSlug: 'remove-album-39', displayName: 'Remove Album 39', albumUrl: '', isEnabled: true, addedAt: 40 };
    responses.photo_get_status = landedStatus;
    useAppStore.setState({ photoStatus: staleStatus as never, savedAlbums: [doomed] as never });
    await useAppStore.getState().removeAlbum('remove-album-39');
    expect(calls()).toEqual([
      ['photo_remove_album', { albumSlug: 'remove-album-39' }],
      ['photo_get_status', undefined],
    ]);
    expect(useAppStore.getState().photoStatus).toEqual(landedStatus);
    expect(useAppStore.getState().photoStatus?.cachedBytes).toBe(222101);
    expect(useAppStore.getState().photoStatus?.cachedBytes).not.toBe(staleStatus.cachedBytes);
    expect(useAppStore.getState().photoStatus?.historyCount).toBe(222102);
    expect(useAppStore.getState().savedAlbums).toEqual([]);
  });

  it('round-39 #1: addAlbum refresh STALE-window guard — a fresher live status landing during the refresh flight is not overwritten by the stale snapshot', async () => {
    const staleSeed = { ...status, cachedBytes: 333001 };
    const staleRefresh = { ...status, cachedBytes: 333002 };
    const fresherStatus = { ...status, cachedBytes: 333003 };
    const windowAlbum = { albumSlug: 'window-album-39', displayName: 'Window Album 39', albumUrl: '', isEnabled: true, addedAt: 41 };
    useAppStore.setState({ photoStatus: staleSeed as never, savedAlbums: [] });
    let releaseStale!: (value: unknown) => void;
    const staleGate = new Promise<unknown>((resolve) => { releaseStale = resolve; });
    let statusReads = 0;
    invokeMock.mockImplementation(async (cmd: string) => {
      if (cmd === 'photo_add_album') return windowAlbum;
      if (cmd === 'photo_get_status') {
        statusReads += 1;
        if (statusReads === 1) return staleGate; // addAlbum's own refresh, held
        return fresherStatus; // refreshLive's read
      }
      return responses[cmd] ?? null;
    });
    const adding = useAppStore.getState().addAlbum('window-album-39', 'Window Album 39');
    await vi.waitFor(() => expect(statusReads).toBe(1));
    // A fresher live status LANDS during the refresh flight (the updater
    // window: no refill emit for the add itself, but a live landing owns
    // the slice): refreshLive bumps the landed epoch + photo seq.
    await useAppStore.getState().refreshLive();
    expect(useAppStore.getState().photoStatus).toEqual(fresherStatus);
    // The stale refresh snapshot now resolves: its seq is no longer the
    // latest photoStatusSeq, so it must be discarded wholesale.
    releaseStale(staleRefresh);
    await adding;
    expect(useAppStore.getState().photoStatus).toEqual(fresherStatus);
    expect(useAppStore.getState().photoStatus?.cachedBytes).toBe(333003);
    expect(useAppStore.getState().photoStatus?.cachedBytes).not.toBe(staleRefresh.cachedBytes);
    expect(useAppStore.getState().savedAlbums).toEqual([windowAlbum]);
  });

  it('round-31 #29: setCacheLimit success mirrors the limit into local settings + refreshes status (in order)', async () => {
    const MB = 1024 * 1024;
    useAppStore.setState({
      settings: { maxPhotoCacheBytes: 100 * MB, transitionType: 'crossfade' } as never,
      photoStatus: status as never,
    });
    responses.photo_get_status = { ...status, maxCacheBytes: 200 * MB, historyCount: 9 };
    await useAppStore.getState().setCacheLimit(200 * MB);
    expect(calls()).toEqual([
      ['photo_set_cache_limit', { maxBytes: 200 * MB }],
      ['photo_get_status', undefined],
    ]);
    // Mirror landed locally (other settings fields untouched) …
    expect(useAppStore.getState().settings?.maxPhotoCacheBytes).toBe(200 * MB);
    expect(useAppStore.getState().settings?.transitionType).toBe('crossfade');
    // …and the status refresh landed the backend counters.
    expect(useAppStore.getState().photoStatus?.maxCacheBytes).toBe(200 * MB);
    expect(useAppStore.getState().photoStatus?.historyCount).toBe(9);
  });

  it('round-31 #29: setCacheLimit error converges settings+status from the backend, then surfaces the ORIGINAL error', async () => {
    const MB = 1024 * 1024;
    useAppStore.setState({
      settings: { maxPhotoCacheBytes: 100 * MB, transitionType: 'crossfade' } as never,
      photoStatus: status as never,
    });
    invokeMock.mockImplementation(async (cmd: string) => {
      if (cmd === 'photo_set_cache_limit') throw new Error('eviction exploded');
      if (cmd === 'photo_get_status') return { ...status, maxCacheBytes: 300 * MB, historyCount: 5 };
      if (cmd === 'settings_get') return { maxPhotoCacheBytes: 300 * MB, transitionType: 'crossfade' };
      return responses[cmd] ?? null;
    });
    // The backend commits the limit BEFORE the failing eviction step, so
    // the error must still surface — never swallowed into a false success.
    await expect(useAppStore.getState().setCacheLimit(300 * MB)).rejects.toThrow('eviction exploded');
    // Converge order: status refresh first, then the settings re-read.
    expect(calls().map(([cmd]) => cmd)).toEqual(['photo_set_cache_limit', 'photo_get_status', 'settings_get']);
    expect(useAppStore.getState().settings?.maxPhotoCacheBytes).toBe(300 * MB);
    expect(useAppStore.getState().photoStatus?.maxCacheBytes).toBe(300 * MB);
    expect(useAppStore.getState().photoStatus?.historyCount).toBe(5);
  });

  it('round-31 #29: concurrent setCacheLimit calls serialize backend invokes in call order (second waits for first)', async () => {
    const MB = 1024 * 1024;
    useAppStore.setState({
      settings: { maxPhotoCacheBytes: 100 * MB, transitionType: 'crossfade' } as never,
      photoStatus: status as never,
    });
    const backendOrder: number[] = [];
    let releaseFirst!: () => void;
    const firstGate = new Promise<void>((resolve) => { releaseFirst = resolve; });
    invokeMock.mockImplementation(async (cmd: string, args?: unknown) => {
      if (cmd === 'photo_set_cache_limit') {
        backendOrder.push((args as { maxBytes: number }).maxBytes);
        if (backendOrder.length === 1) await firstGate;
        return null;
      }
      return responses[cmd] ?? null;
    });
    const first = useAppStore.getState().setCacheLimit(200 * MB);
    const second = useAppStore.getState().setCacheLimit(400 * MB);
    await vi.waitFor(() => expect(backendOrder).toEqual([200 * MB]));
    // Let microtasks/macrotasks run: the second invoke must still be
    // serialized behind the gated first call (an unserialized second call
    // would have recorded 400MB by now).
    await new Promise((resolve) => setTimeout(resolve, 0));
    expect(backendOrder).toEqual([200 * MB]);
    releaseFirst();
    await Promise.all([first, second]);
    expect(backendOrder).toEqual([200 * MB, 400 * MB]);
    // Each call's mirror+refresh completed before the next invoke started.
    expect(calls().filter(([cmd]) => cmd === 'photo_set_cache_limit' || cmd === 'photo_get_status').map(([cmd, args]) =>
      cmd === 'photo_set_cache_limit' ? (args as { maxBytes: number }).maxBytes : 'status'))
      .toEqual([200 * MB, 'status', 400 * MB, 'status']);
    expect(useAppStore.getState().settings?.maxPhotoCacheBytes).toBe(400 * MB);
  });

  it('round-36 #6a: setCacheLimit SUCCESS with a settings write in flight — mirror SKIPPED, deferred converge lands the backend-final value after the write settles', async () => {
    const MB = 1024 * 1024;
    useAppStore.setState({
      settings: { maxPhotoCacheBytes: 100 * MB, transitionType: 'crossfade', fpsCap: 30 } as never,
      photoStatus: status as never,
    });
    let backend: Record<string, unknown> = { maxPhotoCacheBytes: 100 * MB, transitionType: 'crossfade', fpsCap: 30 };
    let releaseWrite!: () => void;
    const writeGate = new Promise<void>((resolve) => { releaseWrite = resolve; });
    let releaseCache!: () => void;
    const cacheGate = new Promise<void>((resolve) => { releaseCache = resolve; });
    let updates = 0;
    let cacheStarted = false;
    let reads = 0;
    invokeMock.mockImplementation(async (cmd: string) => {
      if (cmd === 'settings_update') {
        updates += 1;
        if (updates === 1) { await writeGate; backend = { ...backend, fpsCap: 60 }; }
        return null;
      }
      if (cmd === 'photo_set_cache_limit') {
        cacheStarted = true;
        await cacheGate;
        backend = { ...backend, maxPhotoCacheBytes: 200 * MB }; // backend commits before returning
        return null;
      }
      if (cmd === 'settings_get') { reads += 1; return { ...backend }; }
      if (cmd === 'photo_get_status') return { ...status, maxCacheBytes: 200 * MB };
      return responses[cmd] ?? null;
    });
    const write = useAppStore.getState().updateSettings({ fpsCap: 60 } as never);
    await vi.waitFor(() => expect(updates).toBe(1));
    const cachePromise = useAppStore.getState().setCacheLimit(200 * MB);
    await vi.waitFor(() => expect(cacheStarted).toBe(true));
    releaseCache();
    await cachePromise;
    // Mirror SKIPPED while the write owns the settings: the local cache
    // field is still the pre-commit 100MB under the write's optimistic
    // fpsCap — a blind mirror would have patched 200MB over it now (and
    // the write's later re-read/rollback could have republished the
    // pre-commit limit over that mirror). No converge read ran yet.
    expect(useAppStore.getState().settings).toMatchObject({ fpsCap: 60, maxPhotoCacheBytes: 100 * MB });
    expect(reads).toBe(0);
    // The write settles (its verify read publishes the backend snapshot
    // {fps60, 200MB}); the DEFERRED converge then re-reads afresh and
    // lands the same backend-final value — never the stale 100MB.
    releaseWrite();
    await write;
    await vi.waitFor(() => expect(reads).toBe(2));
    await vi.waitFor(() => expect(useAppStore.getState().settings?.maxPhotoCacheBytes).toBe(200 * MB));
    expect(useAppStore.getState().settings).toMatchObject({ fpsCap: 60, maxPhotoCacheBytes: 200 * MB, transitionType: 'crossfade' });
    expect(reads).toBe(2); // write verify + deferred converge re-read
  });

  it('round-36 #6b: DEFERRED converge RETRY — cache-limit error during a settings write defers; first retry read fails transiently, the requeued retry converges to the backend-final settings', async () => {
    const MB = 1024 * 1024;
    useAppStore.setState({
      settings: { maxPhotoCacheBytes: 100 * MB, transitionType: 'crossfade', fpsCap: 30 } as never,
      photoStatus: status as never,
    });
    let backend: Record<string, unknown> = { maxPhotoCacheBytes: 100 * MB, transitionType: 'crossfade', fpsCap: 30 };
    let releaseWrite!: () => void;
    const writeGate = new Promise<void>((resolve) => { releaseWrite = resolve; });
    let updates = 0;
    let reads = 0;
    invokeMock.mockImplementation(async (cmd: string) => {
      if (cmd === 'settings_update') {
        updates += 1;
        if (updates === 1) { await writeGate; backend = { ...backend, fpsCap: 60 }; }
        return null;
      }
      if (cmd === 'photo_set_cache_limit') {
        backend = { ...backend, maxPhotoCacheBytes: 200 * MB }; // committed BEFORE the failing eviction
        throw new Error('eviction exploded during write');
      }
      if (cmd === 'settings_get') {
        reads += 1;
        // Read 1 = the write's verify snapshot (predates the cache commit:
        // stale 100MB limit, distinct marker). Read 2 = deferred converge
        // pass 1 (transient failure → requeue). Read 3 = retry pass 2
        // (backend-final).
        if (reads === 1) return { maxPhotoCacheBytes: 100 * MB, transitionType: 'write-read', fpsCap: 60 };
        if (reads === 2) throw new Error('converge read transiently down');
        return { ...backend };
      }
      if (cmd === 'photo_get_status') return { ...status, maxCacheBytes: 200 * MB };
      return responses[cmd] ?? null;
    });
    const write = useAppStore.getState().updateSettings({ fpsCap: 60 } as never);
    await vi.waitFor(() => expect(updates).toBe(1));
    // The ORIGINAL cache error surfaces while the write is still in
    // flight; the converge is deferred (no read yet, local limit stale).
    await expect(useAppStore.getState().setCacheLimit(200 * MB)).rejects.toThrow('eviction exploded during write');
    expect(useAppStore.getState().settings).toMatchObject({ fpsCap: 60, maxPhotoCacheBytes: 100 * MB });
    expect(reads).toBe(0);
    releaseWrite();
    await write;
    // The write's stale verify snapshot stands momentarily (100MB limit).
    expect(useAppStore.getState().settings).toMatchObject({ fpsCap: 60, maxPhotoCacheBytes: 100 * MB, transitionType: 'write-read' });
    // Deferred retry: pass 1 read fails and requeues; pass 2 converges to
    // the backend-final settings (200MB, crossfade) — a dropped-once
    // converge would strand the stale write-read snapshot forever.
    await vi.waitFor(() => expect(useAppStore.getState().settings?.maxPhotoCacheBytes).toBe(200 * MB));
    expect(reads).toBe(3);
    expect(useAppStore.getState().settings).toMatchObject({ fpsCap: 60, maxPhotoCacheBytes: 200 * MB, transitionType: 'crossfade' });
  });

  it('round-38 #4: DEFERRED converge BOUND — a PERMANENT settings_get failure stops after the bounded requeued passes (no forever loop)', async () => {
    const MB = 1024 * 1024;
    useAppStore.setState({
      settings: { maxPhotoCacheBytes: 100 * MB, transitionType: 'crossfade', fpsCap: 30 } as never,
      photoStatus: status as never,
    });
    let backend: Record<string, unknown> = { maxPhotoCacheBytes: 100 * MB, transitionType: 'crossfade', fpsCap: 30 };
    let releaseWrite!: () => void;
    const writeGate = new Promise<void>((resolve) => { releaseWrite = resolve; });
    let updates = 0;
    let reads = 0;
    invokeMock.mockImplementation(async (cmd: string) => {
      if (cmd === 'settings_update') {
        updates += 1;
        if (updates === 1) { await writeGate; backend = { ...backend, fpsCap: 60 }; }
        return null;
      }
      if (cmd === 'photo_set_cache_limit') {
        backend = { ...backend, maxPhotoCacheBytes: 200 * MB }; // committed BEFORE the failing eviction
        throw new Error('eviction exploded during write');
      }
      if (cmd === 'settings_get') {
        reads += 1;
        // Read 1 = the write's own verify snapshot (succeeds, predates the
        // cache commit). EVERY converge read after it fails PERMANENTLY —
        // the bounded retry chain must stop instead of re-reading forever.
        if (reads === 1) return { maxPhotoCacheBytes: 100 * MB, transitionType: 'write-read', fpsCap: 60 };
        throw new Error('settings_get permanently down');
      }
      if (cmd === 'photo_get_status') return { ...status, maxCacheBytes: 200 * MB };
      return responses[cmd] ?? null;
    });
    const write = useAppStore.getState().updateSettings({ fpsCap: 60 } as never);
    await vi.waitFor(() => expect(updates).toBe(1));
    await expect(useAppStore.getState().setCacheLimit(200 * MB)).rejects.toThrow('eviction exploded during write');
    expect(reads).toBe(0); // converge deferred behind the in-flight write
    releaseWrite();
    await write;
    // 1 write-verify read + exactly 5 bounded converge passes (requeued
    // passes 1..5; the 5th consecutive requeue drops the pending flag).
    // A forever-loop mutant keeps invoking settings_get past this count
    // (and/or never reaches a stable total), so the waitFor below plus the
    // stability pin after it are the bound proof.
    await vi.waitFor(() => expect(reads).toBe(6), { timeout: 10000 });
    // The converged value never landed: the write's stale snapshot stands.
    expect(useAppStore.getState().settings).toMatchObject({ fpsCap: 60, maxPhotoCacheBytes: 100 * MB, transitionType: 'write-read' });
    // No forever loop: after the bound, timer advancement alone (well past
    // the final backoff delays) fires NO further settings_get invokes.
    const readsAtBound = reads;
    await new Promise((resolve) => { setTimeout(resolve, 400); });
    expect(reads).toBe(readsAtBound);
    expect(calls().filter(([cmd]) => cmd === 'settings_get')).toHaveLength(readsAtBound);
  });

  it('best-effort refresh failure: photo_get_status rejecting AFTER a landed mutation does not reject the rotate wrapper (and rotate never re-executes)', async () => {
    // refreshPhotoStatusBestEffort (useAppStore.ts): the mutation already
    // succeeded, so a failing status refresh must be swallowed — rejecting
    // here would make callers retry and rotate TWICE.
    invokeMock.mockImplementation(async (cmd: string) => {
      if (cmd === 'photo_get_status') throw new Error('status backend down');
      return responses[cmd] ?? null;
    });
    await expect(useAppStore.getState().rotateNextPhoto('M1')).resolves.toBeUndefined();
    // Exactly one rotate, exactly one (failed) refresh attempt — no retry
    // of either, so the photo advances once, not twice.
    expect(calls()).toEqual([
      ['photo_rotate_next', { monitorId: 'M1' }],
      ['photo_get_status', undefined],
    ]);
  });

  it('PropertyInspector local updates do not invoke the backend', () => {
    useAppStore.setState({ wallpapers: [{ wallpaperId: 'w', userProperties: {}, adjustments: {} } as never] });
    useAppStore.getState().setLocalWallpaperProperty('w', 'k', true);
    expect(useAppStore.getState().wallpapers[0].userProperties).toEqual({ k: true });
    expect(invokeMock).not.toHaveBeenCalled();
  });

  it('loads saved albums and presets from the backend in refreshAll', async () => {
    const album = { albumSlug: 'cape-horn-11-7', displayName: 'Cape Horn', albumUrl: '', isEnabled: true, addedAt: 1 };
    const preset = { presetId: 'p1', wallpaperId: 'workshop:1', name: 'Night', properties: {}, adjustments: {} };
    responses.photo_list_albums = [album];
    responses.wallpaper_list_presets = { 'workshop:1': [preset] };
    try {
      await useAppStore.getState().refreshAll();
      expect(useAppStore.getState().savedAlbums).toEqual([album]);
      expect(useAppStore.getState().presetsByWallpaper['workshop:1']).toEqual([preset]);
      expect(useAppStore.getState().loaded).toBe(true);
    } finally {
      delete responses.photo_list_albums;
      delete responses.wallpaper_list_presets;
    }
  });

  it('moves albums kept only in localStorage into the backend once', async () => {
    const local = { albumSlug: 'old-album-1', displayName: 'Old', albumUrl: '', isEnabled: false, addedAt: 1 };
    localStorage.setItem('truongpaper.savedAlbums', JSON.stringify([local]));
    responses.photo_list_albums = [];
    try {
      await useAppStore.getState().refreshAll();
      await vi.waitFor(() => expect(localStorage.getItem('truongpaper.savedAlbums')).toBeNull());
      expect(calls()).toContainEqual(['photo_add_album', { urlOrSlug: 'old-album-1', displayName: 'Old' }]);
      expect(calls()).toContainEqual(['photo_toggle_album', { albumSlug: 'old-album-1', enabled: false }]);
      // A second refresh does not import again.
      invokeMock.mockClear();
      await useAppStore.getState().refreshAll();
      expect(calls().some(([cmd]) => cmd === 'photo_add_album')).toBe(false);
      // Flag-gate isolation: re-seed the legacy key WITH the migrated flag
      // set — key-removal alone must not be what suppresses the import;
      // the backendListsMigrated gate itself must short-circuit it.
      expect(localStorage.getItem('truongpaper.backendListsMigrated')).not.toBeNull();
      localStorage.setItem('truongpaper.savedAlbums', JSON.stringify([local]));
      invokeMock.mockClear();
      await useAppStore.getState().refreshAll();
      expect(calls().some(([cmd]) => cmd === 'photo_add_album')).toBe(false);
    } finally {
      delete responses.photo_list_albums;
    }
  });

  it('keeps the old albums for the next launch when the import fails', async () => {
    localStorage.setItem('truongpaper.savedAlbums', JSON.stringify([{ albumSlug: 'old-album-1', displayName: 'Old' }]));
    responses.photo_list_albums = [];
    invokeMock.mockImplementation(async (cmd: string) => {
      if (cmd === 'photo_add_album') throw new Error('offline');
      return responses[cmd] ?? null;
    });
    try {
      await useAppStore.getState().refreshAll();
      await vi.waitFor(() => expect(calls().some(([cmd]) => cmd === 'photo_add_album')).toBe(true));
      await Promise.resolve();
      expect(localStorage.getItem('truongpaper.savedAlbums')).not.toBeNull();
      // The migrated flag must stay UNSET after a failed import: setting it
      // would suppress the retry on the next launch and strand the legacy
      // albums in localStorage forever.
      expect(localStorage.getItem('truongpaper.backendListsMigrated')).toBeNull();
    } finally {
      delete responses.photo_list_albums;
    }
  });

  it('disabled-album migration RETRY: a failed disable toggle is re-run next launch even though the backend now has the album enabled', async () => {
    const legacy = { albumSlug: 'old-disabled-album', displayName: 'Old Disabled', albumUrl: '', isEnabled: false, addedAt: 1 };
    localStorage.setItem('truongpaper.savedAlbums', JSON.stringify([legacy]));
    responses.photo_list_albums = [];
    let toggleCalls = 0;
    invokeMock.mockImplementation(async (cmd: string) => {
      if (cmd === 'photo_toggle_album') {
        toggleCalls += 1;
        if (toggleCalls === 1) throw new Error('offline during toggle');
        return null;
      }
      if (cmd === 'photo_add_album') return { ...legacy, isEnabled: true, addedAt: 5 };
      return responses[cmd] ?? null;
    });
    try {
      // First launch: add lands (backend copy enabled), disable toggle fails.
      await useAppStore.getState().refreshAll();
      await vi.waitFor(() => expect(toggleCalls).toBe(1));
      // Let the failed migration settle (single-flight cleared) before the
      // simulated relaunch, or the second refresh would join the same run:
      // a macrotask turn drains every queued microtask of the failed run.
      await new Promise((r) => setTimeout(r, 0));
      expect(localStorage.getItem('truongpaper.savedAlbums')).not.toBeNull();
      expect(localStorage.getItem('truongpaper.backendListsMigrated')).toBeNull();
      expect(calls().filter(([cmd]) => cmd === 'photo_add_album')).toHaveLength(1);
      // Relaunch: the backend now HAS the album, still enabled. The legacy
      // record is disabled, so the retry set re-includes it: add + toggle
      // run again instead of the flag being written over an enabled album.
      responses.photo_list_albums = [{ ...legacy, isEnabled: true, addedAt: 5 }];
      invokeMock.mockClear();
      await useAppStore.getState().refreshAll();
      await vi.waitFor(() => expect(localStorage.getItem('truongpaper.backendListsMigrated')).not.toBeNull());
      expect(toggleCalls).toBe(2);
      expect(calls().filter(([cmd]) => cmd === 'photo_add_album')).toEqual([
        ['photo_add_album', { urlOrSlug: 'old-disabled-album', displayName: 'Old Disabled' }],
      ]);
      expect(calls().filter(([cmd]) => cmd === 'photo_toggle_album')).toEqual([
        ['photo_toggle_album', { albumSlug: 'old-disabled-album', enabled: false }],
      ]);
      await vi.waitFor(() => expect(localStorage.getItem('truongpaper.savedAlbums')).toBeNull());
    } finally {
      delete responses.photo_list_albums;
    }
  });

  it('round-34: migration user REMOVE during the gated add — the ack re-removes (no backend/local resurrection)', async () => {
    const slug = 'mig-remove-during-add-34a';
    const backend = new Map<string, { albumSlug: string; displayName: string; albumUrl: string; isEnabled: boolean; addedAt: number }>();
    let releaseAdd!: () => void;
    const addGate = new Promise<void>((resolve) => { releaseAdd = resolve; });
    let addStarted = false;
    invokeMock.mockImplementation(async (cmd: string, args?: never) => {
      const a = (args ?? {}) as { urlOrSlug?: string; displayName?: string; albumSlug?: string; enabled?: boolean };
      if (cmd === 'photo_list_albums') return [...backend.values()];
      if (cmd === 'photo_add_album') {
        // Commit-at-call (the real backend row lands before the invoke
        // resolves): the enabled row EXISTS backend-side while its ack
        // is still gated.
        backend.set(a.urlOrSlug!, { albumSlug: a.urlOrSlug!, displayName: a.displayName ?? a.urlOrSlug!, albumUrl: '', isEnabled: true, addedAt: 5 });
        addStarted = true;
        await addGate;
        return backend.get(a.urlOrSlug!) ?? null;
      }
      if (cmd === 'photo_remove_album') { backend.delete(a.albumSlug!); return null; }
      if (cmd === 'photo_toggle_album') {
        const row = backend.get(a.albumSlug!);
        if (row) row.isEnabled = a.enabled!;
        return null;
      }
      return responses[cmd] ?? null;
    });
    localStorage.setItem('truongpaper.savedAlbums', JSON.stringify([{ albumSlug: slug, displayName: 'Remove During Add', albumUrl: '', isEnabled: true, addedAt: 1 }]));
    await useAppStore.getState().refreshAll();
    await vi.waitFor(() => expect(addStarted).toBe(true));
    expect(backend.get(slug)?.isEnabled).toBe(true); // committed, ack still gated
    // The user REMOVE lands backend-side while the migration add flies.
    await useAppStore.getState().removeAlbum(slug);
    expect(backend.has(slug)).toBe(false);
    releaseAdd();
    await vi.waitFor(() => expect(localStorage.getItem('truongpaper.backendListsMigrated')).not.toBeNull());
    await vi.waitFor(() => expect(calls().filter(([cmd]) => cmd === 'photo_list_albums').length).toBeGreaterThanOrEqual(2));
    await new Promise((r) => setTimeout(r, 0));
    // The post-add recheck re-removed: user remove + migration re-remove,
    // exactly one add, and neither backend nor local state resurrects it.
    expect(calls().filter(([cmd]) => cmd === 'photo_add_album')).toEqual([
      ['photo_add_album', { urlOrSlug: slug, displayName: 'Remove During Add' }],
    ]);
    expect(calls().filter(([cmd]) => cmd === 'photo_remove_album')).toEqual([
      ['photo_remove_album', { albumSlug: slug }],
      ['photo_remove_album', { albumSlug: slug }],
    ]);
    expect(backend.has(slug)).toBe(false);
    expect(useAppStore.getState().savedAlbums.map((a) => a.albumSlug)).not.toContain(slug);
    expect(localStorage.getItem('truongpaper.savedAlbums')).toBeNull();
  });

  it('round-34: migration user TOGGLE-OFF during the gated add — the ack re-disables (stays disabled)', async () => {
    const slug = 'mig-toggleoff-during-add-34b';
    const backend = new Map<string, { albumSlug: string; displayName: string; albumUrl: string; isEnabled: boolean; addedAt: number }>();
    let releaseAdd!: () => void;
    const addGate = new Promise<void>((resolve) => { releaseAdd = resolve; });
    let addStarted = false;
    invokeMock.mockImplementation(async (cmd: string, args?: never) => {
      const a = (args ?? {}) as { urlOrSlug?: string; displayName?: string; albumSlug?: string; enabled?: boolean };
      if (cmd === 'photo_list_albums') return [...backend.values()];
      if (cmd === 'photo_add_album') {
        // Commit-at-call upsert forces enabled (the real add's upsert
        // sets is_enabled=1): the row exists enabled while gated.
        backend.set(a.urlOrSlug!, { albumSlug: a.urlOrSlug!, displayName: a.displayName ?? a.urlOrSlug!, albumUrl: '', isEnabled: true, addedAt: 5 });
        addStarted = true;
        await addGate;
        return backend.get(a.urlOrSlug!) ?? null;
      }
      if (cmd === 'photo_remove_album') { backend.delete(a.albumSlug!); return null; }
      if (cmd === 'photo_toggle_album') {
        const row = backend.get(a.albumSlug!);
        if (row) row.isEnabled = a.enabled!;
        return null;
      }
      return responses[cmd] ?? null;
    });
    // Legacy record is ENABLED, so the migration's normal legacy-disable
    // path cannot re-disable: only the post-add toggle-off recheck can.
    localStorage.setItem('truongpaper.savedAlbums', JSON.stringify([{ albumSlug: slug, displayName: 'Toggle During Add', albumUrl: '', isEnabled: true, addedAt: 1 }]));
    await useAppStore.getState().refreshAll();
    await vi.waitFor(() => expect(addStarted).toBe(true));
    expect(backend.get(slug)?.isEnabled).toBe(true);
    // The user TOGGLE-OFF lands while the migration add is in flight.
    await useAppStore.getState().toggleAlbum(slug, false);
    expect(backend.get(slug)?.isEnabled).toBe(false);
    releaseAdd();
    await vi.waitFor(() => expect(localStorage.getItem('truongpaper.backendListsMigrated')).not.toBeNull());
    await vi.waitFor(() => expect(calls().filter(([cmd]) => cmd === 'photo_list_albums').length).toBeGreaterThanOrEqual(2));
    await new Promise((r) => setTimeout(r, 0));
    // User toggle-off + the migration's post-add re-disable: two toggles,
    // one add — and the album STAYS disabled backend- and local-side.
    expect(calls().filter(([cmd]) => cmd === 'photo_add_album')).toEqual([
      ['photo_add_album', { urlOrSlug: slug, displayName: 'Toggle During Add' }],
    ]);
    expect(calls().filter(([cmd]) => cmd === 'photo_toggle_album')).toEqual([
      ['photo_toggle_album', { albumSlug: slug, enabled: false }],
      ['photo_toggle_album', { albumSlug: slug, enabled: false }],
    ]);
    expect(backend.get(slug)?.isEnabled).toBe(false);
    expect(useAppStore.getState().savedAlbums.find((a) => a.albumSlug === slug)?.isEnabled).toBe(false);
    expect(localStorage.getItem('truongpaper.savedAlbums')).toBeNull();
  });

  it('round-43 #91 migration gate: toggle-ON started before the load baseline (backend-committed snapshot enabled over legacy-disabled, invoke still gated) defers the migration; after the toggle commits, the retry migrates WITHOUT toggling it back off', async () => {
    const slug = 'mig-gate-toggle-on-43a';
    const backend = new Map<string, { albumSlug: string; displayName: string; albumUrl: string; isEnabled: boolean; addedAt: number }>([
      [slug, { albumSlug: slug, displayName: 'Gate Toggle', albumUrl: '', isEnabled: false, addedAt: 5 }],
    ]);
    let releaseToggle!: () => void;
    const toggleGate = new Promise<void>((resolve) => { releaseToggle = resolve; });
    let toggleCalls = 0;
    invokeMock.mockImplementation(async (cmd: string, args?: never) => {
      const a = (args ?? {}) as { urlOrSlug?: string; displayName?: string; albumSlug?: string; enabled?: boolean };
      if (cmd === 'photo_list_albums') return [...backend.values()];
      if (cmd === 'photo_toggle_album') {
        toggleCalls += 1;
        // Commit-at-call (the backend row flips before the invoke
        // resolves) — only the FIRST (the user's) toggle stays gated.
        const row = backend.get(a.albumSlug!);
        if (row) row.isEnabled = a.enabled!;
        if (toggleCalls === 1) await toggleGate;
        return null;
      }
      if (cmd === 'photo_add_album') {
        if (!backend.has(a.urlOrSlug!)) {
          backend.set(a.urlOrSlug!, { albumSlug: a.urlOrSlug!, displayName: a.displayName ?? a.urlOrSlug!, albumUrl: '', isEnabled: true, addedAt: 5 });
        }
        return backend.get(a.urlOrSlug!) ?? null;
      }
      return responses[cmd] ?? null;
    });
    localStorage.setItem('truongpaper.savedAlbums', JSON.stringify([{ albumSlug: slug, displayName: 'Gate Toggle', albumUrl: '', isEnabled: false, addedAt: 1 }]));
    // The user toggle-ON STARTS before this load: its started stamp is
    // already inside the load baseline (<= baseline, so a plain
    // `> baseline` check misses it), the backend commits it before the
    // snapshot reads, but the frontend committed stamp is only set
    // post-invoke — still gated here.
    const toggling = useAppStore.getState().toggleAlbum(slug, true);
    toggling.catch(() => {});
    await vi.waitFor(() => expect(backend.get(slug)?.isEnabled).toBe(true));
    await useAppStore.getState().refreshAll();
    // The migration has settled (its reload list landed) while the
    // user toggle invoke is STILL gated: the snapshot-enabled started
    // arm must have deferred this slug — no add, no disable toggle,
    // and the flag/legacy keys stay for the next launch.
    await vi.waitFor(() => expect(calls().filter(([cmd]) => cmd === 'photo_list_albums').length).toBeGreaterThanOrEqual(2));
    await new Promise((r) => setTimeout(r, 0));
    expect(backend.get(slug)?.isEnabled).toBe(true);
    expect(calls().filter(([cmd]) => cmd === 'photo_toggle_album')).toEqual([
      ['photo_toggle_album', { albumSlug: slug, enabled: true }],
    ]);
    expect(calls().some(([cmd]) => cmd === 'photo_add_album')).toBe(false);
    expect(localStorage.getItem('truongpaper.backendListsMigrated')).toBeNull();
    expect(localStorage.getItem('truongpaper.savedAlbums')).not.toBeNull();
    // The user toggle commits frontend-side now (committed stamp lands).
    releaseToggle();
    await toggling;
    // Relaunch: the migration re-runs (add), but the any-committed
    // toggle-ON arm must keep the album ENABLED — the legacy-disabled
    // post-add toggle must NOT switch the user's toggle back off.
    invokeMock.mockClear();
    await useAppStore.getState().refreshAll();
    await vi.waitFor(() => expect(localStorage.getItem('truongpaper.backendListsMigrated')).not.toBeNull());
    await new Promise((r) => setTimeout(r, 0));
    expect(calls().filter(([cmd]) => cmd === 'photo_add_album')).toEqual([
      ['photo_add_album', { urlOrSlug: slug, displayName: 'Gate Toggle' }],
    ]);
    expect(calls().filter(([cmd]) => cmd === 'photo_toggle_album')).toEqual([]);
    expect(backend.get(slug)?.isEnabled).toBe(true);
    expect(localStorage.getItem('truongpaper.savedAlbums')).toBeNull();
  });

  it('adds and removes albums in the store without touching localStorage', async () => {
    await useAppStore.getState().addAlbum('cape-horn-11-7');
    expect(useAppStore.getState().savedAlbums).toHaveLength(1);
    expect(localStorage.getItem('truongpaper.savedAlbums')).toBeNull();
    await useAppStore.getState().removeAlbum('cape-horn-11-7');
    expect(invokeMock).toHaveBeenCalledWith('photo_remove_album', { albumSlug: 'cape-horn-11-7' });
    expect(useAppStore.getState().savedAlbums).toEqual([]);
    expect(localStorage.getItem('truongpaper.savedAlbums')).toBeNull();
    await useAppStore.getState().savePreset('workshop:1', 'Night');
    expect(useAppStore.getState().presetsByWallpaper['workshop:1'][0].presetId).toBe('p1');
  });

  it('round-34: savePreset tombstoned during flight — CancelledError, preset never lands', async () => {
    const wid = 'workshop:preset-tombstone-34g';
    useAppStore.setState({
      wallpapers: [{ wallpaperId: wid, userProperties: {}, adjustments: {} } as never],
      presetsByWallpaper: { [wid]: [] },
    });
    let releaseSave!: (preset: unknown) => void;
    const saveGate = new Promise<unknown>((resolve) => { releaseSave = resolve; });
    invokeMock.mockImplementation(async (cmd: string) => {
      if (cmd === 'wallpaper_save_preset') return saveGate;
      return responses[cmd] ?? null;
    });
    const saving = useAppStore.getState().savePreset(wid, 'Night34');
    const savingAssert = expect(saving).rejects.toMatchObject({ name: 'CancelledError' });
    await vi.waitFor(() => expect(calls().some(([cmd]) => cmd === 'wallpaper_save_preset')).toBe(true));
    // The wallpaper is deleted while the save invoke is in flight.
    await useAppStore.getState().deleteWallpaper(wid);
    expect(useAppStore.getState().wallpapers.map((w) => w.wallpaperId)).not.toContain(wid);
    releaseSave({ presetId: 'p-tomb-34g', wallpaperId: wid, name: 'Night34', properties: {}, adjustments: {} });
    await savingAssert;
    // Tombstone-suppressed is not a success: no preset landed locally.
    expect(useAppStore.getState().presetsByWallpaper[wid] ?? []).toEqual([]);
    expect(calls().filter(([cmd]) => cmd === 'wallpaper_save_preset')).toHaveLength(1);
  });

  it('round-34: savePreset superseded-by-landed same-name — the older ack returns but does not overwrite the newer landed preset', async () => {
    const wid = 'workshop:preset-supersede-34g';
    useAppStore.setState({
      wallpapers: [{ wallpaperId: wid, userProperties: {}, adjustments: {} } as never],
      presetsByWallpaper: { [wid]: [] },
    });
    let releaseFirst!: (preset: unknown) => void;
    const firstGate = new Promise<unknown>((resolve) => { releaseFirst = resolve; });
    let saveCalls = 0;
    invokeMock.mockImplementation(async (cmd: string) => {
      if (cmd === 'wallpaper_save_preset') {
        saveCalls += 1;
        if (saveCalls === 1) return firstGate;
        return { presetId: 'p-second-34g', wallpaperId: wid, name: 'Night34', properties: { v: 2 }, adjustments: {} };
      }
      return responses[cmd] ?? null;
    });
    const first = useAppStore.getState().savePreset(wid, 'Night34');
    await vi.waitFor(() => expect(saveCalls).toBe(1));
    // A newer save of the SAME preset name lands first.
    await useAppStore.getState().savePreset(wid, 'Night34');
    expect(useAppStore.getState().presetsByWallpaper[wid].map((p) => p.presetId)).toEqual(['p-second-34g']);
    releaseFirst({ presetId: 'p-first-34g', wallpaperId: wid, name: 'Night34', properties: { v: 1 }, adjustments: {} });
    // The older ack still RETURNS its preset (its backend save happened)…
    await expect(first).resolves.toMatchObject({ presetId: 'p-first-34g' });
    // …but it must not land over the newer landed save.
    expect(useAppStore.getState().presetsByWallpaper[wid].map((p) => p.presetId)).toEqual(['p-second-34g']);
  });

  it('round-34: savePlaylist tombstoned during flight — the ack returns but never resurrects the deleted playlist', async () => {
    const plId = 'pl-tombstone-34h';
    const playlist = { playlistId: plId, name: 'Tomb', mode: 'mixed', intervalSeconds: 60, items: [{ kind: 'photo_api_draw' }] };
    useAppStore.setState({
      playlists: [playlist as never],
      selectedPlaylistId: plId,
      monitors: [{ monitorId: 'M1', userPaused: false } as never],
    });
    let releaseSave!: (saved: unknown) => void;
    const saveGate = new Promise<unknown>((resolve) => { releaseSave = resolve; });
    invokeMock.mockImplementation(async (cmd: string) => {
      if (cmd === 'playlist_save') return saveGate;
      return responses[cmd] ?? null;
    });
    const saving = useAppStore.getState().savePlaylist(playlist as never);
    await vi.waitFor(() => expect(calls().some(([cmd]) => cmd === 'playlist_save')).toBe(true));
    // The playlist is deleted while its save invoke is in flight.
    await useAppStore.getState().deletePlaylist(plId);
    expect(useAppStore.getState().playlists.map((p) => p.playlistId)).toEqual([]);
    releaseSave({ ...playlist, name: 'Tomb Resurrected' });
    await expect(saving).resolves.toMatchObject({ playlistId: plId });
    // Tombstoned ack: no resurrection locally.
    expect(useAppStore.getState().playlists.map((p) => p.playlistId)).toEqual([]);
    expect(calls().filter(([cmd]) => cmd === 'playlist_save')).toHaveLength(1);
  });

  it('round-34: savePlaylist superseded-by-landed — the older ack returns but does not overwrite the newer landed save', async () => {
    const plId = 'pl-supersede-34h';
    const firstPlaylist = { playlistId: plId, name: 'First34', mode: 'mixed', intervalSeconds: 60, items: [{ kind: 'photo_api_draw' }] };
    const secondPlaylist = { playlistId: plId, name: 'Second34', mode: 'mixed', intervalSeconds: 60, items: [{ kind: 'photo_api_draw' }] };
    useAppStore.setState({ playlists: [], selectedPlaylistId: null });
    let releaseFirst!: (saved: unknown) => void;
    const firstGate = new Promise<unknown>((resolve) => { releaseFirst = resolve; });
    let saveCalls = 0;
    invokeMock.mockImplementation(async (cmd: string) => {
      if (cmd === 'playlist_save') {
        saveCalls += 1;
        if (saveCalls === 1) return firstGate;
        return secondPlaylist;
      }
      return responses[cmd] ?? null;
    });
    const first = useAppStore.getState().savePlaylist(firstPlaylist as never);
    await vi.waitFor(() => expect(saveCalls).toBe(1));
    // A newer save of the same playlist lands first.
    await useAppStore.getState().savePlaylist(secondPlaylist as never);
    expect(useAppStore.getState().playlists.map((p) => p.name)).toEqual(['Second34']);
    releaseFirst(firstPlaylist);
    await expect(first).resolves.toMatchObject({ playlistId: plId, name: 'First34' });
    // The stale ack must not overwrite the newer landed save.
    expect(useAppStore.getState().playlists.map((p) => p.playlistId)).toEqual([plId]);
    expect(useAppStore.getState().playlists.map((p) => p.name)).toEqual(['Second34']);
  });

  it('applyPreset lands the local preset values on the wallpaper without a re-list', async () => {
    const presetAdjustments = { volume: 0.25, muted: true, audioSensitivity: 1, playbackSpeed: 1, fitMode: 'fill', zoom: 2, offsetX: 0, offsetY: 0, brightness: 0.1, contrast: 1, saturation: 1, hueShift: 0 };
    useAppStore.setState({
      wallpapers: [{ wallpaperId: 'workshop:1', userProperties: { rain_speed: 0.1, stale: 'x' }, adjustments: { volume: 1 } } as never],
      presetsByWallpaper: {
        'workshop:1': [{ presetId: 'p1', wallpaperId: 'workshop:1', name: 'Night', properties: { rain_speed: 1.7 }, adjustments: presetAdjustments } as never],
      },
    });
    await useAppStore.getState().applyPreset('workshop:1', 'p1');
    // Local landing: the wallpaper's state now carries the preset's exact
    // properties/adjustments (not just that the invoke happened), and no
    // re-list was needed for a locally known preset.
    expect(calls().map(([cmd]) => cmd)).toEqual(['wallpaper_apply_preset']);
    const wallpaper = useAppStore.getState().wallpapers.find((w) => w.wallpaperId === 'workshop:1')!;
    expect(wallpaper.userProperties).toEqual({ rain_speed: 1.7 });
    expect(wallpaper.adjustments).toEqual(presetAdjustments);
  });

  it('applyPreset re-lists wallpapers when the preset is not in the local list, and the re-listed values land', async () => {
    const listedAdjustments = { volume: 0.5, muted: false, audioSensitivity: 1, playbackSpeed: 1, fitMode: 'fill', zoom: 3, offsetX: 0, offsetY: 0, brightness: 0, contrast: 1, saturation: 1, hueShift: 0 };
    const listed = [{ wallpaperId: 'workshop:1', userProperties: { rain_speed: 2.5 }, adjustments: listedAdjustments }];
    const originalListed = responses.library_list_wallpapers;
    responses.library_list_wallpapers = listed;
    try {
      useAppStore.setState({
        wallpapers: [{ wallpaperId: 'workshop:1', userProperties: { rain_speed: 0.1 }, adjustments: { volume: 1 } } as never],
        presetsByWallpaper: { 'workshop:1': [] },
      });
      await useAppStore.getState().applyPreset('workshop:1', 'unknown');
      expect(calls().map(([cmd]) => cmd)).toEqual(['wallpaper_apply_preset', 'library_list_wallpapers']);
      // Relist landing: state reflects the backend-listed (applied) values,
      // not merely that the two commands were issued in order.
      const wallpaper = useAppStore.getState().wallpapers.find((w) => w.wallpaperId === 'workshop:1')!;
      expect(wallpaper.userProperties).toEqual({ rain_speed: 2.5 });
      expect(wallpaper.adjustments).toEqual(listedAdjustments);
    } finally {
      responses.library_list_wallpapers = originalListed;
    }
  });

  it('applyPreset preserves a property/adjustment write scheduled AFTER the drain (post-drain write wins)', async () => {
    const presetAdjustments = { volume: 0.25, muted: true, audioSensitivity: 1, playbackSpeed: 1, fitMode: 'fill', zoom: 2, offsetX: 0, offsetY: 0, brightness: 0.1, contrast: 1, saturation: 1, hueShift: 0 };
    useAppStore.setState({
      wallpapers: [{ wallpaperId: 'workshop:1', userProperties: { rain_speed: 0.1, other: 'keep' }, adjustments: { volume: 1 } } as never],
      presetsByWallpaper: {
        'workshop:1': [{ presetId: 'p1', wallpaperId: 'workshop:1', name: 'Night', properties: { rain_speed: 1.7, other: 'preset-other' }, adjustments: presetAdjustments } as never],
      },
    });
    let releaseApply!: () => void;
    const applyGate = new Promise<void>((resolve) => { releaseApply = resolve; });
    invokeMock.mockImplementation(async (cmd: string) => {
      if (cmd === 'wallpaper_apply_preset') { await applyGate; return null; }
      return responses[cmd] ?? null;
    });
    const applying = useAppStore.getState().applyPreset('workshop:1', 'p1');
    await vi.waitFor(() => expect(invokeMock.mock.calls.some(([cmd]) => cmd === 'wallpaper_apply_preset')).toBe(true));
    // A slider write scheduled while the preset invoke is in flight is AFTER
    // the drain: its optimistic local values must survive the preset landing.
    // Properties merge PER KEY (the touched rain_speed stays local, the
    // untouched `other` takes the preset's), but adjustments merge
    // WHOLE-OBJECT: the local adjustments object wins wholesale over the
    // preset's — including `contrast`, which differs from the preset's (2.5
    // vs 1) even though volume/brightness are the fields the write "touches".
    // A field-wise-from-preset adjustments merge would land contrast=1 and
    // fail the toEqual below (round-31 #1). Round-32: `saturation` (2.2
    // local vs 1 preset) is a SECOND untouched-field differentiator — it
    // was spread-identical before, so a merge preserving only the named
    // touched fields plus contrast could still have passed on it.
    const localAdjustments = { ...presetAdjustments, volume: 0.11, brightness: 0.9, contrast: 2.5, saturation: 2.2 };
    const propWrite = useAppStore.getState().updateWallpaperProperty('workshop:1', 'rain_speed', 9.9);
    const adjWrite = useAppStore.getState().updateWallpaperAdjustments('workshop:1', localAdjustments as never);
    releaseApply();
    await applying;
    const wallpaper = useAppStore.getState().wallpapers.find((w) => w.wallpaperId === 'workshop:1')!;
    expect(wallpaper.userProperties).toEqual({ rain_speed: 9.9, other: 'preset-other' });
    expect(wallpaper.adjustments).toEqual(localAdjustments);
    // Let the debounced writes fire and settle so nothing leaks into later tests.
    await Promise.all([propWrite, adjWrite]);
  });

  it('applyPreset preserves a post-drain write that already SETTLED during the preset invoke (not still debounced-pending)', async () => {
    const presetAdjustments = { volume: 0.25, muted: true, audioSensitivity: 1, playbackSpeed: 1, fitMode: 'fill', zoom: 2, offsetX: 0, offsetY: 0, brightness: 0.1, contrast: 1, saturation: 1, hueShift: 0 };
    useAppStore.setState({
      wallpapers: [{ wallpaperId: 'workshop:1', userProperties: { rain_speed: 0.1, other: 'keep' }, adjustments: { volume: 1 } } as never],
      presetsByWallpaper: {
        'workshop:1': [{ presetId: 'p1', wallpaperId: 'workshop:1', name: 'Night', properties: { rain_speed: 1.7, other: 'preset-other' }, adjustments: presetAdjustments } as never],
      },
    });
    let releaseApply!: () => void;
    const applyGate = new Promise<void>((resolve) => { releaseApply = resolve; });
    invokeMock.mockImplementation(async (cmd: string) => {
      if (cmd === 'wallpaper_apply_preset') { await applyGate; return null; }
      return responses[cmd] ?? null;
    });
    const applying = useAppStore.getState().applyPreset('workshop:1', 'p1');
    await vi.waitFor(() => expect(invokeMock.mock.calls.some(([cmd]) => cmd === 'wallpaper_apply_preset')).toBe(true));
    // Unlike the pending-debounce pin above, let both post-drain writes fully
    // SETTLE (backend writes land, nothing is pending any more) while the
    // preset invoke is still gated. Preservation must key off the schedule
    // generation, not liveness: a pending-only check would let the preset
    // landing clobber these settled values.
    const localAdjustments = { ...presetAdjustments, volume: 0.11, brightness: 0.9, contrast: 2.5, saturation: 2.2 };
    await useAppStore.getState().updateWallpaperProperty('workshop:1', 'rain_speed', 9.9);
    await useAppStore.getState().updateWallpaperAdjustments('workshop:1', localAdjustments as never);
    expect(invokeMock.mock.calls.some(([cmd]) => cmd === 'monitor_update_property')).toBe(true);
    expect(invokeMock.mock.calls.some(([cmd]) => cmd === 'monitor_update_adjustments')).toBe(true);
    releaseApply();
    await applying;
    const wallpaper = useAppStore.getState().wallpapers.find((w) => w.wallpaperId === 'workshop:1')!;
    expect(wallpaper.userProperties).toEqual({ rain_speed: 9.9, other: 'preset-other' });
    expect(wallpaper.adjustments).toEqual(localAdjustments);
  });

  it('applyPreset re-list landing preserves a post-drain write that SETTLED during the re-list fetch', async () => {
    const listedAdjustments = { volume: 0.5, muted: false, audioSensitivity: 1, playbackSpeed: 1, fitMode: 'fill', zoom: 3, offsetX: 0, offsetY: 0, brightness: 0.66, contrast: 1, saturation: 1, hueShift: 0 };
    useAppStore.setState({
      wallpapers: [{ wallpaperId: 'workshop:1', userProperties: { rain_speed: 0.1 }, adjustments: { volume: 1 } } as never],
      presetsByWallpaper: { 'workshop:1': [] },
    });
    let releaseList!: (listed: unknown) => void;
    const listGate = new Promise<unknown>((resolve) => { releaseList = resolve; });
    invokeMock.mockImplementation(async (cmd: string) => {
      if (cmd === 'library_list_wallpapers') return listGate;
      return responses[cmd] ?? null;
    });
    const applying = useAppStore.getState().applyPreset('workshop:1', 'unknown');
    await vi.waitFor(() => expect(invokeMock.mock.calls.some(([cmd]) => cmd === 'library_list_wallpapers')).toBe(true));
    // The re-list snapshot was read before these writes, and they SETTLE
    // (fully land backend-side) before it lands: the settled local values
    // must still win over the stale listed ones for the touched fields.
    // Round-29 #1 + round-30 #4 (corrected claim): userProperties merge
    // PER KEY (settled rain_speed stays local; listed-only `other`
    // lands), but adjustments merge WHOLE-OBJECT — a settled-during-
    // flight adjustments write makes the LOCAL adjustments object win
    // wholesale over the listed snapshot (`adjustmentsPending` is a
    // boolean in mergeListedWallpapers), INCLUDING brightness even
    // though brightness was not an individually-distinguished field of
    // the write. The old seed carried brightness 0 through both objects
    // (local spread of listed), so the old brightness assert passed in
    // EITHER merge direction. Seeds now differ — listed 0.66 vs local
    // 0.33 — so the asserts below distinguish wholesale-local from
    // from-listed in both directions. The listed-only title/`other`
    // distinguishers (asserted FROM the listed payload itself) catch a
    // wholesale-skip of the landing (skip-on-any-settled-write).
    const localAdjustments = { ...listedAdjustments, volume: 0.11, zoom: 1.5, brightness: 0.33, saturation: 2.2 };
    expect(listedAdjustments.brightness).not.toBe(localAdjustments.brightness);
    await useAppStore.getState().updateWallpaperProperty('workshop:1', 'rain_speed', 9.9);
    await useAppStore.getState().updateWallpaperAdjustments('workshop:1', localAdjustments as never);
    expect(invokeMock.mock.calls.some(([cmd]) => cmd === 'monitor_update_property')).toBe(true);
    const listedPayload = [
      { wallpaperId: 'workshop:1', title: 'Listed title', userProperties: { rain_speed: 2.5, other: 'listed-other' }, adjustments: listedAdjustments },
    ];
    releaseList(listedPayload);
    await applying;
    const wallpaper = useAppStore.getState().wallpapers.find((w) => w.wallpaperId === 'workshop:1')!;
    // Touched property keeps the settled local value; the untouched
    // listed-only property lands from the listed payload.
    expect(wallpaper.userProperties).toEqual({ rain_speed: 9.9, other: 'listed-other' });
    // Adjustments win WHOLESALE from the settled local write (see the
    // corrected claim above): brightness keeps the LOCAL 0.33, NOT the
    // listed payload's 0.66 — asserted FROM the listed payload so a
    // from-listed (or field-wise-from-listed) merge fails here, and the
    // != pins make the distinguisher non-vacuous in both directions.
    expect(wallpaper.adjustments).toEqual(localAdjustments);
    expect(wallpaper.adjustments.brightness).toBe(localAdjustments.brightness);
    expect(wallpaper.adjustments.brightness).not.toBe(listedPayload[0].adjustments.brightness);
    // Listed-only distinguisher fields (mirroring the siblings' `other`):
    // the title exists ONLY in the listed payload — a wholesale skip of
    // the landing (or a merge that keeps the whole local item) leaves the
    // local item title-less and fails here, even though every touched
    // field matches the local writes.
    expect(wallpaper.title).toBe(listedPayload[0].title);
    expect(wallpaper.title).toBe('Listed title');
  });

  it('only the newest settings write publishes its result', async () => {
    useAppStore.setState({ settings: { fpsCap: 30, qualityPreset: 'low' } as never });
    let releaseFirst!: () => void;
    const firstGate = new Promise<void>((resolve) => { releaseFirst = resolve; });
    let updates = 0;
    let reads = 0;
    invokeMock.mockImplementation(async (cmd: string) => {
      if (cmd === 'settings_update') { updates += 1; if (updates === 1) await firstGate; return null; }
      // Settings writes serialize: the first write settles (and reads) before
      // the second invoke fires. Its read returns the pre-second-write backend
      // state ({ fpsCap: 30 }); the seq guard must keep it from publishing
      // over the newer optimistic value. The second read is the fresh state.
      if (cmd === 'settings_get') { reads += 1; return reads === 1 ? { fpsCap: 30, qualityPreset: 'low' } : { fpsCap: 60, qualityPreset: 'high' }; }
      return null;
    });
    const first = useAppStore.getState().updateSettings({ fpsCap: 30 });
    expect(useAppStore.getState().settings).toMatchObject({ fpsCap: 30 });
    const second = useAppStore.getState().updateSettings({ fpsCap: 60 });
    expect(useAppStore.getState().settings).toMatchObject({ fpsCap: 60 });
    // Serialized: the second invoke has not fired while the first is held.
    await vi.waitFor(() => expect(updates).toBe(1));
    await new Promise((r) => setTimeout(r, 0));
    expect(updates).toBe(1);
    releaseFirst();
    await first;
    expect(useAppStore.getState().settings).toMatchObject({ fpsCap: 60 });
    await second;
    expect(useAppStore.getState().settings).toMatchObject({ fpsCap: 60, qualityPreset: 'high' });
  });

  it('round-35: counters-inside-try — a throwing optimistic spread rejects but does not wedge the counters (a later write still runs and consumes its queued event)', async () => {
    await useAppStore.getState().initAppListeners();
    useAppStore.setState({ settings: { fpsCap: 30, qualityPreset: 'low' } as never });
    let releaseWrite!: () => void;
    const writeGate = new Promise<void>((resolve) => { releaseWrite = resolve; });
    let updates = 0;
    let reads = 0;
    invokeMock.mockImplementation(async (cmd: string) => {
      if (cmd === 'settings_update') { updates += 1; await writeGate; return null; }
      if (cmd === 'settings_get') {
        reads += 1;
        if (reads === 1) throw new Error('rollback read down'); // phase-1 rollback read
        if (reads === 2) return { fpsCap: 42, qualityPreset: 'write-read' };
        return { fpsCap: 77, qualityPreset: 'queued-reread' };
      }
      return null;
    });
    // Phase 1: the optimistic spread reads a THROWING getter on the partial.
    // The write must reject with that error, never reach settings_update, and
    // — counters inside the try — drain settingsInFlight/settingsWriteRuns in
    // its finally instead of wedging them for every later write.
    const evil: Record<string, unknown> = {};
    Object.defineProperty(evil, 'fpsCap', {
      enumerable: true,
      get: () => { throw new Error('partial getter exploded'); },
    });
    await expect(useAppStore.getState().updateSettings(evil as never)).rejects.toThrow('partial getter exploded');
    expect(updates).toBe(0); // the spread threw before any invoke
    expect(reads).toBe(1); // the rollback re-read was attempted (and failed)
    expect(useAppStore.getState().settings).toMatchObject({ fpsCap: 30, qualityPreset: 'low' });
    // Phase 2: a later write runs COMPLETELY — gated update, queued event,
    // settle-time consumption re-read publishes. A wedged in-flight counter
    // (finally never decremented) would skip the consumption read (the count
    // never returns to 0) and strand the write-read value 42 standing.
    const write = useAppStore.getState().updateSettings({ fpsCap: 99 } as never);
    expect(useAppStore.getState().settings).toMatchObject({ fpsCap: 99 });
    listeners.get('settings://changed')!({ payload: { fpsCap: 111, qualityPreset: 'event-payload' } });
    releaseWrite();
    await write;
    expect(updates).toBe(1);
    expect(reads).toBe(3);
    expect(useAppStore.getState().settings).toMatchObject({ fpsCap: 77, qualityPreset: 'queued-reread' });
  });

  it('only the newest settings write publishes, also when the older write fails late', async () => {
    useAppStore.setState({ settings: { fpsCap: 30, qualityPreset: 'low' } as never });
    let releaseFirst!: () => void;
    const firstGate = new Promise<void>((resolve) => { releaseFirst = resolve; });
    let releaseRead!: () => void;
    const readGate = new Promise<void>((resolve) => { releaseRead = resolve; });
    let updates = 0;
    let reads = 0;
    invokeMock.mockImplementation(async (cmd: string) => {
      if (cmd === 'settings_update') {
        updates += 1;
        if (updates === 1) { await firstGate; throw new Error('older write failed'); }
        return null;
      }
      // Serialized order: the older write fails first and, being superseded,
      // its rollback path does not read/publish at all; the newer write's
      // success read is read #1 (gated so the intermediate state is visible).
      if (cmd === 'settings_get') { reads += 1; await readGate; return { fpsCap: 60, qualityPreset: 'high' }; }
      return null;
    });
    const first = useAppStore.getState().updateSettings({ fpsCap: 30 });
    const second = useAppStore.getState().updateSettings({ fpsCap: 60 });
    await vi.waitFor(() => expect(updates).toBe(1));
    await new Promise((r) => setTimeout(r, 0));
    expect(updates).toBe(1);
    releaseFirst();
    await expect(first).rejects.toThrow('older write failed');
    // The superseded failure did not roll back over the newer optimistic value.
    expect(useAppStore.getState().settings).toMatchObject({ fpsCap: 60 });
    releaseRead();
    await second;
    expect(useAppStore.getState().settings).toMatchObject({ fpsCap: 60, qualityPreset: 'high' });
  });

  it('ignores settings://changed events while a settings write is in flight', async () => {
    await useAppStore.getState().initAppListeners();
    useAppStore.setState({ settings: { fpsCap: 30, qualityPreset: 'low' } as never });
    let releaseWrite!: () => void;
    const writeGate = new Promise<void>((resolve) => { releaseWrite = resolve; });
    invokeMock.mockImplementation(async (cmd: string) => {
      if (cmd === 'settings_update') { await writeGate; return null; }
      if (cmd === 'settings_get') return { fpsCap: 42, qualityPreset: 'backend' };
      return null;
    });
    const write = useAppStore.getState().updateSettings({ fpsCap: 99 } as never);
    expect(useAppStore.getState().settings).toMatchObject({ fpsCap: 99 });
    // A cross-window settings event landing mid-write must not flicker the
    // optimistic value: the write's own re-read publishes the final state.
    listeners.get('settings://changed')!({ payload: { fpsCap: 111, qualityPreset: 'event' } });
    expect(useAppStore.getState().settings).toMatchObject({ fpsCap: 99 });
    releaseWrite();
    await write;
    expect(useAppStore.getState().settings).toMatchObject({ fpsCap: 42, qualityPreset: 'backend' });
  });

  it('a queued settings://changed is consumed by a re-read after the write publishes (re-read beats write read and the event payload)', async () => {
    await useAppStore.getState().initAppListeners();
    useAppStore.setState({ settings: { fpsCap: 30, qualityPreset: 'low' } as never });
    let releaseWrite!: () => void;
    const writeGate = new Promise<void>((resolve) => { releaseWrite = resolve; });
    let reads = 0;
    invokeMock.mockImplementation(async (cmd: string) => {
      if (cmd === 'settings_update') { await writeGate; return null; }
      if (cmd === 'settings_get') {
        reads += 1;
        // 1st read = the write's own re-read; 2nd = the queued-event consumption
        // re-read in the finally. DIFFERENT values on purpose: the final state
        // must be the second read's, proving the queued event was consumed by
        // a fresh re-read (not by publishing its payload, nor the write read).
        return reads === 1 ? { fpsCap: 42, qualityPreset: 'write-read' } : { fpsCap: 77, qualityPreset: 'queued-reread' };
      }
      return null;
    });
    const write = useAppStore.getState().updateSettings({ fpsCap: 99 } as never);
    listeners.get('settings://changed')!({ payload: { fpsCap: 111, qualityPreset: 'event-payload' } });
    // Queued mid-write: the optimistic value stands until the write settles.
    expect(useAppStore.getState().settings).toMatchObject({ fpsCap: 99 });
    releaseWrite();
    await write;
    expect(reads).toBe(2);
    expect(useAppStore.getState().settings).toMatchObject({ fpsCap: 77, qualityPreset: 'queued-reread' });
  });

  it('a queued settings://changed falls back to its payload when the consumption re-read fails', async () => {
    await useAppStore.getState().initAppListeners();
    useAppStore.setState({ settings: { fpsCap: 30, qualityPreset: 'low' } as never });
    let releaseWrite!: () => void;
    const writeGate = new Promise<void>((resolve) => { releaseWrite = resolve; });
    let reads = 0;
    invokeMock.mockImplementation(async (cmd: string) => {
      if (cmd === 'settings_update') { await writeGate; return null; }
      if (cmd === 'settings_get') {
        reads += 1;
        if (reads === 1) return { fpsCap: 42, qualityPreset: 'write-read' };
        throw new Error('re-read down');
      }
      return null;
    });
    const write = useAppStore.getState().updateSettings({ fpsCap: 99 } as never);
    listeners.get('settings://changed')!({ payload: { fpsCap: 111, qualityPreset: 'event-payload' } });
    releaseWrite();
    await write;
    expect(reads).toBe(2);
    // Both the write read (42) and a successful re-read are unavailable for
    // the queued slot: the queued event payload is the fallback, pinned so
    // the change is neither dropped nor left at the write-read value.
    expect(useAppStore.getState().settings).toMatchObject({ fpsCap: 111, qualityPreset: 'event-payload' });
  });

  it('round-35: a SYNTHESIZED landed write (settings_update landed, BOTH verify reads reject) supersedes the queued event at consumption — the payload neither publishes nor poisons the confirmed rollback target', async () => {
    await useAppStore.getState().initAppListeners();
    useAppStore.setState({ settings: { fpsCap: 30, qualityPreset: 'low' } as never });
    let releaseFirst!: () => void;
    const firstGate = new Promise<void>((resolve) => { releaseFirst = resolve; });
    let releaseSecond!: () => void;
    const secondGate = new Promise<void>((resolve) => { releaseSecond = resolve; });
    let updates = 0;
    let reads = 0;
    invokeMock.mockImplementation(async (cmd: string) => {
      if (cmd === 'settings_update') {
        updates += 1;
        if (updates === 1) await firstGate;
        if (updates === 2) await secondGate;
        if (updates === 3) throw new Error('third write refused');
        return null;
      }
      if (cmd === 'settings_get') {
        reads += 1;
        // Read 1 = first write's verify (succeeds, superseded). Reads 2+3 =
        // the SECOND write's verify AND rollback reads, BOTH rejecting: its
        // settings_update DID land, so the catch synthesizes the intended
        // canonical value (settingsSynthesizedSeq advances, the confirmed
        // re-read seq deliberately does not). Read 4 = the settle-time
        // queued-event consumption re-read (also rejects). Read 5 = the
        // poison-check write's rollback read.
        if (reads === 1) return { fpsCap: 31, qualityPreset: 'first-write-read' };
        throw new Error(reads === 2 ? 'verify read down' : reads === 3 ? 'rollback read down' : 'later read down');
      }
      return null;
    });
    const first = useAppStore.getState().updateSettings({ fpsCap: 31 } as never);
    // The cross-window event arrives DURING the first write: queued with
    // the first write's seq as its arrival write seq.
    listeners.get('settings://changed')!({ payload: { fpsCap: 111, qualityPreset: 'event-payload' } });
    // The second write STARTS after the arrival and synthesizes (above).
    const second = useAppStore.getState().updateSettings({ fpsCap: 60, qualityPreset: 'high' } as never);
    expect(useAppStore.getState().settings).toMatchObject({ fpsCap: 60, qualityPreset: 'high' });
    await vi.waitFor(() => expect(updates).toBe(1));
    await new Promise((r) => setTimeout(r, 0));
    expect(updates).toBe(1); // serialized behind the first write's invoke
    releaseFirst();
    await first;
    expect(reads).toBe(1); // first write settled; no consumption while write 2 flies
    await vi.waitFor(() => expect(updates).toBe(2));
    releaseSecond();
    // The second write RESOLVES via synthesis (its update landed backend-side
    // despite both reads failing) — and its finally consumption re-read
    // (read 4) also fails. The fallback must take the SUPERSEDED branch
    // (synthesized seq past the arrival's write seq is the ONLY gate that
    // fails here: the confirmed seq never passed it, since no re-read
    // succeeded for write 2): a gates-on-confirmed-only mutant would
    // publish the stale payload 111 over the synthesized 60.
    await second;
    expect(reads).toBe(4);
    expect(useAppStore.getState().settings).toMatchObject({ fpsCap: 60, qualityPreset: 'high' });
    expect(useAppStore.getState().settings).not.toMatchObject({ qualityPreset: 'event-payload' });
    // Poison check: a later write whose update is REFUSED and whose rollback
    // read also fails publishes the CONFIRMED rollback target. It must
    // still be the synthesized value — had the consumption fallback noted
    // the payload confirmed, this rollback would republish 111/'event-payload'.
    await expect(useAppStore.getState().updateSettings({ fpsCap: 99 } as never)).rejects.toThrow('third write refused');
    expect(reads).toBe(5);
    expect(useAppStore.getState().settings).toMatchObject({ fpsCap: 60, qualityPreset: 'high' });
  });

  it('round-36 #2: CHAINED synthesized writes — write2 synthesizes FIRST (both reads fail) with write1 landed patch still tracked → merged published/confirmed retains write1 field; slower write1 synthesis then resolves gated without clobbering', async () => {
    useAppStore.setState({ settings: { fpsCap: 30, qualityPreset: 'low', transitionType: 'crossfade' } as never });
    let rejectFirstVerify!: (error: Error) => void;
    const firstVerifyGate = new Promise<unknown>((_resolve, reject) => { rejectFirstVerify = reject; });
    let updates = 0;
    let reads = 0;
    invokeMock.mockImplementation(async (cmd: string) => {
      if (cmd === 'settings_update') {
        updates += 1;
        if (updates === 3) throw new Error('third write refused');
        return null; // writes 1+2 LAND backend-side
      }
      if (cmd === 'settings_get') {
        reads += 1;
        // Read 1 = write1 verify (held, then rejected → its rollback is
        // read 4, also rejected). Reads 2+3 = write2 verify + rollback,
        // BOTH rejecting FAST: write2 synthesizes while write1's patch is
        // still in landedUnverifiedSettingsPatches (non-empty, seq <
        // write2's) — its synthesis must merge that earlier patch over
        // the pre-write1 confirmed base. Read 5 = the poison-check
        // write3's rollback read.
        if (reads === 1) return firstVerifyGate;
        throw new Error(reads === 2 ? 'write2 verify down' : reads === 3 ? 'write2 rollback down' : reads === 4 ? 'write1 rollback down' : 'later read down');
      }
      return null;
    });
    const first = useAppStore.getState().updateSettings({ fpsCap: 120 } as never);
    await vi.waitFor(() => expect(reads).toBe(1));
    // Write2 starts (optimistic quality over write1's fps) and its update
    // lands; both its reads fail → it SYNTHESIZES first.
    const second = useAppStore.getState().updateSettings({ qualityPreset: 'high' } as never);
    await second;
    expect(reads).toBe(3);
    // Published synthesis = write2 patch MERGED with write1's tracked
    // landed patch (fpsCap 31 retained) over the confirmed base.
    expect(useAppStore.getState().settings).toMatchObject({ fpsCap: 120, qualityPreset: 'high', transitionType: 'crossfade' });
    // NOW write1's verify fails and its rollback read fails too: write1
    // synthesizes second (its update had landed), but seq-gated — it must
    // RESOLVE without publishing over write2's merged value (a synthesis
    // that rebuilt from the pre-write1 base would drop qualityPreset).
    rejectFirstVerify(new Error('write1 verify down'));
    await first;
    expect(reads).toBe(4);
    expect(useAppStore.getState().settings).toMatchObject({ fpsCap: 120, qualityPreset: 'high' });
    // Confirmed-target check: a later REFUSED write with a failing
    // rollback read publishes the confirmed rollback target — it must
    // retain BOTH chained fields (write1's fpsCap survived into the
    // noted confirmed settings via write2's merge), not the stale base.
    await expect(useAppStore.getState().updateSettings({ fpsCap: 99 } as never)).rejects.toThrow('third write refused');
    expect(reads).toBe(5);
    expect(useAppStore.getState().settings).toMatchObject({ fpsCap: 120, qualityPreset: 'high', transitionType: 'crossfade' });
  });

  it('a queued settings://changed re-read superseded by a NEWER WRITE during consumption does not publish its stale read (stillCurrent guard)', async () => {
    await useAppStore.getState().initAppListeners();
    useAppStore.setState({ settings: { fpsCap: 30, qualityPreset: 'low' } as never });
    let releaseWrite!: () => void;
    const writeGate = new Promise<void>((resolve) => { releaseWrite = resolve; });
    let releaseReread!: (settings: unknown) => void;
    const rereadGate = new Promise<unknown>((resolve) => { releaseReread = resolve; });
    let reads = 0;
    invokeMock.mockImplementation(async (cmd: string) => {
      if (cmd === 'settings_update') { await writeGate; return null; }
      if (cmd === 'settings_get') {
        reads += 1;
        if (reads === 1) return { fpsCap: 42, qualityPreset: 'write-read' };
        if (reads === 2) return rereadGate; // the queued-event consumption re-read, held
        return { fpsCap: 60, qualityPreset: 'newer-write' };
      }
      return null;
    });
    const write = useAppStore.getState().updateSettings({ fpsCap: 99 } as never);
    listeners.get('settings://changed')!({ payload: { fpsCap: 111, qualityPreset: 'event-payload' } });
    releaseWrite();
    // The write publishes read #1, then the queued-event consumption re-read
    // (#2) starts and is held in flight.
    await vi.waitFor(() => expect(reads).toBe(2));
    expect(useAppStore.getState().settings).toMatchObject({ fpsCap: 42, qualityPreset: 'write-read' });
    // A newer write lands entirely during that consumption re-read (its own
    // read #3 publishes the final state).
    const newerWrite = useAppStore.getState().updateSettings({ fpsCap: 60 } as never);
    await newerWrite;
    expect(useAppStore.getState().settings).toMatchObject({ fpsCap: 60, qualityPreset: 'newer-write' });
    // The stale consumption re-read now settles: stillCurrent must drop it
    // (settingsSeq moved) instead of publishing the queued reread over the
    // newer write's confirmed value.
    releaseReread({ fpsCap: 77, qualityPreset: 'queued-reread' });
    await write;
    expect(useAppStore.getState().settings).toMatchObject({ fpsCap: 60, qualityPreset: 'newer-write' });
  });

  it('a queued settings://changed re-read superseded by a NEWER EVENT during consumption does not publish its stale read (stillCurrent guard)', async () => {
    await useAppStore.getState().initAppListeners();
    useAppStore.setState({ settings: { fpsCap: 30, qualityPreset: 'low' } as never });
    let releaseWrite!: () => void;
    const writeGate = new Promise<void>((resolve) => { releaseWrite = resolve; });
    let releaseReread!: (settings: unknown) => void;
    const rereadGate = new Promise<unknown>((resolve) => { releaseReread = resolve; });
    let reads = 0;
    invokeMock.mockImplementation(async (cmd: string) => {
      if (cmd === 'settings_update') { await writeGate; return null; }
      if (cmd === 'settings_get') {
        reads += 1;
        if (reads === 1) return { fpsCap: 42, qualityPreset: 'write-read' };
        return rereadGate; // the queued-event consumption re-read, held
      }
      return null;
    });
    const write = useAppStore.getState().updateSettings({ fpsCap: 99 } as never);
    listeners.get('settings://changed')!({ payload: { fpsCap: 111, qualityPreset: 'first-event' } });
    releaseWrite();
    await vi.waitFor(() => expect(reads).toBe(2));
    // No write is in flight during consumption, so a fresh settings event
    // applies immediately (and bumps the changed seq).
    listeners.get('settings://changed')!({ payload: { fpsCap: 55, qualityPreset: 'newer-event' } });
    expect(useAppStore.getState().settings).toMatchObject({ fpsCap: 55, qualityPreset: 'newer-event' });
    // The stale consumption re-read settles: stillCurrent must drop it
    // (settingsChangedSeq moved past the consumed arrival) instead of
    // overwriting the fresher event payload.
    releaseReread({ fpsCap: 77, qualityPreset: 'queued-reread' });
    await write;
    expect(useAppStore.getState().settings).toMatchObject({ fpsCap: 55, qualityPreset: 'newer-event' });
  });

  it('a queued settings://changed is consumed by the LAST settler even when that write STARTED after the queued arrival (publishedSettingsSeq)', async () => {
    await useAppStore.getState().initAppListeners();
    useAppStore.setState({ settings: { fpsCap: 30, qualityPreset: 'low' } as never });
    let releaseFirst!: () => void;
    const firstGate = new Promise<void>((resolve) => { releaseFirst = resolve; });
    let releaseSecond!: () => void;
    const secondGate = new Promise<void>((resolve) => { releaseSecond = resolve; });
    let updates = 0;
    let reads = 0;
    invokeMock.mockImplementation(async (cmd: string) => {
      if (cmd === 'settings_update') {
        updates += 1;
        const thisUpdate = updates;
        if (thisUpdate === 1) await firstGate;
        if (thisUpdate === 2) await secondGate;
        return null;
      }
      if (cmd === 'settings_get') {
        reads += 1;
        // 1st = first write's own read (superseded, never publishes);
        // 2nd = second write's own read (raced the broadcast, publishes 60);
        // 3rd = the queued-event consumption re-read (must land LAST, 77).
        if (reads === 1) return { fpsCap: 31, qualityPreset: 'first-write-read' };
        if (reads === 2) return { fpsCap: 60, qualityPreset: 'second-write-read' };
        return { fpsCap: 77, qualityPreset: 'queued-reread' };
      }
      return null;
    });
    const first = useAppStore.getState().updateSettings({ fpsCap: 31 } as never);
    // The cross-window event arrives DURING the first write: queued.
    listeners.get('settings://changed')!({ payload: { fpsCap: 111, qualityPreset: 'event-payload' } });
    // The second write STARTS after that arrival, so its start baseline
    // already includes the queued seq: only the publishedSettingsSeq
    // comparison can still trigger consumption at ITS settle. A guard
    // keyed solely on `queuedSeq > startChangedSeq` would skip the
    // re-read here and leave the second write's raced read (60) standing.
    const second = useAppStore.getState().updateSettings({ fpsCap: 60 } as never);
    // The FIRST write settles first (not last): its read is superseded and,
    // with a write still in flight, it must not consume the queue either.
    releaseFirst();
    await first;
    expect(reads).toBe(1);
    expect(useAppStore.getState().settings).toMatchObject({ fpsCap: 60 });
    // The last settler (started after the arrival) settles: consumption
    // re-read runs and its value wins over both write reads and the
    // queued event payload.
    releaseSecond();
    await second;
    expect(reads).toBe(3);
    expect(useAppStore.getState().settings).toMatchObject({ fpsCap: 77, qualityPreset: 'queued-reread' });
  });

  it('fetchPublicCatalog: a newer failure restores the last success, then the older in-flight success still lands as the newest success', async () => {
    let calls = 0;
    let releaseOlder!: (catalog: unknown) => void;
    const olderGate = new Promise<unknown>((resolve) => { releaseOlder = resolve; });
    let rejectNewer!: (error: Error) => void;
    const newerGate = new Promise<unknown>((_resolve, reject) => { rejectNewer = reject; });
    invokeMock.mockImplementation(async (cmd: string) => {
      if (cmd === 'photo_fetch_public_catalog') {
        calls += 1;
        if (calls === 1) return [{ slug: 'seed' }];
        if (calls === 2) return olderGate;
        return newerGate;
      }
      return responses[cmd] ?? null;
    });
    // Establish a last-successful catalog to fall back to.
    await expect(useAppStore.getState().fetchPublicCatalog()).resolves.toEqual([{ slug: 'seed' }]);
    expect(useAppStore.getState().publicCatalog).toEqual([{ slug: 'seed' }]);
    // Mutate the published catalog to a DISTINCT value between the seed
    // success and the newer failure below: a failure path that merely
    // leaves state untouched (no explicit restore) would keep this
    // mutation, while the correct restore must overwrite it with the
    // last successful catalog (seed) — so the assertion after the
    // failure cannot pass by accident.
    useAppStore.setState({ publicCatalog: [{ slug: 'mutated-between' } as never] });
    expect(useAppStore.getState().publicCatalog).toEqual([{ slug: 'mutated-between' }]);
    // Overlapping fetches: older starts first, newer second.
    const older = useAppStore.getState().fetchPublicCatalog();
    const newer = useAppStore.getState().fetchPublicCatalog();
    const newerAssert = expect(newer).rejects.toThrow('catalog fetch down');
    // The NEWER fetch fails first: the failure propagates, but the seeded
    // catalog is restored (not discarded/defaulted).
    rejectNewer(new Error('catalog fetch down'));
    await newerAssert;
    expect(useAppStore.getState().publicCatalog).toEqual([{ slug: 'seed' }]);
    // The OLDER fetch then succeeds: it is the newest SUCCESS, so it lands
    // (a guard keyed on "a newer fetch started" would wrongly drop it and
    // strand the store on the seed).
    releaseOlder([{ slug: 'older' }]);
    await expect(older).resolves.toEqual([{ slug: 'older' }]);
    expect(useAppStore.getState().publicCatalog).toEqual([{ slug: 'older' }]);
  });

  it('fetchPublicCatalog: a stale success resolving after a NEWER success does not overwrite it (caller still gets its own value)', async () => {
    let calls = 0;
    let releaseOlder!: (catalog: unknown) => void;
    const olderGate = new Promise<unknown>((resolve) => { releaseOlder = resolve; });
    invokeMock.mockImplementation(async (cmd: string) => {
      if (cmd === 'photo_fetch_public_catalog') {
        calls += 1;
        if (calls === 1) return [{ slug: 'seed' }];
        if (calls === 2) return olderGate;
        return [{ slug: 'newer' }];
      }
      return responses[cmd] ?? null;
    });
    await useAppStore.getState().fetchPublicCatalog();
    const older = useAppStore.getState().fetchPublicCatalog();
    const newer = useAppStore.getState().fetchPublicCatalog();
    await expect(newer).resolves.toEqual([{ slug: 'newer' }]);
    expect(useAppStore.getState().publicCatalog).toEqual([{ slug: 'newer' }]);
    // The stale older success lands last: published state stays on the
    // newer catalog, while the older caller still receives what it fetched.
    releaseOlder([{ slug: 'older-stale' }]);
    await expect(older).resolves.toEqual([{ slug: 'older-stale' }]);
    expect(useAppStore.getState().publicCatalog).toEqual([{ slug: 'newer' }]);
  });

  it('a failed workshop download rejects without any restart or refresh invoke', async () => {
    invokeMock.mockRejectedValueOnce(new Error('Steam login required'));
    await expect(useAppStore.getState().downloadWorkshopItem('2841928371')).rejects.toThrow('Steam login required');
    expect(calls().map(([cmd]) => cmd)).toEqual(['steam_download_workshop_item']);
  });

  it('a failed settings write puts back what the backend has', async () => {
    useAppStore.setState({ settings: { fpsCap: 30 } as never });
    invokeMock.mockImplementation(async (cmd: string) => {
      if (cmd === 'settings_update') throw new Error('no');
      // Distinct from both the pre-write value (30) and the optimistic one (99) on
      // purpose: identical to the pre-write state would pass even if the re-read
      // never landed and the rollback just kept the old object.
      if (cmd === 'settings_get') return { fpsCap: 42, qualityPreset: 'backend' };
      return null;
    });
    await expect(useAppStore.getState().updateSettings({ fpsCap: 99 } as never)).rejects.toThrow('no');
    expect(useAppStore.getState().settings).toMatchObject({ fpsCap: 42, qualityPreset: 'backend' });
  });

  it('a failed apply still refreshes the display list', async () => {
    invokeMock.mockImplementation(async (cmd: string) => {
      if (cmd === 'monitor_apply_wallpaper') throw new Error('bad scene');
      if (cmd === 'monitors_list') return [{ monitorId: 'M1', userPaused: false, name: 'fresh' }];
      return null;
    });
    await expect(useAppStore.getState().applyMonitorSource('M1', { kind: 'photo_api' })).rejects.toThrow('bad scene');
    expect(useAppStore.getState().monitors[0]).toMatchObject({ name: 'fresh' });
  });

  it('cancelWorkshopDownload and exportPlaylists call their commands', async () => {
    await useAppStore.getState().cancelWorkshopDownload('123');
    await useAppStore.getState().exportPlaylists('/tmp/p.json', '{}');
    expect(calls()).toEqual([
      ['steam_cancel_download', { urlOrId: '123' }],
      ['playlist_export', { path: '/tmp/p.json', contents: '{}' }],
    ]);
  });

  it('mergeNewWallpapers keeps local edits and appends only new items', () => {
    const edited = { wallpaperId: 'a', userProperties: { x: 1 } } as never;
    const merged = mergeNewWallpapers([edited], [{ wallpaperId: 'a', userProperties: {} } as never, { wallpaperId: 'b' } as never]);
    expect(merged).toHaveLength(2);
    expect(merged[0]).toBe(edited);
    const same = [edited];
    expect(mergeNewWallpapers(same, [{ wallpaperId: 'a' } as never])).toBe(same);
  });

  it('legacyAlbumsToMigrate skips albums the backend already has', () => {
    const a = { albumSlug: 'a' } as never;
    const b = { albumSlug: 'b' } as never;
    expect(legacyAlbumsToMigrate([a, b], [a])).toEqual([b]);
  });

  it('legacyAlbumsToMigrate: distinct objects with the SAME slug are both migrated (slug-set membership, not identity)', () => {
    const first = { albumSlug: 'cape-horn', displayName: 'First copy' } as never;
    const second = { albumSlug: 'cape-horn', displayName: 'Second distinct object' } as never;
    expect(first).not.toBe(second);
    const migrated = legacyAlbumsToMigrate([first, second], []);
    expect(migrated).toEqual([first, second]);
    // Round-48: entries are single-read SNAPSHOT copies (prod
    // snapshotSavedAlbumFields), not the source objects — content
    // is pinned above; identity is explicitly NOT the contract.
    expect(migrated[0]).not.toBe(first);
    expect(migrated[1]).not.toBe(second);
    // With the slug known to the backend, BOTH distinct objects are skipped.
    expect(legacyAlbumsToMigrate([first, second], [{ albumSlug: 'cape-horn' } as never])).toEqual([]);
  });

  it('legacyAlbumsToMigrate retry set: a DISABLED legacy album is re-included while the backend copy is still enabled (isEnabled matrix)', () => {
    const disabledLocal = { albumSlug: 'retry-disabled', displayName: 'Retry', isEnabled: false } as never;
    const enabledLocal = { albumSlug: 'already-on', displayName: 'On', isEnabled: true } as never;
    const unflaggedLocal = { albumSlug: 'unflagged', displayName: 'Unflagged' } as never; // isEnabled undefined
    const backendEnabledRetry = { albumSlug: 'retry-disabled', displayName: 'Retry', isEnabled: true } as never;
    const backendDisabledRetry = { albumSlug: 'retry-disabled', displayName: 'Retry', isEnabled: false } as never;
    const backendEnabledOn = { albumSlug: 'already-on', displayName: 'On', isEnabled: true } as never;
    const backendDisabledOn = { albumSlug: 'already-on', displayName: 'On', isEnabled: false } as never;
    const backendEnabledUnflagged = { albumSlug: 'unflagged', displayName: 'Unflagged', isEnabled: true } as never;
    // The retry case the production comment documents: the first pass added
    // the album (enabled) but its disable toggle failed, so the next launch
    // must re-run add+toggle even though the backend already has the slug.
    const retried = legacyAlbumsToMigrate([disabledLocal], [backendEnabledRetry]);
    expect(retried).toEqual([disabledLocal]);
    expect(retried[0]).not.toBe(disabledLocal); // snapshot copy (round-48 prod)
    // Once the backend copy is disabled too, the retry is done: excluded.
    expect(legacyAlbumsToMigrate([disabledLocal], [backendDisabledRetry])).toEqual([]);
    // Enabled/unflagged legacy records never re-enter for a known slug,
    // whatever the backend copy's flag: only `isEnabled === false` retries.
    expect(legacyAlbumsToMigrate([enabledLocal], [backendEnabledOn])).toEqual([]);
    expect(legacyAlbumsToMigrate([enabledLocal], [backendDisabledOn])).toEqual([]);
    expect(legacyAlbumsToMigrate([unflaggedLocal], [backendEnabledUnflagged])).toEqual([]);
    // Unknown slugs migrate regardless of the legacy flag.
    expect(legacyAlbumsToMigrate([disabledLocal, enabledLocal], [])).toEqual([disabledLocal, enabledLocal]);
  });

  it('legacyAlbumsToMigrate: malformed entries (null / non-string slug) are dropped, valid ones kept', () => {
    const valid = { albumSlug: 'valid' } as never;
    const malformed = [
      null,
      undefined,
      {},
      { albumSlug: 42 },
      { albumSlug: null },
      { albumSlug: true },
      'a-plain-string',
      { displayName: 'no slug at all' },
    ] as never[];
    const migrated = legacyAlbumsToMigrate([valid, ...malformed], []);
    expect(migrated).toEqual([valid]);
    expect(migrated[0]).not.toBe(valid); // snapshot copy (round-48 prod)
    // Malformed entries also cannot resurrect a backend-known slug.
    expect(legacyAlbumsToMigrate([...malformed, { albumSlug: 'known' } as never], [{ albumSlug: 'known' } as never])).toEqual([]);
  });

  it('steamLogout clears the account and the sign-in surface, and drops late auth events', async () => {
    await useAppStore.getState().initAppListeners();
    useAppStore.setState({
      steamAccount: 'ian', steamSigningIn: true, authModalOpen: true,
      qrMatrix: [[true]], need2Fa: { kind: 'email', prompt: 'stale' } as never,
    });
    const attemptBefore = useAppStore.getState().steamLoginAttempt;
    await useAppStore.getState().steamLogout();
    expect(invokeMock).toHaveBeenCalledWith('steam_logout', undefined);
    expect(useAppStore.getState()).toMatchObject({
      steamAccount: null, steamSigningIn: false, authModalOpen: false, qrMatrix: null, need2Fa: null,
    });
    expect(useAppStore.getState().steamLoginAttempt).not.toBe(attemptBefore);
    // A late QR/2FA event from the pre-logout attempt must not resurrect the
    // surface even if signing-in state is re-seeded without a new start.
    useAppStore.setState({ steamSigningIn: true, authModalOpen: true });
    listeners.get('steam-auth://qr-matrix')!({ payload: { matrix: [[false]] } });
    expect(useAppStore.getState().qrMatrix).toBeNull();
    listeners.get('steam-auth://need-2fa')!({ payload: { kind: 'email', prompt: 'late' } });
    expect(useAppStore.getState().need2Fa).toBeNull();
  });

  it('steamLogout superseded by a sign-in that produced no account still clears the old account (and leaves the new attempt alone)', async () => {
    useAppStore.setState({ steamAccount: 'ian', steamSigningIn: false, authModalOpen: false });
    let releaseLogout!: () => void;
    const logoutGate = new Promise<void>((resolve) => { releaseLogout = resolve; });
    let releaseLogin!: (account: string) => void;
    const loginGate = new Promise<string>((resolve) => { releaseLogin = resolve; });
    invokeMock.mockImplementation(async (cmd: string) => {
      if (cmd === 'steam_logout') { await logoutGate; return null; }
      if (cmd === 'steam_login_qr') return loginGate;
      return responses[cmd] ?? null;
    });
    const loggingOut = useAppStore.getState().steamLogout();
    // A superseding sign-in starts while the sign-out is in flight and has
    // produced NO account yet (still pending): it owns the attempt/UI state.
    const loggingIn = useAppStore.getState().startSteamQrLogin();
    expect(useAppStore.getState()).toMatchObject({ steamSigningIn: true, authModalOpen: true });
    const loginAttempt = useAppStore.getState().steamLoginAttempt;
    releaseLogout();
    await loggingOut;
    // No-account superseding branch: the pre-logout account must not stay
    // displayed, but the new attempt's signing-in/modal/attempt are untouched.
    expect(useAppStore.getState()).toMatchObject({
      steamAccount: null, steamSigningIn: true, authModalOpen: true, steamLoginAttempt: loginAttempt,
    });
    // The superseding login can still land its account afterwards.
    releaseLogin('new-user');
    await loggingIn;
    expect(useAppStore.getState()).toMatchObject({ steamAccount: 'new-user', steamSigningIn: false, authModalOpen: false });
  });

  it('steamLogout superseded by a sign-in that LANDED first does not clear the new account', async () => {
    useAppStore.setState({ steamAccount: 'ian', steamSigningIn: false, authModalOpen: false });
    let releaseLogout!: () => void;
    const logoutGate = new Promise<void>((resolve) => { releaseLogout = resolve; });
    let releaseLogin!: (account: string) => void;
    const loginGate = new Promise<string>((resolve) => { releaseLogin = resolve; });
    invokeMock.mockImplementation(async (cmd: string) => {
      if (cmd === 'steam_logout') { await logoutGate; return null; }
      if (cmd === 'steam_login_qr') return loginGate;
      return responses[cmd] ?? null;
    });
    const loggingOut = useAppStore.getState().steamLogout();
    const loggingIn = useAppStore.getState().startSteamQrLogin();
    expect(useAppStore.getState()).toMatchObject({ steamSigningIn: true, authModalOpen: true });
    // The superseding sign-in LANDS its account while the sign-out is still
    // in flight (epoch bumped, account changed from the pre-logout one).
    releaseLogin('new-user');
    await loggingIn;
    expect(useAppStore.getState()).toMatchObject({ steamAccount: 'new-user', steamSigningIn: false, authModalOpen: false });
    const landedAttempt = useAppStore.getState().steamLoginAttempt;
    // The stale sign-out settles now: the landed-account branch must leave
    // the new account (and the attempt/modal state) untouched — clearing
    // here is the exact bug the no-account branch above guards the other way.
    releaseLogout();
    await loggingOut;
    expect(useAppStore.getState()).toMatchObject({
      steamAccount: 'new-user', steamSigningIn: false, authModalOpen: false, steamLoginAttempt: landedAttempt,
    });
  });

  it('steamLogout superseded by a sign-in that landed the SAME account name does not clear it', async () => {
    // Same-name variant of the landed-login pin above: the superseding
    // sign-in lands 'ian' — byte-identical to the pre-logout account. A guard
    // comparing NAMES would read it as "still the old account" and clear it
    // when the stale sign-out settles; only the landed-epoch distinguishes a
    // fresh landing of the same string, and that landing must be kept.
    useAppStore.setState({ steamAccount: 'ian', steamSigningIn: false, authModalOpen: false });
    let releaseLogout!: () => void;
    const logoutGate = new Promise<void>((resolve) => { releaseLogout = resolve; });
    let releaseLogin!: (account: string) => void;
    const loginGate = new Promise<string>((resolve) => { releaseLogin = resolve; });
    invokeMock.mockImplementation(async (cmd: string) => {
      if (cmd === 'steam_logout') { await logoutGate; return null; }
      if (cmd === 'steam_login_qr') return loginGate;
      return responses[cmd] ?? null;
    });
    const loggingOut = useAppStore.getState().steamLogout();
    const loggingIn = useAppStore.getState().startSteamQrLogin();
    expect(useAppStore.getState()).toMatchObject({ steamSigningIn: true, authModalOpen: true });
    releaseLogin('ian');
    await loggingIn;
    expect(useAppStore.getState()).toMatchObject({ steamAccount: 'ian', steamSigningIn: false, authModalOpen: false });
    const landedAttempt = useAppStore.getState().steamLoginAttempt;
    releaseLogout();
    await loggingOut;
    expect(useAppStore.getState()).toMatchObject({
      steamAccount: 'ian', steamSigningIn: false, authModalOpen: false, steamLoginAttempt: landedAttempt,
    });
  });

  it('surfaces Steam auth failures in steamAuthError instead of throwing', async () => {
    invokeMock.mockRejectedValueOnce(new Error('bad password'));
    await useAppStore.getState().submitSteamCredentials('ian', 'x');
    expect(useAppStore.getState().steamAuthError).toBe('bad password');
  });
});

describe('store → listen() event wiring', () => {
  it('init with a STALE restored selectedMonitorId: the fallback repair is NOT broadcast (init-emit suppression branch)', async () => {
    const { emit } = await import('@tauri-apps/api/event');
    const emitMock = vi.mocked(emit);
    emitMock.mockClear();
    // Seed a restored (localStorage) selection the backend does not know
    // (a stale pre-migration GDI name; monitors_list serves only M1)
    // BEFORE initAppListeners captures its pre-repair restored id.
    useAppStore.setState({ selectedMonitorId: 'STALE-GDI-name' });
    const unlisten = await useAppStore.getState().initAppListeners();
    try {
      // The load repairs the selection to the monitors[0] fallback…
      expect(useAppStore.getState().selectedMonitorId).toBe('M1');
      // …but NO ui://selected-monitor broadcast of that fallback (or of the
      // stale id) may fire: broadcasting the fallback as a restored
      // selection would overwrite the backend's own migrated selection
      // (useAppStore init-emit guard: only a KEPT restored id emits).
      const broadcasts = emitMock.mock.calls.filter(([event]) => event === 'ui://selected-monitor');
      expect(broadcasts).toEqual([]);
      expect(localStorage.getItem('truongpaper.selectedMonitor') ?? '').not.toContain('M1');
    } finally {
      unlisten();
    }
    // Positive contrast: a restored id the landing KEEPS (known monitor)
    // DOES emit exactly once at init — so the suppression above is the
    // branch, not a dead emit path.
    emitMock.mockClear();
    useAppStore.setState({ selectedMonitorId: 'M1' });
    const unlisten2 = await useAppStore.getState().initAppListeners();
    try {
      const broadcasts = emitMock.mock.calls.filter(([event]) => event === 'ui://selected-monitor');
      expect(broadcasts).toHaveLength(1);
      expect(broadcasts[0][1]).toMatchObject({ monitorId: 'M1' });
    } finally {
      unlisten2();
    }
  });

  it('subscribes to all IPC events and applies payloads', async () => {
    const unlisten = await useAppStore.getState().initAppListeners();
    expect([...listeners.keys()].sort()).toEqual(
      [
        'monitors://changed',
        'photo-queue://updated',
        'playback://pause-changed',
        'policy://state-changed',
        'settings://changed',
        'steam-auth://need-2fa',
        'steam-auth://qr-matrix',
        'steam-download://progress',
        'system-power',
        'ui://selected-monitor',
        'wallpaper://changed',
        'wallpaper://diagnostics',
        'wallpaper://error',
        'wallpaper://loaded',
        'wallpaper://span-unsupported',
      ].sort()
    );

    // A QR from a closed or replaced sign-in must not reopen the window.
    listeners.get('steam-auth://qr-matrix')!({ payload: { matrix: [[true]] } });
    expect(useAppStore.getState()).toMatchObject({ qrMatrix: null, authModalOpen: false });
    useAppStore.setState({ steamSigningIn: true, authModalOpen: true });
    listeners.get('steam-auth://qr-matrix')!({ payload: { matrix: [[true]] } });
    expect(useAppStore.getState()).toMatchObject({ qrMatrix: [[true]], authModalOpen: true });

    listeners.get('policy://state-changed')!({ payload: { monitorId: 'M1', state: 'paused_battery' } });
    expect(useAppStore.getState().policyStateByMonitor).toEqual({ M1: 'paused_battery' });

    listeners.get('settings://changed')!({ payload: { skipMismatchedOrientation: false } });
    expect(useAppStore.getState().settings?.skipMismatchedOrientation).toBe(false);

    listeners.get('wallpaper://span-unsupported')!({ payload: { monitorId: 'M1', wallpaperId: 'workshop:1', message: 'x' } });
    expect(useFeedback.getState().toasts.at(-1)).toMatchObject({ tone: 'info', message: expect.stringContaining("can't span") });
    // Round-29 #6 dedup leg + round-30 #2 (honest prod semantics): the
    // dedup record is a SINGLE last-key slot (`lastSpanToast` in
    // useAppStore), NOT a per-wallpaper map — it suppresses only a repeat
    // of the MOST RECENTLY toasted key within the window. A second
    // span-unsupported for the SAME wallpaper back-to-back (another
    // display reporting the same load) toasts nothing; a DIFFERENT
    // wallpaper toasts again AND evicts the slot, so the first wallpaper
    // re-toasts after the intervening one (A→B→A). Relative counts:
    // earlier legs in this test may already have pushed span toasts into
    // the shared module slot, so compare deltas from here.
    const spanToasts = () => useFeedback.getState().toasts.filter((t) => t.message.includes("can't span")).length;
    const spanBefore = spanToasts();
    listeners.get('wallpaper://span-unsupported')!({ payload: { monitorId: 'M2', wallpaperId: 'workshop:1', message: 'x' } });
    expect(spanToasts()).toBe(spanBefore); // same wallpaper, consecutive: deduped by the slot
    listeners.get('wallpaper://span-unsupported')!({ payload: { monitorId: 'M1', wallpaperId: 'workshop:span-other', message: 'x' } });
    expect(spanToasts()).toBe(spanBefore + 1); // different wallpaper: second toast (slot now holds span-other)
    // A→B→A within the window: the single slot was evicted by B, so A
    // RE-TOASTS — pinning this corrects the old "once per wallpaper"
    // claim (a per-wallpaper map mutant would dedup here and fail).
    listeners.get('wallpaper://span-unsupported')!({ payload: { monitorId: 'M2', wallpaperId: 'workshop:1', message: 'x' } });
    expect(spanToasts()).toBe(spanBefore + 2); // A re-toasts after intervening B (single-slot semantics)
    listeners.get('wallpaper://span-unsupported')!({ payload: { monitorId: 'M1', wallpaperId: 'workshop:1', message: 'x' } });
    expect(spanToasts()).toBe(spanBefore + 2); // consecutive A again: deduped by the slot

    listeners.get('system-power')!({ payload: { kind: 'pause', reason: 'lock' } });
    expect(useAppStore.getState().monitors[0].userPaused).toBe(false);
    expect(useAppStore.getState().systemPowerReasons).toEqual(['lock']);

    const photo = { id: 'x', albumSlug: 'a' };
    const playlist = { kind: 'playlist', playlistId: 'mixed' };
    const video = { wallpaperId: 'workshop:3836199874', title: 'Video test', type: 'video' };
    const wallpaperChanged = listeners.get('wallpaper://changed')!;
    wallpaperChanged({ payload: { monitorId: 'M1', source: playlist, currentItem: video, transitionUsed: 'crossfade' } });
    expect(useAppStore.getState().monitors[0]).toMatchObject({ activeSource: playlist, activeWallpaperId: video.wallpaperId });
    expect(useAppStore.getState().photoStatus?.currentPhotoByMonitor.M1).toBeNull();
    expect(useAppStore.getState().wallpapers).toContainEqual(video);

    const photos = { kind: 'photo_api' };
    wallpaperChanged({ payload: { monitorId: 'M1', source: photos, currentItem: photo, transitionUsed: 'crossfade' } });
    expect(useAppStore.getState().monitors[0]).toMatchObject({ activeSource: photos, activeWallpaperId: null });
    expect(useAppStore.getState().photoStatus?.currentPhotoByMonitor.M1).toEqual(photo);

    invokeMock.mockClear();
    listeners.get('steam-download://progress')!({ payload: { workshopId: '1', title: 't', progressPercent: 100, state: 'completed' } });
    expect(useAppStore.getState().downloadsById['1'].state).toBe('completed');
    expect(invokeMock).toHaveBeenCalledWith('library_list_wallpapers', undefined);

    // monitors://changed must drive a refreshLive (monitors + photo status
    // re-read), not just be subscribed to.
    invokeMock.mockImplementation(async (cmd: string) => {
      if (cmd === 'monitors_list') return [{ monitorId: 'M1', userPaused: false, name: 'live-updated' }];
      if (cmd === 'photo_get_status') return { ...status, cachedBytes: 999 };
      return responses[cmd] ?? null;
    });
    invokeMock.mockClear();
    listeners.get('monitors://changed')!({ payload: undefined });
    await vi.waitFor(() => expect(useAppStore.getState().monitors[0]).toMatchObject({ name: 'live-updated' }));
    expect(calls()).toContainEqual(['monitors_list', undefined]);
    expect(calls()).toContainEqual(['photo_get_status', undefined]);
    expect(useAppStore.getState().photoStatus?.cachedBytes).toBe(999);

    // photo-queue://updated must land its payload as photoStatus directly —
    // no refetch (the payload IS the new status).
    const queuedStatus = { ...status, cachedBytes: 555, currentPhotoByMonitor: { M1: { id: 'fresh-photo' } } };
    invokeMock.mockClear();
    listeners.get('photo-queue://updated')!({ payload: queuedStatus });
    await vi.waitFor(() => expect(useAppStore.getState().photoStatus).toEqual(queuedStatus));
    expect(invokeMock).not.toHaveBeenCalled();

    unlisten();
    // Spy count must equal the DISTINCT subscribed keys (15): a duplicated
    // listen for one event (16 spies over 15 keys — the Map would silently
    // keep the last callback) passes an every(length===1) check alone, so
    // pin the count against the key set AND each spy's single call.
    expect(listeners.size).toBe(15);
    expect(unlistenSpies.length).toBe(listeners.size);
    expect(unlistenSpies.every((s) => s.mock.calls.length === 1)).toBe(true);
  });

  it('download-complete landing preserves a favorite that landed fresher during its list fetch', async () => {
    await useAppStore.getState().initAppListeners();
    useAppStore.setState({
      wallpapers: [
        { wallpaperId: 'workshop:1', workshopId: '1', isFavorite: false, userProperties: {}, adjustments: {} } as never,
      ],
    });
    let releaseList!: (listed: unknown) => void;
    const listGate = new Promise<unknown>((resolve) => { releaseList = resolve; });
    invokeMock.mockImplementation(async (cmd: string) => {
      if (cmd === 'library_list_wallpapers') return listGate;
      return responses[cmd] ?? null;
    });
    listeners.get('steam-download://progress')!({ payload: { workshopId: '9', title: 'New', progressPercent: 100, state: 'completed' } });
    expect(useAppStore.getState().downloadsById['9'].state).toBe('completed');
    // Fresher local data lands while the completed-download list fetch is in
    // flight: the favorite mark (with its epoch bump) is newer than the
    // snapshot that fetch will return.
    await useAppStore.getState().setWallpaperFavorite('workshop:1', true);
    expect(useAppStore.getState().wallpapers[0].isFavorite).toBe(true);
    // The stale snapshot: workshop:1 unfavorited, plus the just-downloaded 9.
    releaseList([
      { wallpaperId: 'workshop:1', workshopId: '1', isFavorite: false, userProperties: {}, adjustments: {} },
      { wallpaperId: 'workshop:9', workshopId: '9', isFavorite: false, userProperties: {}, adjustments: {} },
    ]);
    // Await the actual landing (the downloaded item is added even when stale).
    await vi.waitFor(() => expect(useAppStore.getState().wallpapers.some((w) => w.wallpaperId === 'workshop:9')).toBe(true));
    await Promise.resolve();
    // The fresher favorite survived; only the missing download was added.
    expect(useAppStore.getState().wallpapers.find((w) => w.wallpaperId === 'workshop:1')?.isFavorite).toBe(true);
    expect(useAppStore.getState().wallpapers.map((w) => w.wallpaperId)).toContain('workshop:9');
  });

  it('download-complete landing does not resurrect a wallpaper deleted during its list fetch', async () => {
    await useAppStore.getState().initAppListeners();
    useAppStore.setState({
      wallpapers: [
        { wallpaperId: 'workshop:1', workshopId: '1', isFavorite: false, userProperties: {}, adjustments: {} } as never,
        { wallpaperId: 'workshop:2', workshopId: '2', isFavorite: false, userProperties: {}, adjustments: {} } as never,
      ],
    });
    let releaseList!: (listed: unknown) => void;
    const listGate = new Promise<unknown>((resolve) => { releaseList = resolve; });
    invokeMock.mockImplementation(async (cmd: string) => {
      if (cmd === 'library_list_wallpapers') return listGate;
      return responses[cmd] ?? null;
    });
    listeners.get('steam-download://progress')!({ payload: { workshopId: '9', title: 'New', progressPercent: 100, state: 'completed' } });
    // Fresher local data lands during the fetch: workshop:2 is deleted.
    await useAppStore.getState().deleteWallpaper('workshop:2');
    expect(useAppStore.getState().wallpapers.map((w) => w.wallpaperId)).toEqual(['workshop:1']);
    // The stale snapshot (read before the delete) still lists workshop:2.
    releaseList([
      { wallpaperId: 'workshop:1', workshopId: '1', isFavorite: false, userProperties: {}, adjustments: {} },
      { wallpaperId: 'workshop:2', workshopId: '2', isFavorite: false, userProperties: {}, adjustments: {} },
      { wallpaperId: 'workshop:9', workshopId: '9', isFavorite: false, userProperties: {}, adjustments: {} },
    ]);
    await vi.waitFor(() => expect(useAppStore.getState().wallpapers.some((w) => w.wallpaperId === 'workshop:9')).toBe(true));
    await Promise.resolve();
    expect(useAppStore.getState().wallpapers.map((w) => w.wallpaperId)).not.toContain('workshop:2');
    expect(useAppStore.getState().wallpapers.map((w) => w.wallpaperId)).toContain('workshop:1');
  });

  it('download-complete landing does not resurrect the DOWNLOADED wallpaper deleted during its list fetch', async () => {
    await useAppStore.getState().initAppListeners();
    // The just-downloaded wallpaper (9) is present when the completion fetch
    // starts, then deleted mid-flight. The stale snapshot still lists it;
    // the landing must not resurrect it (the tombstone/present-at-start
    // guard for the downloaded item itself, not just for a bystander item).
    useAppStore.setState({
      wallpapers: [
        { wallpaperId: 'workshop:1', workshopId: '1', isFavorite: false, userProperties: {}, adjustments: {} } as never,
        { wallpaperId: 'workshop:9', workshopId: '9', isFavorite: false, userProperties: {}, adjustments: {} } as never,
      ],
    });
    let releaseList!: (listed: unknown) => void;
    const listGate = new Promise<unknown>((resolve) => { releaseList = resolve; });
    invokeMock.mockImplementation(async (cmd: string) => {
      if (cmd === 'library_list_wallpapers') return listGate;
      return responses[cmd] ?? null;
    });
    listeners.get('steam-download://progress')!({ payload: { workshopId: '9', title: 'New', progressPercent: 100, state: 'completed' } });
    // Deleted mid-fetch (the tombstone lands after fetch start).
    await useAppStore.getState().deleteWallpaper('workshop:9');
    expect(useAppStore.getState().wallpapers.map((w) => w.wallpaperId)).toEqual(['workshop:1']);
    // Landing sentinel: a SECOND completed download (fresh id, never
    // deleted) whose fetch queues on the same gate AFTER the first
    // handler's. Its `then` therefore runs only after the first landing
    // has fully processed, and only its landing adds the sentinel item —
    // waiting for it (not fixed microtask ticks, and not
    // downloadsById['9'], already 'completed' before the fetch resolved)
    // proves the stale landing actually ran; a resurrection one tick
    // later can no longer pass vacuously.
    listeners.get('steam-download://progress')!({ payload: { workshopId: '777001', title: 'Sentinel', progressPercent: 100, state: 'completed' } });
    releaseList([
      { wallpaperId: 'workshop:1', workshopId: '1', isFavorite: false, userProperties: {}, adjustments: {} },
      { wallpaperId: 'workshop:9', workshopId: '9', isFavorite: false, userProperties: {}, adjustments: {} },
      { wallpaperId: 'workshop:777001', workshopId: '777001', isFavorite: false, userProperties: {}, adjustments: {} },
    ]);
    await vi.waitFor(() => expect(useAppStore.getState().wallpapers.map((w) => w.wallpaperId)).toContain('workshop:777001'));
    // No resurrection of the deleted download; the untouched item and the
    // sentinel stay (the sentinel proves the landing pass completed).
    expect(useAppStore.getState().wallpapers.map((w) => w.wallpaperId)).toEqual(['workshop:1', 'workshop:777001']);
  });

  it('download-complete landing does not resurrect a wallpaper ABSENT at fetch start but deleted mid-flight (tombstone only)', async () => {
    await useAppStore.getState().initAppListeners();
    // Absent-at-start variant of the pin above: workshop:424242 is NOT in
    // the local list when the completion fetch starts, so the
    // present-at-start guard cannot be what saves it — only the
    // deleteWallpaper tombstone recorded mid-flight (deleteWallpaper
    // tombstones unconditionally, even for an id not currently shown)
    // distinguishes "deleted during flight" from a genuine never-present
    // download that must be added. (A fresh id: the tombstone set is
    // module-level and the pin above already tombstoned workshop:9.)
    useAppStore.setState({
      wallpapers: [
        { wallpaperId: 'workshop:1', workshopId: '1', isFavorite: false, userProperties: {}, adjustments: {} } as never,
      ],
    });
    let releaseList!: (listed: unknown) => void;
    const listGate = new Promise<unknown>((resolve) => { releaseList = resolve; });
    invokeMock.mockImplementation(async (cmd: string) => {
      if (cmd === 'library_list_wallpapers') return listGate;
      return responses[cmd] ?? null;
    });
    listeners.get('steam-download://progress')!({ payload: { workshopId: '424242', title: 'New', progressPercent: 100, state: 'completed' } });
    await useAppStore.getState().deleteWallpaper('workshop:424242');
    expect(useAppStore.getState().wallpapers.map((w) => w.wallpaperId)).toEqual(['workshop:1']);
    // Landing sentinel (fresh id): a second completed download queued on
    // the same gate behind the first handler — waiting for ITS item (only
    // the second landing adds it) proves the first landing finished, so
    // the resurrection check below cannot pass on fixed ticks alone.
    listeners.get('steam-download://progress')!({ payload: { workshopId: '777002', title: 'Sentinel', progressPercent: 100, state: 'completed' } });
    releaseList([
      { wallpaperId: 'workshop:1', workshopId: '1', isFavorite: false, userProperties: {}, adjustments: {} },
      { wallpaperId: 'workshop:424242', workshopId: '424242', isFavorite: false, userProperties: {}, adjustments: {} },
      { wallpaperId: 'workshop:777002', workshopId: '777002', isFavorite: false, userProperties: {}, adjustments: {} },
    ]);
    await vi.waitFor(() => expect(useAppStore.getState().wallpapers.map((w) => w.wallpaperId)).toContain('workshop:777002'));
    expect(useAppStore.getState().wallpapers.map((w) => w.wallpaperId)).toEqual(['workshop:1', 'workshop:777002']);
  });

  it('download-complete landing is stale when a loadAll landed during its fetch (favorite from the load survives)', async () => {
    await useAppStore.getState().initAppListeners();
    useAppStore.setState({
      wallpapers: [
        { wallpaperId: 'workshop:1', workshopId: '1', isFavorite: false, userProperties: {}, adjustments: {} } as never,
      ],
    });
    let releaseList!: (listed: unknown) => void;
    const listGate = new Promise<unknown>((resolve) => { releaseList = resolve; });
    let listCalls = 0;
    invokeMock.mockImplementation(async (cmd: string) => {
      if (cmd === 'library_list_wallpapers') {
        listCalls += 1;
        if (listCalls === 1) return listGate; // the download-complete fetch, held
        // The loadAll fetch reads a FAVORITED workshop:1.
        return [{ wallpaperId: 'workshop:1', workshopId: '1', isFavorite: true, userProperties: {}, adjustments: {} }];
      }
      return responses[cmd] ?? null;
    });
    listeners.get('steam-download://progress')!({ payload: { workshopId: '9', title: 'New', progressPercent: 100, state: 'completed' } });
    // A full load LANDS during the download fetch (its landing bumps the
    // wallpapers landed-epoch, making the download snapshot stale).
    await useAppStore.getState().refreshAll();
    expect(useAppStore.getState().wallpapers.find((w) => w.wallpaperId === 'workshop:1')?.isFavorite).toBe(true);
    // The stale download snapshot (read before the load) says unfavorited.
    releaseList([
      { wallpaperId: 'workshop:1', workshopId: '1', isFavorite: false, userProperties: {}, adjustments: {} },
      { wallpaperId: 'workshop:9', workshopId: '9', isFavorite: false, userProperties: {}, adjustments: {} },
    ]);
    await vi.waitFor(() => expect(useAppStore.getState().wallpapers.some((w) => w.wallpaperId === 'workshop:9')).toBe(true));
    await Promise.resolve();
    // The load's fresher favorite survived; only the missing download added.
    expect(useAppStore.getState().wallpapers.find((w) => w.wallpaperId === 'workshop:1')?.isFavorite).toBe(true);
    expect(useAppStore.getState().wallpapers.map((w) => w.wallpaperId)).toContain('workshop:9');
  });

  it('write-error recovery during its fetch preserves data landed fresher mid-fetch and still rolls back the failed item', async () => {
    useAppStore.setState({
      wallpapers: [
        { wallpaperId: 'workshop:1', workshopId: '1', isFavorite: false, userProperties: { rain_speed: 1 }, adjustments: {} } as never,
        { wallpaperId: 'workshop:2', workshopId: '2', isFavorite: false, userProperties: {}, adjustments: {} } as never,
      ],
    });
    let releaseList!: (listed: unknown) => void;
    const listGate = new Promise<unknown>((resolve) => { releaseList = resolve; });
    invokeMock.mockImplementation(async (cmd: string) => {
      if (cmd === 'monitor_update_property') throw new Error('write refused');
      if (cmd === 'library_list_wallpapers') return listGate;
      return responses[cmd] ?? null;
    });
    const writing = useAppStore.getState().updateWallpaperProperty('workshop:1', 'rain_speed', 9.9);
    expect(useAppStore.getState().wallpapers[0].userProperties.rain_speed).toBe(9.9);
    // The debounced write fails, recovery sets writeError and fetches the
    // backend list (held). Fresher data lands DURING that fetch: workshop:2
    // is favorited.
    await vi.waitFor(() => expect(invokeMock.mock.calls.some(([cmd]) => cmd === 'library_list_wallpapers')).toBe(true));
    await useAppStore.getState().setWallpaperFavorite('workshop:2', true);
    expect(useAppStore.getState().wallpapers.find((w) => w.wallpaperId === 'workshop:2')?.isFavorite).toBe(true);
    // The recovery snapshot predates the favorite but carries the backend's
    // rolled-back rain_speed for the failed item.
    releaseList([
      { wallpaperId: 'workshop:1', workshopId: '1', isFavorite: false, userProperties: { rain_speed: 1 }, adjustments: {} },
      { wallpaperId: 'workshop:2', workshopId: '2', isFavorite: false, userProperties: {}, adjustments: {} },
    ]);
    await expect(writing).rejects.toThrow('write refused');
    const wallpapers = useAppStore.getState().wallpapers;
    // Failed item rolled back to the backend value…
    expect(wallpapers.find((w) => w.wallpaperId === 'workshop:1')!.userProperties.rain_speed).toBe(1);
    // …while the fresher mid-fetch favorite on the other item is preserved
    // (the stale wholesale merge must not land).
    expect(wallpapers.find((w) => w.wallpaperId === 'workshop:2')?.isFavorite).toBe(true);
    expect(useAppStore.getState().writeError).toContain('write refused');
  });

  it('gates QR events by the attempt token from a real login start, and ignores stale events from a cancelled attempt', async () => {
    await useAppStore.getState().initAppListeners();
    // Start a REAL sign-in (through the action, not by seeding signing-in
    // flags): the attempt token is now the run's token, not 0.
    let releaseLogin!: (account: string) => void;
    const loginGate = new Promise<string>((resolve) => { releaseLogin = resolve; });
    invokeMock.mockImplementation(async (cmd: string) => {
      if (cmd === 'steam_login_qr') return loginGate;
      return responses[cmd] ?? null;
    });
    const pendingLogin = useAppStore.getState().startSteamQrLogin();
    // The action set the attempt synchronously before awaiting the invoke.
    expect(useAppStore.getState().steamSigningIn).toBe(true);
    expect(useAppStore.getState().steamLoginAttempt).not.toBe(0);
    const qr = listeners.get('steam-auth://qr-matrix')!;
    // A QR from the live attempt applies…
    qr({ payload: { matrix: [[true]] } });
    expect(useAppStore.getState().qrMatrix).toEqual([[true]]);
    // …then the attempt is cancelled: the modal close bumps the token and
    // clears the live-attempt pointer.
    useAppStore.getState().closeSteamAuthModal();
    expect(useAppStore.getState()).toMatchObject({ authModalOpen: false, qrMatrix: null, steamSigningIn: false });
    // A stale event from the cancelled attempt arriving after the flags are
    // re-seeded signing-in/open (without a new real start) must be ignored:
    // the cancelled attempt token no longer matches any live attempt.
    useAppStore.setState({ steamSigningIn: true, authModalOpen: true });
    qr({ payload: { matrix: [[false, true]] } });
    expect(useAppStore.getState().qrMatrix).toBeNull();
    listeners.get('steam-auth://need-2fa')!({ payload: { kind: 'email', prompt: 'stale prompt' } });
    expect(useAppStore.getState().need2Fa).toBeNull();
    // The cancelled login resolving late must not reopen or sign in either.
    releaseLogin('ian');
    await pendingLogin;
    expect(useAppStore.getState()).toMatchObject({ steamAccount: null, qrMatrix: null, need2Fa: null });
  });

  it('does not listen for tray menu events (the Rust side acts on them directly)', async () => {
    await useAppStore.getState().initAppListeners();
    expect(listeners.has('tray://next-requested')).toBe(false);
    expect(listeners.has('tray://toggle-pause-requested')).toBe(false);
  });
});

describe('shared display selection', () => {
  it('persists, emits to other windows and applies incoming selections without echoing', async () => {
    const { emit } = await import('@tauri-apps/api/event');
    const emitMock = vi.mocked(emit);
    await useAppStore.getState().initAppListeners();
    emitMock.mockClear();

    useAppStore.getState().selectMonitor('M2');
    expect(useAppStore.getState().selectedMonitorId).toBe('M2');
    expect(emitMock).toHaveBeenCalledWith('ui://selected-monitor', expect.objectContaining({ monitorId: 'M2', seq: expect.any(Number) }));
    expect(JSON.parse(localStorage.getItem('truongpaper.selectedMonitor')!)).toBe('M2');

    emitMock.mockClear();
    listeners.get('ui://selected-monitor')!({ payload: { monitorId: 'M3' } });
    expect(useAppStore.getState().selectedMonitorId).toBe('M3');
    // Incoming (peer) selections persist locally too, not just local picks:
    // a restart must restore the peer's monitor, so the listener writes the
    // same localStorage key selectMonitor writes.
    expect(JSON.parse(localStorage.getItem('truongpaper.selectedMonitor')!)).toBe('M3');
    expect(emitMock).not.toHaveBeenCalled();
    // The originating window also receives its own event: a no-op.
    listeners.get('ui://selected-monitor')!({ payload: { monitorId: 'M3' } });
    expect(emitMock).not.toHaveBeenCalled();
  });

  it('applies a newer-seq selected-monitor event and ignores stale seqs (equal seq applies only across monitors)', async () => {
    const { emit } = await import('@tauri-apps/api/event');
    const emitMock = vi.mocked(emit);
    await useAppStore.getState().initAppListeners();
    emitMock.mockClear();
    useAppStore.getState().selectMonitor('M2');
    const seq = (emitMock.mock.calls.find(([event]) => event === 'ui://selected-monitor')?.[1] as { seq: number }).seq;
    emitMock.mockClear();
    const handler = listeners.get('ui://selected-monitor')!;
    // A newer seq applies (without echoing a fresh event back out).
    handler({ payload: { monitorId: 'M3', seq: seq + 1 } });
    expect(useAppStore.getState().selectedMonitorId).toBe('M3');
    expect(emitMock).not.toHaveBeenCalled();
    // A stale seq (and an equal one) must not revert the newer selection:
    // deleting the seq guard would let a late-arriving older event win.
    handler({ payload: { monitorId: 'M4', seq } });
    expect(useAppStore.getState().selectedMonitorId).toBe('M3');
    // Equal seq with a DIFFERENT monitor applies (backend/tray re-emits
    // reuse the seq for a changed selection); an equal-seq SAME-monitor
    // echo is the dropped case.
    handler({ payload: { monitorId: 'M5', seq: seq + 1 } });
    expect(useAppStore.getState().selectedMonitorId).toBe('M5');
    handler({ payload: { monitorId: 'M5', seq: seq + 1 } });
    expect(useAppStore.getState().selectedMonitorId).toBe('M5');
    // Equal-seq same-monitor drop, observable: diverge the CURRENT
    // selection from the last-applied monitor (M5) first, then replay the
    // equal-seq M5 echo. If the equal-seq same-monitor guard were deleted,
    // the replay would pass the remaining checks (M5 is not the current
    // selection) and revert the diverged M6 selection — with the guard it
    // is dropped and M6 stands.
    useAppStore.setState({ selectedMonitorId: 'M6' });
    handler({ payload: { monitorId: 'M5', seq: seq + 1 } });
    expect(useAppStore.getState().selectedMonitorId).toBe('M6');
    // The next newer seq applies again.
    handler({ payload: { monitorId: 'M7', seq: seq + 2 } });
    expect(useAppStore.getState().selectedMonitorId).toBe('M7');
    expect(emitMock).not.toHaveBeenCalled();
    // Garbage payloads are ignored ENTIRELY (no selection change AND no seq
    // record): blank/whitespace-padded/non-string monitorId, and
    // negative/float/string seq. Each garbage leg carries a HIGH seq so
    // that, if it were recorded, the modest legitimate seq+3 below would
    // be blocked as stale — its landing proves no garbage token was
    // recorded. Round-30 #5: the whitespace-PADDED legs are the
    // load-bearing trim pin (`monitorId.trim() !== monitorId`): padded
    // ids with otherwise-valid high seqs must neither land nor record —
    // deleting the trim-equality check would apply ' M-Padded' here and
    // block seq+3 below. (The seq:-1 leg can only pin non-APPLICATION:
    // -1 is below the already-applied seq, so the stale guard drops it
    // either way and its non-recording is not observable — the high-seq
    // legs above carry the non-recording proof.)
    for (const garbage of [
      { monitorId: '   ', seq: seq + 900 },
      { monitorId: 42, seq: seq + 901 },
      { monitorId: null, seq: seq + 902 },
      { monitorId: 'GARBAGE', seq: -1 },
      { monitorId: 'GARBAGE', seq: seq + 903.5 },
      { monitorId: 'GARBAGE', seq: String(seq + 904) },
      { monitorId: 'GARBAGE', seq: Number.NaN },
      { monitorId: ' M-Padded-Lead', seq: seq + 905 },
      { monitorId: 'M-Padded-Trail ', seq: seq + 906 },
      { monitorId: '\tM-Padded-Tab\t', seq: seq + 907 },
      null,
      undefined,
    ] as never[]) {
      handler({ payload: garbage });
      expect(useAppStore.getState().selectedMonitorId, JSON.stringify(garbage)).toBe('M7');
    }
    expect(emitMock).not.toHaveBeenCalled();
    handler({ payload: { monitorId: 'M8', seq: seq + 3 } });
    expect(useAppStore.getState().selectedMonitorId).toBe('M8');
    // Minting is monotonic past a PEER-APPLIED token: after applying a
    // far-future peer seq, our next local mint must be strictly greater
    // than it (else the peer would drop our re-emit as stale), and a second
    // mint strictly greater than the first.
    handler({ payload: { monitorId: 'Mpeer', seq: seq + 1000 } });
    expect(useAppStore.getState().selectedMonitorId).toBe('Mpeer');
    emitMock.mockClear();
    useAppStore.getState().selectMonitor('Mlocal');
    const minted1 = (emitMock.mock.calls.find(([e]) => e === 'ui://selected-monitor')?.[1] as { monitorId: string; seq: number }).seq;
    expect(minted1).toBeGreaterThan(seq + 1000);
    emitMock.mockClear();
    useAppStore.getState().selectMonitor('Mlocal2');
    const minted2 = (emitMock.mock.calls.find(([e]) => e === 'ui://selected-monitor')?.[1] as { monitorId: string; seq: number }).seq;
    expect(minted2).toBeGreaterThan(minted1);
  });

  it('records wallpaper errors and scene reports from events', async () => {
    await useAppStore.getState().initAppListeners();
    listeners.get('wallpaper://error')!({ payload: { monitorId: 'M1', wallpaperId: 'workshop:1', message: 'bad' } });
    expect(useAppStore.getState().wallpaperErrors.M1).toEqual({ wallpaperId: 'workshop:1', message: 'bad' });
    listeners.get('wallpaper://diagnostics')!({ payload: { monitorId: 'M1', wallpaperId: 'workshop:1', messages: ['a'] } });
    expect(useAppStore.getState().diagnosticsByWallpaper['workshop:1']).toEqual(['a']);
  });
});

describe('error cards, diagnostics and downloads', () => {
  it('wallpaper://loaded clears only that display\'s error card', async () => {
    await useAppStore.getState().initAppListeners();
    listeners.get('wallpaper://error')!({ payload: { monitorId: 'M1', wallpaperId: 'workshop:1', message: 'bad' } });
    listeners.get('wallpaper://error')!({ payload: { monitorId: 'M2', wallpaperId: 'workshop:2', message: 'worse' } });
    listeners.get('wallpaper://loaded')!({ payload: { monitorId: 'M1', wallpaperId: 'workshop:1' } });
    expect(Object.keys(useAppStore.getState().wallpaperErrors)).toEqual(['M2']);
  });

  it('each diagnostics event replaces the previous list and an empty list clears it', async () => {
    await useAppStore.getState().initAppListeners();
    const diagnostics = listeners.get('wallpaper://diagnostics')!;
    diagnostics({ payload: { monitorId: 'M1', wallpaperId: 'workshop:1', messages: ['a', 'b'] } });
    diagnostics({ payload: { monitorId: 'M1', wallpaperId: 'workshop:1', messages: ['c'] } });
    expect(useAppStore.getState().diagnosticsByWallpaper['workshop:1']).toEqual(['c']);
    diagnostics({ payload: { monitorId: 'M1', wallpaperId: 'workshop:1', messages: [] } });
    expect(useAppStore.getState().diagnosticsByWallpaper).toEqual({});
  });

  it('deleteWallpaper scrub prunes diagnostics for the deleted wallpaper (and any unlisted id), keeping survivors', async () => {
    useAppStore.setState({
      wallpapers: [
        { wallpaperId: 'workshop:1', userProperties: {}, adjustments: {} } as never,
        { wallpaperId: 'workshop:2', userProperties: {}, adjustments: {} } as never,
      ],
      diagnosticsByWallpaper: {
        'workshop:1': ['deleted wallpaper diagnostics'],
        'workshop:2': ['survivor diagnostics'],
        'workshop:ghost': ['never-listed stale diagnostics'],
      },
    });
    await useAppStore.getState().deleteWallpaper('workshop:1');
    // The scrub's surviving-id filter drops BOTH the deleted id and the
    // never-listed ghost; only the survivor's diagnostics remain.
    expect(useAppStore.getState().diagnosticsByWallpaper).toEqual({
      'workshop:2': ['survivor diagnostics'],
    });
  });

  it('refreshAll landing prunes diagnostics whose wallpaper left the landed list', async () => {
    useAppStore.setState({
      wallpapers: [{ wallpaperId: 'workshop:1', userProperties: {}, adjustments: {} } as never],
      diagnosticsByWallpaper: {
        'workshop:1': ['kept diagnostics'],
        'workshop:gone': ['stale diagnostics'],
      },
    });
    // Default backend list contains only workshop:1.
    await useAppStore.getState().refreshAll();
    expect(useAppStore.getState().wallpapers.map((w) => w.wallpaperId)).toEqual(['workshop:1']);
    expect(useAppStore.getState().diagnosticsByWallpaper).toEqual({
      'workshop:1': ['kept diagnostics'],
    });
  });

  it('a LIGHT refreshAll landing prunes diagnostics whose wallpaper left the landed list', async () => {
    useAppStore.setState({
      wallpapers: [{ wallpaperId: 'workshop:1', userProperties: {}, adjustments: {} } as never],
      diagnosticsByWallpaper: {
        'workshop:1': ['kept diagnostics'],
        'workshop:gone': ['stale diagnostics'],
      },
    });
    // The tray's light path fetches the same library list and must prune
    // against it exactly like the full load above (a light landing that
    // skipped the prune would leak the gone id's diagnostics forever).
    await useAppStore.getState().refreshAll({ light: true });
    expect(useAppStore.getState().wallpapers.map((w) => w.wallpaperId)).toEqual(['workshop:1']);
    expect(useAppStore.getState().diagnosticsByWallpaper).toEqual({
      'workshop:1': ['kept diagnostics'],
    });
  });

  it('a light-load landing preserves diagnostics that ARRIVED during its flight (pre-existing and never-listed ids)', async () => {
    await useAppStore.getState().initAppListeners();
    useAppStore.setState({
      wallpapers: [{ wallpaperId: 'workshop:1', userProperties: {}, adjustments: {} } as never],
      diagnosticsByWallpaper: {
        'workshop:1': ['kept diagnostics'],
        'workshop:gone': ['stale at load start'],
      },
    });
    // Gate the library list so the light load stays in flight while
    // diagnostics events arrive.
    let releaseList!: () => void;
    const listGate = new Promise<void>((resolve) => { releaseList = resolve; });
    invokeMock.mockImplementation(async (cmd: string) => {
      if (cmd === 'library_list_wallpapers') {
        await listGate;
        return [{ wallpaperId: 'workshop:1', userProperties: {}, adjustments: {} }];
      }
      return responses[cmd] ?? null;
    });
    // Round-31 #4: clear stale calls first (round-29 pattern) so the
    // waitFor below can only pass on THIS gated fetch, never a leftover
    // library_list call from listener init earlier in the test.
    invokeMock.mockClear();
    const loading = useAppStore.getState().refreshAll({ light: true });
    await vi.waitFor(() => expect(invokeMock.mock.calls.some(([cmd]) => cmd === 'library_list_wallpapers')).toBe(true));
    // During the flight: a FRESH diagnostics arrival for the pre-existing
    // gone id (its arrival seq now postdates the load start — the
    // `!diagnosticsAtLoadStart` branch alone cannot save this one), and
    // one for a never-listed id.
    const diagnostics = listeners.get('wallpaper://diagnostics')!;
    diagnostics({ payload: { monitorId: 'M1', wallpaperId: 'workshop:gone', messages: ['arrived during flight'] } });
    diagnostics({ payload: { monitorId: 'M1', wallpaperId: 'workshop:late', messages: ['never listed, arrived during flight'] } });
    expect(useAppStore.getState().diagnosticsByWallpaper['workshop:gone']).toEqual(['arrived during flight']);
    releaseList();
    await loading;
    // Both during-flight arrivals survive the landing prune even though
    // neither id is in the landed list; only the at-start stale entry
    // for a listed-surviving id is kept as-is, nothing else is pruned in.
    expect(useAppStore.getState().diagnosticsByWallpaper).toEqual({
      'workshop:1': ['kept diagnostics'],
      'workshop:gone': ['arrived during flight'],
      'workshop:late': ['never listed, arrived during flight'],
    });
  });

  it('round-30 #3: a FULL-load landing preserves diagnostics that ARRIVED during its flight (mirror of the light leg above, full branch)', async () => {
    await useAppStore.getState().initAppListeners();
    useAppStore.setState({
      wallpapers: [{ wallpaperId: 'workshop:1', userProperties: {}, adjustments: {} } as never],
      diagnosticsByWallpaper: {
        'workshop:1': ['kept diagnostics'],
        'workshop:gone': ['stale at load start'],
      },
    });
    // Gate the library list so the FULL load stays in flight while
    // diagnostics events arrive (the full branch has its own copy of the
    // during-flight arrival guard — deleting it there only would not
    // fail the light leg above).
    let releaseList!: () => void;
    const listGate = new Promise<void>((resolve) => { releaseList = resolve; });
    invokeMock.mockImplementation(async (cmd: string) => {
      if (cmd === 'library_list_wallpapers') {
        await listGate;
        return [{ wallpaperId: 'workshop:1', userProperties: {}, adjustments: {} }];
      }
      return responses[cmd] ?? null;
    });
    invokeMock.mockClear(); // round-31 #4: only THIS gated fetch may satisfy the waitFor
    const loading = useAppStore.getState().refreshAll();
    await vi.waitFor(() => expect(invokeMock.mock.calls.some(([cmd]) => cmd === 'library_list_wallpapers')).toBe(true));
    const diagnostics = listeners.get('wallpaper://diagnostics')!;
    diagnostics({ payload: { monitorId: 'M1', wallpaperId: 'workshop:gone', messages: ['arrived during full flight'] } });
    diagnostics({ payload: { monitorId: 'M1', wallpaperId: 'workshop:late-full', messages: ['never listed, arrived during full flight'] } });
    expect(useAppStore.getState().diagnosticsByWallpaper['workshop:gone']).toEqual(['arrived during full flight']);
    releaseList();
    await loading;
    expect(useAppStore.getState().diagnosticsByWallpaper).toEqual({
      'workshop:1': ['kept diagnostics'],
      'workshop:gone': ['arrived during full flight'],
      'workshop:late-full': ['never listed, arrived during full flight'],
    });
  });

  it('skips download progress updates that do not change the whole percent', async () => {
    await useAppStore.getState().initAppListeners();
    const progress = listeners.get('steam-download://progress')!;
    progress({ payload: { workshopId: '1', title: 't', progressPercent: 10.1, state: 'downloading' } });
    const first = useAppStore.getState().downloadsById;
    progress({ payload: { workshopId: '1', title: 't', progressPercent: 10.6, state: 'downloading' } });
    expect(useAppStore.getState().downloadsById).toBe(first);
    progress({ payload: { workshopId: '1', title: 't', progressPercent: 11, state: 'downloading' } });
    expect(useAppStore.getState().downloadsById['1'].progressPercent).toBe(11);
    progress({ payload: { workshopId: '1', title: 't', progressPercent: 11, state: 'error', error: 'x' } });
    expect(useAppStore.getState().downloadsById['1'].state).toBe('error');
    useAppStore.getState().dismissDownload('1');
    expect(useAppStore.getState().downloadsById).toEqual({});
  });
});

describe('new contracts: favorites, playlists, backup, offline retry', () => {
  it('setWallpaperFavorite updates optimistically and calls library_set_favorite', async () => {
    useAppStore.setState({ wallpapers: [{ wallpaperId: 'workshop:1', userProperties: {}, adjustments: {} } as never] });
    const pending = useAppStore.getState().setWallpaperFavorite('workshop:1', true);
    expect(useAppStore.getState().wallpapers[0].isFavorite).toBe(true);
    await pending;
    expect(invokeMock).toHaveBeenCalledWith('library_set_favorite', { wallpaperId: 'workshop:1', favorite: true });
  });

  it('setWallpaperFavorite rolls back when the backend refuses', async () => {
    useAppStore.setState({ wallpapers: [{ wallpaperId: 'workshop:1', isFavorite: false, userProperties: {}, adjustments: {} } as never] });
    invokeMock.mockRejectedValueOnce(new Error('nope'));
    await expect(useAppStore.getState().setWallpaperFavorite('workshop:1', true)).rejects.toThrow('nope');
    expect(useAppStore.getState().wallpapers[0].isFavorite).toBe(false);
  });

  it('setWallpaperFavorite success after a load started wins over that load\'s stale snapshot', async () => {
    useAppStore.setState({ wallpapers: [{ wallpaperId: 'workshop:1', isFavorite: false, userProperties: {}, adjustments: {} } as never] });
    let releaseFavorite!: () => void;
    const favoriteGate = new Promise<void>((resolve) => { releaseFavorite = resolve; });
    let releaseList!: () => void;
    const listGate = new Promise<void>((resolve) => { releaseList = resolve; });
    invokeMock.mockImplementation(async (cmd: string) => {
      if (cmd === 'library_set_favorite') { await favoriteGate; return null; }
      if (cmd === 'library_list_wallpapers') {
        await listGate;
        // The load's snapshot was read before the favorite commit landed.
        return [{ wallpaperId: 'workshop:1', isFavorite: false, userProperties: {}, adjustments: {} }];
      }
      return responses[cmd] ?? null;
    });
    const favoriting = useAppStore.getState().setWallpaperFavorite('workshop:1', true);
    // Optimistic mark first.
    expect(useAppStore.getState().wallpapers[0].isFavorite).toBe(true);
    // The load starts AFTER the optimistic mark (capturing its epoch) but its
    // list snapshot predates the commit: only the success re-mark (epoch bump
    // on backend success) can make this snapshot stale.
    const loading = useAppStore.getState().refreshAll();
    await vi.waitFor(() => expect(invokeMock.mock.calls.some(([cmd]) => cmd === 'library_list_wallpapers')).toBe(true));
    releaseFavorite();
    await favoriting;
    releaseList();
    await loading;
    expect(useAppStore.getState().wallpapers[0].isFavorite).toBe(true);
  });

  it('setWallpaperFavorite restores its committed value when a load LANDS BEFORE the backend success (restore-on-success)', async () => {
    useAppStore.setState({ wallpapers: [{ wallpaperId: 'workshop:1', isFavorite: false, userProperties: {}, adjustments: {} } as never] });
    let releaseFavorite!: () => void;
    const favoriteGate = new Promise<void>((resolve) => { releaseFavorite = resolve; });
    let releaseList!: () => void;
    const listGate = new Promise<void>((resolve) => { releaseList = resolve; });
    invokeMock.mockImplementation(async (cmd: string) => {
      if (cmd === 'library_set_favorite') { await favoriteGate; return null; }
      if (cmd === 'library_list_wallpapers') {
        await listGate;
        // Snapshot read before the favorite commit landed: unfavorited.
        return [{ wallpaperId: 'workshop:1', isFavorite: false, userProperties: {}, adjustments: {} }];
      }
      return responses[cmd] ?? null;
    });
    const favoriting = useAppStore.getState().setWallpaperFavorite('workshop:1', true);
    expect(useAppStore.getState().wallpapers[0].isFavorite).toBe(true);
    const loading = useAppStore.getState().refreshAll();
    await vi.waitFor(() => expect(invokeMock.mock.calls.some(([cmd]) => cmd === 'library_list_wallpapers')).toBe(true));
    // The load LANDS FIRST (while the favorite invoke is still gated),
    // overwriting the optimistic mark with its stale snapshot. This load
    // started after the optimistic mark, so no epoch guard can save the
    // value — only the success restore can.
    releaseList();
    await loading;
    expect(useAppStore.getState().wallpapers[0].isFavorite).toBe(false);
    // Backend success now restores the committed favorite.
    releaseFavorite();
    await favoriting;
    expect(useAppStore.getState().wallpapers[0].isFavorite).toBe(true);
  });

  it('a superseded setWallpaperFavorite FAILURE does not roll back over the newer toggle', async () => {
    useAppStore.setState({ wallpapers: [{ wallpaperId: 'workshop:1', isFavorite: false, userProperties: {}, adjustments: {} } as never] });
    let rejectFirst!: (error: Error) => void;
    const firstGate = new Promise<void>((_resolve, reject) => { rejectFirst = reject; });
    // The SECOND invoke is gated too: without that gate it would settle
    // immediately after the first failure and re-mark true, masking a
    // stale rollback. Gating it lets the intermediate state (after the
    // first settles, before the second does) pin the isLatestToggle
    // guard on the failure path.
    let releaseSecond!: () => void;
    const secondGate = new Promise<void>((resolve) => { releaseSecond = resolve; });
    const favoriteArgs: boolean[] = [];
    invokeMock.mockImplementation(async (cmd: string, args?: { favorite?: boolean }) => {
      if (cmd === 'library_set_favorite') {
        favoriteArgs.push(args?.favorite ?? false);
        if (favoriteArgs.length === 1) await firstGate;
        if (favoriteArgs.length === 2) await secondGate;
        return null;
      }
      return responses[cmd] ?? null;
    });
    // First toggle: false -> true, held in flight. Backend writes serialize
    // per wallpaper: the newer toggle's invoke must NOT fire until the first
    // settles (call order is the backend commit order).
    const first = useAppStore.getState().setWallpaperFavorite('workshop:1', true);
    expect(useAppStore.getState().wallpapers[0].isFavorite).toBe(true);
    const second = useAppStore.getState().setWallpaperFavorite('workshop:1', true);
    expect(useAppStore.getState().wallpapers[0].isFavorite).toBe(true);
    expect(favoriteArgs).toEqual([true]);
    // The older call fails: it is superseded, so its rollback must not mark
    // over the newer toggle; the newer invoke then fires (and is gated).
    rejectFirst(new Error('older favorite failed'));
    await expect(first).rejects.toThrow('older favorite failed');
    await vi.waitFor(() => expect(favoriteArgs).toEqual([true, true]));
    // INTERMEDIATE state, second toggle still in flight: a stale rollback
    // (guard deleted) would have marked the last confirmed value (false)
    // over the newer toggle's optimistic true by now.
    expect(useAppStore.getState().wallpapers[0].isFavorite).toBe(true);
    releaseSecond();
    await second;
    expect(favoriteArgs).toEqual([true, true]);
    expect(useAppStore.getState().wallpapers[0].isFavorite).toBe(true);
  });

  it('a superseded setWallpaperFavorite success does not overwrite the newer toggle', async () => {
    useAppStore.setState({ wallpapers: [{ wallpaperId: 'workshop:1', isFavorite: false, userProperties: {}, adjustments: {} } as never] });
    let releaseFirst!: () => void;
    const firstGate = new Promise<void>((resolve) => { releaseFirst = resolve; });
    // Gate the SECOND invoke as well (mirror of the failure pin above):
    // ungated, it would settle right behind the first success and commit
    // `false` last, masking a stale success re-mark. Gated, the
    // intermediate state after the first success pins the guard.
    let releaseSecond!: () => void;
    const secondGate = new Promise<void>((resolve) => { releaseSecond = resolve; });
    const favoriteArgs: boolean[] = [];
    invokeMock.mockImplementation(async (cmd: string, args?: { favorite?: boolean }) => {
      if (cmd === 'library_set_favorite') {
        favoriteArgs.push(args?.favorite ?? false);
        if (favoriteArgs.length === 1) await firstGate;
        if (favoriteArgs.length === 2) await secondGate;
        return null;
      }
      return responses[cmd] ?? null;
    });
    const first = useAppStore.getState().setWallpaperFavorite('workshop:1', true);
    expect(useAppStore.getState().wallpapers[0].isFavorite).toBe(true);
    // A newer toggle supersedes the first while its backend call is in
    // flight; its invoke is serialized behind the first (not yet fired).
    const second = useAppStore.getState().setWallpaperFavorite('workshop:1', false);
    expect(useAppStore.getState().wallpapers[0].isFavorite).toBe(false);
    expect(favoriteArgs).toEqual([true]);
    // The older success lands now: it must not re-apply its stale `true`;
    // the newer invoke then fires (and is gated in flight).
    releaseFirst();
    await first;
    await vi.waitFor(() => expect(favoriteArgs).toEqual([true, false]));
    // INTERMEDIATE state, second toggle still in flight: a stale success
    // (guard deleted) would have re-applied `true` over the newer toggle's
    // optimistic `false` by now.
    expect(useAppStore.getState().wallpapers[0].isFavorite).toBe(false);
    releaseSecond();
    await second;
    expect(favoriteArgs).toEqual([true, false]);
    expect(useAppStore.getState().wallpapers[0].isFavorite).toBe(false);
  });

  it('deletePlaylist calls playlist_delete, drops the playlist, clears its selection and reloads the displays', async () => {
    // Round-32: seed a STALE display playing the deleted playlist and
    // select it — the reload's fresh landing must be VISIBLE in state
    // (monitors replaced by the fresh list, selection repaired to the
    // fresh display), not merely invoked: asserting only the
    // monitors_list call would pass with the landing deleted entirely.
    useAppStore.setState({
      playlists: [{ playlistId: 'a', name: 'A' } as never, { playlistId: 'b', name: 'B' } as never],
      monitors: [{ monitorId: 'M-stale', userPaused: false, activeSource: { kind: 'playlist', playlistId: 'a' }, activeWallpaperId: null } as never],
      selectedMonitorId: 'M-stale',
    });
    responses.monitors_list = [{ monitorId: 'M-fresh', userPaused: false, activeSource: { kind: 'photo_api' }, activeWallpaperId: null }];
    useAppStore.getState().selectPlaylist('a');
    expect(useAppStore.getState().selectedPlaylistId).toBe('a');
    await useAppStore.getState().deletePlaylist('a');
    expect(invokeMock).toHaveBeenCalledWith('playlist_delete', { playlistId: 'a' });
    expect(useAppStore.getState().playlists.map((p) => p.playlistId)).toEqual(['b']);
    expect(useAppStore.getState().selectedPlaylistId).toBeNull();
    expect(invokeMock).toHaveBeenCalledWith('monitors_list', undefined);
    // Fresh landing visible: the stale playlist-playing display is gone,
    // replaced by the backend's fresh list, and the selection (which
    // pointed at the stale display) is repaired to the fresh one.
    expect(useAppStore.getState().monitors.map((m) => m.monitorId)).toEqual(['M-fresh']);
    expect(useAppStore.getState().monitors[0].activeSource).toEqual({ kind: 'photo_api' });
    expect(useAppStore.getState().selectedMonitorId).toBe('M-fresh');
  });

  it('selectPlaylist is exclusive, and deleting another playlist keeps the selection', async () => {
    useAppStore.setState({
      playlists: [{ playlistId: 'a', name: 'A' } as never, { playlistId: 'b', name: 'B' } as never],
      wallpapers: [{ wallpaperId: 'w1', userProperties: {}, adjustments: {} } as never],
    });
    // Prime BOTH other sources as actually set before each selector runs, so
    // a selector that forgets to clear either one cannot pass by accident
    // (e.g. selectPlaylist leaving a primed wallpaper/photo selection).
    useAppStore.setState({ selectedWallpaperId: 'w1', selectedPhotoSource: true, selectedPlaylistId: null });
    useAppStore.getState().selectPlaylist('a');
    expect(useAppStore.getState()).toMatchObject({ selectedPlaylistId: 'a', selectedWallpaperId: null, selectedPhotoSource: false });
    useAppStore.setState({ selectedWallpaperId: 'w1', selectedPlaylistId: 'a', selectedPhotoSource: false });
    useAppStore.getState().selectPhotoSource();
    expect(useAppStore.getState()).toMatchObject({ selectedPlaylistId: null, selectedWallpaperId: null, selectedPhotoSource: true });
    useAppStore.setState({ selectedPhotoSource: true, selectedPlaylistId: 'a', selectedWallpaperId: null });
    useAppStore.getState().selectWallpaper('w1');
    expect(useAppStore.getState()).toMatchObject({ selectedPlaylistId: null, selectedWallpaperId: 'w1', selectedPhotoSource: false });
    useAppStore.getState().selectPlaylist('a');
    expect(useAppStore.getState()).toMatchObject({ selectedPlaylistId: 'a', selectedWallpaperId: null, selectedPhotoSource: false });
    await useAppStore.getState().deletePlaylist('b');
    expect(useAppStore.getState().playlists.map((p) => p.playlistId)).toEqual(['a']);
    expect(useAppStore.getState().selectedPlaylistId).toBe('a');
  });

  it('refreshAll drops a playlist selection whose playlist is gone', async () => {
    useAppStore.setState({ playlists: [{ playlistId: 'gone', name: 'Gone' } as never], selectedPlaylistId: 'gone' });
    responses.playlist_list = [];
    try {
      await useAppStore.getState().refreshAll();
      expect(useAppStore.getState().playlists).toEqual([]);
      expect(useAppStore.getState().selectedPlaylistId).toBeNull();
    } finally {
      responses.playlist_list = [];
    }
  });

  it('exportBackup and importBackup use the chosen path; import refreshes library, playlists, monitors and settings', async () => {
    const summary = { settings: true, playlists: 1, favorites: 2, wallpapers: 3, missingWorkshopIds: ['9'] };
    invokeMock.mockImplementation(async (cmd: string) => (cmd === 'backup_import' ? summary : responses[cmd] ?? null));
    // Seed stale slices the import's refresh must overwrite — asserting the
    // refresh COMMANDS alone would pass even if a slice never landed.
    useAppStore.setState({
      wallpapers: [{ wallpaperId: 'stale-before-import', userProperties: {}, adjustments: {} } as never],
      playlists: [{ playlistId: 'stale-playlist', name: 'Stale' } as never],
      monitors: [{ monitorId: 'M-stale', userPaused: false } as never],
    });
    await useAppStore.getState().exportBackup('/tmp/b.json');
    expect(invokeMock).toHaveBeenCalledWith('backup_export', { path: '/tmp/b.json' });
    expect(await useAppStore.getState().importBackup('/tmp/b.json')).toEqual(summary);
    expect(invokeMock).toHaveBeenCalledWith('backup_import', { path: '/tmp/b.json' });
    // The post-import refreshAll re-reads every slice (not only settings):
    const refreshCmds = calls().map(([cmd]) => cmd);
    expect(refreshCmds).toEqual(expect.arrayContaining([
      'settings_get', 'library_list_wallpapers', 'playlist_list', 'monitors_list',
    ]));
    // …and those slices actually LAND (responses.library_list_wallpapers
    // carries workshop:1, playlist_list is [], monitors_list carries M1):
    expect(useAppStore.getState().wallpapers.map((w) => w.wallpaperId)).toEqual(['workshop:1']);
    expect(useAppStore.getState().playlists).toEqual([]);
    expect(useAppStore.getState().monitors.map((m) => m.monitorId)).toEqual(['M1']);
    expect(useAppStore.getState().settings).toMatchObject({ transitionType: 'crossfade' });
  });

  it('retryPhotoNow calls photo_retry_now then reloads the photo status', async () => {
    await useAppStore.getState().retryPhotoNow();
    expect(invokeMock.mock.calls.map((c) => c[0])).toEqual(['photo_retry_now', 'photo_get_status']);
  });

  it('refreshLive reloads only the displays and the photo status', async () => {
    await useAppStore.getState().refreshLive();
    expect(invokeMock.mock.calls.map((c) => c[0]).sort()).toEqual(['monitors_list', 'photo_get_status']);
  });

  it('a refreshLive invalidated by an event and settled before the overlapping load lands is relaunched by the load landing (gated relaunch)', async () => {
    await useAppStore.getState().initAppListeners();
    // EVERY photo/monitors batch is gated (call 1 = load, 2 = refresh A,
    // 3 = manual refresh B, 4 = the load-landing relaunch), so neither the
    // settle-time finally-relaunch nor the load's relaunch can deliver fresh
    // data early and mask the other (round-27 #1: ungated relaunched calls
    // let the finally-relaunch land 'relaunched-fresh' BEFORE the load, so
    // deleting `relaunchInvalidatedRefreshLive` still passed).
    const gates: Array<{ resolve: () => void }> = [];
    const gateNext = () => {
      let resolve!: () => void;
      const promise = new Promise<void>((r) => { resolve = r; });
      gates.push({ resolve });
      return promise;
    };
    let photoCalls = 0;
    let monitorCalls = 0;
    invokeMock.mockImplementation(async (cmd: string) => {
      if (cmd === 'photo_get_status') {
        photoCalls += 1;
        const callNo = photoCalls; // capture at ENTRY: later calls advance the counter while this batch is gated
        await gateNext();
        // DISTINCT status object per call (round-20 #92): call N carries
        // cachedBytes N*1111, so which snapshot actually landed is observable
        // in photoStatus — sharing one `status` object would let a wrongly-
        // landed invalidated snapshot pass indistinguishable.
        return { ...status, cachedBytes: callNo * 1111 };
      }
      if (cmd === 'monitors_list') {
        monitorCalls += 1;
        const callNo = monitorCalls;
        await gateNext();
        const names = ['load-snapshot', 'invalidated-refresh', 'manual-refresh-stale', 'relaunched-fresh'];
        return [{ monitorId: 'M1', userPaused: false, name: names[callNo - 1] ?? `extra-${callNo}` }];
      }
      return responses[cmd] ?? null;
    });
    // Gate index map (photo before monitors in each Promise.all batch):
    // load = 0,1 · refresh A = 2,3 · refresh B = 4,5 · relaunch = 6,7.
    // 1) A full load starts and hangs on its gated photo/monitors reads.
    const loading = useAppStore.getState().refreshAll();
    await vi.waitFor(() => expect(photoCalls).toBe(1));
    // 2) Refresh A starts during the load flight, then a live event
    //    invalidates it (refreshLiveSeq bumps past A's seq).
    const refreshingA = useAppStore.getState().refreshLive();
    await vi.waitFor(() => expect(photoCalls).toBe(2));
    listeners.get('playback://pause-changed')!({ payload: { monitorId: 'M1', paused: true } });
    expect(useAppStore.getState().monitors[0]).toMatchObject({ userPaused: true });
    // 3) Manual refresh B starts BEFORE A settles: B is now the current
    //    in-flight refresh, which blocks A's settle-time finally-relaunch
    //    (its in-flight slot is occupied) — A settles dropped and leaves
    //    only the settled-invalidated record (invalidatedRefreshLiveSeq).
    const refreshingB = useAppStore.getState().refreshLive();
    await vi.waitFor(() => expect(photoCalls).toBe(3));
    gates[2].resolve();
    gates[3].resolve();
    await refreshingA;
    // No relaunch has fired yet: A settled dropped under B's flight, and
    // B's own gated batch (call 3) is still flying. Any call 4 here would
    // be a settle-time relaunch beating the load landing — the exact
    // round-27 #1 leak this gate exists to catch.
    expect(photoCalls).toBe(3);
    expect(monitorCalls).toBe(3);
    expect(useAppStore.getState().monitors[0].name).not.toBe('invalidated-refresh');
    expect(useAppStore.getState().photoStatus?.cachedBytes).toBe(0); // seed; neither #2 (2222) nor #1 (1111) landed
    // 4) A second event invalidates B too (seq moves past B), then the LOAD
    //    lands. Only the load's relaunchInvalidatedRefreshLive may now fire
    //    the one relaunched refresh (call 4) — held gated like the :2825
    //    pin so it cannot land before these intermediate asserts.
    listeners.get('playback://pause-changed')!({ payload: { monitorId: 'M1', paused: true } });
    gates[0].resolve();
    gates[1].resolve();
    await loading;
    await vi.waitFor(() => expect(photoCalls).toBe(4));
    expect(monitorCalls).toBe(4);
    // Intermediate: the load landed (its photo #1, 1111) but the relaunched
    // refresh is still gated — fresh data must NOT be visible yet, and the
    // event-landed monitors (paused, pre-load local list) still stand.
    expect(useAppStore.getState().photoStatus?.cachedBytes).toBe(1111);
    expect(useAppStore.getState().monitors[0]).toMatchObject({ userPaused: true });
    expect(useAppStore.getState().monitors[0].name).not.toBe('relaunched-fresh');
    expect(useAppStore.getState().monitors[0].name).not.toBe('invalidated-refresh');
    // 5) Release ONLY the relaunched batch: it lands fresh over the load.
    //    B's gates (4,5) are INTENTIONALLY never released: B remains an
    //    invalidated in-flight refresh whose settle-time finally-relaunch
    //    therefore can never rescue a missing load relaunch — deleting
    //    `relaunchInvalidatedRefreshLive` strands the load snapshot here
    //    (no call 4, waitFor below times out) instead of passing.
    void refreshingB;
    gates[6].resolve();
    gates[7].resolve();
    await vi.waitFor(() => expect(useAppStore.getState().monitors[0].name).toBe('relaunched-fresh'));
    expect(useAppStore.getState().photoStatus?.cachedBytes).toBe(4444);
    // Exactly one relaunch fired (call 4): no finally-relaunch chain
    // followed it, and the settled-invalidated record alone relaunched.
    await Promise.resolve();
    await Promise.resolve();
    expect(photoCalls).toBe(4);
    expect(monitorCalls).toBe(4);
  });
});

describe('round-9 landing/tombstone race pins', () => {
  it('download-complete re-list RETRY lands: first list fails, the internal retry succeeds and the item appears with no error toast', async () => {
    await useAppStore.getState().initAppListeners();
    useAppStore.setState({
      wallpapers: [{ wallpaperId: 'workshop:1', workshopId: '1', isFavorite: false, userProperties: {}, adjustments: {} } as never],
    });
    let listCalls = 0;
    invokeMock.mockImplementation(async (cmd: string) => {
      if (cmd === 'library_list_wallpapers') {
        listCalls += 1;
        if (listCalls === 1) throw new Error('list down on first attempt');
        return [
          { wallpaperId: 'workshop:1', workshopId: '1', isFavorite: false, userProperties: {}, adjustments: {} },
          { wallpaperId: 'workshop:555001', workshopId: '555001', title: 'Retried Download', isFavorite: false, userProperties: {}, adjustments: {} },
        ];
      }
      return responses[cmd] ?? null;
    });
    listeners.get('steam-download://progress')!({ payload: { workshopId: '555001', title: 'Retried Download', progressPercent: 100, state: 'completed' } });
    await vi.waitFor(() => expect(useAppStore.getState().wallpapers.some((w) => w.wallpaperId === 'workshop:555001')).toBe(true));
    expect(listCalls).toBe(2);
    expect(useAppStore.getState().wallpapers.find((w) => w.wallpaperId === 'workshop:555001')?.title).toBe('Retried Download');
    expect(useAppStore.getState().downloadsById['555001'].state).toBe('completed');
    // A first-attempt failure that the retry recovers must NOT surface the
    // "could not be refreshed" error toast.
    expect(useFeedback.getState().toasts.some((t) => t.message.includes('library could not be refreshed'))).toBe(false);
  });

  it('download-complete re-list DOUBLE failure toasts the RETRY error and keeps the prior library (exactly two attempts)', async () => {
    await useAppStore.getState().initAppListeners();
    const prior = [{ wallpaperId: 'workshop:1', workshopId: '1', isFavorite: false, userProperties: {}, adjustments: {} } as never];
    useAppStore.setState({ wallpapers: prior });
    let listCalls = 0;
    invokeMock.mockImplementation(async (cmd: string) => {
      if (cmd === 'library_list_wallpapers') {
        listCalls += 1;
        throw new Error(listCalls === 1 ? 'first list failure' : 'retry list failure');
      }
      return responses[cmd] ?? null;
    });
    listeners.get('steam-download://progress')!({ payload: { workshopId: '555002', title: 'Lost Download', progressPercent: 100, state: 'completed' } });
    await vi.waitFor(() => expect(useFeedback.getState().toasts.at(-1)).toMatchObject({
      tone: 'error',
      message: expect.stringContaining('Download finished but the library could not be refreshed'),
    }));
    const toast = useFeedback.getState().toasts.at(-1)!;
    // The RETRY's error is what surfaces — not the first attempt's.
    expect(toast.message).toContain('retry list failure');
    expect(toast.message).not.toContain('first list failure');
    // Exactly one retry: no third attempt loops behind the toast.
    expect(listCalls).toBe(2);
    // The prior library survives untouched; the download card still completed.
    expect(useAppStore.getState().wallpapers).toEqual(prior);
    expect(useAppStore.getState().downloadsById['555002'].state).toBe('completed');
  });

  it('syncLocalSteamFolders does not resurrect a wallpaper deleted mid-scan, but still adds genuinely new items', async () => {
    useAppStore.setState({
      wallpapers: [
        { wallpaperId: 'workshop:1', userProperties: {}, adjustments: {} } as never,
        { wallpaperId: 'workshop:2', userProperties: {}, adjustments: {} } as never,
      ],
    });
    let releaseScan!: (listed: unknown) => void;
    const scanGate = new Promise<unknown>((resolve) => { releaseScan = resolve; });
    invokeMock.mockImplementation(async (cmd: string) => {
      if (cmd === 'steam_sync_local_folders') return scanGate;
      return responses[cmd] ?? null;
    });
    const syncing = useAppStore.getState().syncLocalSteamFolders();
    await vi.waitFor(() => expect(invokeMock.mock.calls.some(([cmd]) => cmd === 'steam_sync_local_folders')).toBe(true));
    // Deleted mid-scan: the tombstone + landed-epoch bump are fresher than
    // the scan snapshot that is still in flight.
    await useAppStore.getState().deleteWallpaper('workshop:2');
    expect(useAppStore.getState().wallpapers.map((w) => w.wallpaperId)).toEqual(['workshop:1']);
    // The stale scan snapshot still lists the deleted item, plus a new one.
    releaseScan([
      { wallpaperId: 'workshop:1', userProperties: {}, adjustments: {} },
      { wallpaperId: 'workshop:2', userProperties: {}, adjustments: {} },
      { wallpaperId: 'workshop:3', userProperties: {}, adjustments: {} },
    ]);
    await syncing;
    // EXACT landed list (not arrayContaining): the stale scan adds only
    // workshop:3 — workshop:2 stays deleted and nothing else resurrects.
    expect(useAppStore.getState().wallpapers.map((w) => w.wallpaperId)).toEqual(['workshop:1', 'workshop:3']);
  });

  it('round-34: syncLocalSteamFolders ABSENT-at-start twin — an id never present locally but deleted mid-scan stays deleted (tombstone-only)', async () => {
    // Twin of the present-at-start pin above: there the present-at-start-
    // gone clause could save the deletion on its own. Here the id is
    // ABSENT at scan start, so only the tombstone generation moved
    // during the flight (wasDeletedDuringFlight) can filter it out.
    const gone = 'workshop:sync-absent-deleted-34c';
    const fresh = 'workshop:sync-absent-new-34c';
    useAppStore.setState({
      wallpapers: [{ wallpaperId: 'workshop:1', userProperties: {}, adjustments: {} } as never],
    });
    let releaseScan!: (listed: unknown) => void;
    const scanGate = new Promise<unknown>((resolve) => { releaseScan = resolve; });
    invokeMock.mockImplementation(async (cmd: string) => {
      if (cmd === 'steam_sync_local_folders') return scanGate;
      return responses[cmd] ?? null;
    });
    const syncing = useAppStore.getState().syncLocalSteamFolders();
    await vi.waitFor(() => expect(invokeMock.mock.calls.some(([cmd]) => cmd === 'steam_sync_local_folders')).toBe(true));
    // Delete the absent id mid-scan: tombstone only (no local row to scrub).
    await useAppStore.getState().deleteWallpaper(gone);
    expect(useAppStore.getState().wallpapers.map((w) => w.wallpaperId)).toEqual(['workshop:1']);
    releaseScan([
      { wallpaperId: 'workshop:1', userProperties: {}, adjustments: {} },
      { wallpaperId: gone, userProperties: {}, adjustments: {} },
      { wallpaperId: fresh, userProperties: {}, adjustments: {} },
    ]);
    await syncing;
    // EXACT landed list (not arrayContaining): the tombstone-only deletion
    // survives; only the genuinely new id lands alongside the seeded row.
    expect(useAppStore.getState().wallpapers.map((w) => w.wallpaperId)).toEqual(['workshop:1', fresh]);
  });

  it('syncLocalSteamFolders NON-stale scan is authoritative: distinct scan fields replace local mirrors, local-only items survive', async () => {
    useAppStore.setState({
      wallpapers: [
        { wallpaperId: 'workshop:1', title: 'Local Mirror Title', userProperties: { rain_speed: 0.1 }, adjustments: { volume: 1 } } as never,
        { wallpaperId: 'workshop:2', title: 'Local Only', userProperties: { keep: true }, adjustments: {} } as never,
      ],
    });
    invokeMock.mockImplementation(async (cmd: string) => {
      if (cmd === 'steam_sync_local_folders') return [
        { wallpaperId: 'workshop:1', title: 'Scan Title Wins', userProperties: { rain_speed: 9.9 }, adjustments: { volume: 0.5 } },
        { wallpaperId: 'workshop:3', title: 'Scan New Item', userProperties: { fresh: 1 }, adjustments: { volume: 0.25 } },
      ];
      return responses[cmd] ?? null;
    });
    await useAppStore.getState().syncLocalSteamFolders();
    const byId = (id: string) => useAppStore.getState().wallpapers.find((w) => w.wallpaperId === id)!;
    // Distinct scan fields land on the existing item (title + both blobs) —
    // identical-field fixtures could not tell an authoritative merge from
    // keeping the stale local mirror.
    expect(byId('workshop:1').title).toBe('Scan Title Wins');
    expect(byId('workshop:1').userProperties).toEqual({ rain_speed: 9.9 });
    expect(byId('workshop:1').adjustments).toEqual({ volume: 0.5 });
    // The genuinely new scan item lands with its scan fields…
    expect(byId('workshop:3').title).toBe('Scan New Item');
    expect(byId('workshop:3').userProperties).toEqual({ fresh: 1 });
    // …and the local-only item the scan did not list is preserved untouched.
    expect(byId('workshop:2').title).toBe('Local Only');
    expect(byId('workshop:2').userProperties).toEqual({ keep: true });
    expect(useAppStore.getState().wallpapers.map((w) => w.wallpaperId).sort()).toEqual(['workshop:1', 'workshop:2', 'workshop:3']);
  });

  it('applyPreset re-list landing targeted-replaces (preset values land) while preserving a favorite settled during the re-list', async () => {
    useAppStore.setState({
      wallpapers: [{ wallpaperId: 'workshop:1', isFavorite: false, userProperties: { rain_speed: 0.1 }, adjustments: { volume: 1 } } as never],
      presetsByWallpaper: { 'workshop:1': [] },
    });
    let releaseList!: (listed: unknown) => void;
    const listGate = new Promise<unknown>((resolve) => { releaseList = resolve; });
    invokeMock.mockImplementation(async (cmd: string) => {
      if (cmd === 'library_list_wallpapers') return listGate;
      return responses[cmd] ?? null;
    });
    const applying = useAppStore.getState().applyPreset('workshop:1', 'unknown');
    await vi.waitFor(() => expect(invokeMock.mock.calls.some(([cmd]) => cmd === 'library_list_wallpapers')).toBe(true));
    // A favorite mark LANDS during the re-list: bumps the landed-epoch;
    // the landing now targeted-replaces the preset values while preserving
    // the settled favorite (round-37).
    await useAppStore.getState().setWallpaperFavorite('workshop:1', true);
    releaseList([{ wallpaperId: 'workshop:1', isFavorite: false, userProperties: { rain_speed: 2.5 }, adjustments: { volume: 0.5 } }]);
    await applying;
    const wallpaper = useAppStore.getState().wallpapers.find((w) => w.wallpaperId === 'workshop:1')!;
    // Targeted replace (round-37): the backend preset values DO land, but the
    // favorite settled during the re-list flight is preserved over the
    // snapshot's pre-toggle isFavorite.
    expect(wallpaper.isFavorite).toBe(true);
    expect(wallpaper.userProperties).toEqual({ rain_speed: 2.5 });
    expect(wallpaper.adjustments).toEqual({ volume: 0.5 });
  });

  it('applyPreset re-list landing does not resurrect a wallpaper deleted during the re-list', async () => {
    useAppStore.setState({
      wallpapers: [
        { wallpaperId: 'workshop:1', userProperties: { rain_speed: 0.1 }, adjustments: {} } as never,
        { wallpaperId: 'workshop:2', userProperties: {}, adjustments: {} } as never,
      ],
      presetsByWallpaper: { 'workshop:1': [] },
    });
    let releaseList!: (listed: unknown) => void;
    const listGate = new Promise<unknown>((resolve) => { releaseList = resolve; });
    invokeMock.mockImplementation(async (cmd: string) => {
      if (cmd === 'library_list_wallpapers') return listGate;
      return responses[cmd] ?? null;
    });
    const applying = useAppStore.getState().applyPreset('workshop:1', 'unknown');
    await vi.waitFor(() => expect(invokeMock.mock.calls.some(([cmd]) => cmd === 'library_list_wallpapers')).toBe(true));
    await useAppStore.getState().deleteWallpaper('workshop:1');
    expect(useAppStore.getState().wallpapers.map((w) => w.wallpaperId)).toEqual(['workshop:2']);
    releaseList([
      { wallpaperId: 'workshop:1', userProperties: { rain_speed: 2.5 }, adjustments: {} },
      { wallpaperId: 'workshop:2', userProperties: {}, adjustments: {} },
    ]);
    await applying;
    expect(useAppStore.getState().wallpapers.map((w) => w.wallpaperId)).toEqual(['workshop:2']);
  });

  it('refreshAll playlistsLoaded stale branch: a playlistsSeq landing during the flight discards the snapshot and keeps the prior false gate', async () => {
    useAppStore.setState({ playlists: [], playlistsLoaded: false, selectedPlaylistId: null });
    let releasePlaylists!: (listed: unknown) => void;
    const playlistsGate = new Promise<unknown>((resolve) => { releasePlaylists = resolve; });
    const savedPlaylist = { playlistId: 'pl-new', name: 'New', mode: 'mixed', intervalSeconds: 60, items: [{ kind: 'photo_api_draw' }] };
    invokeMock.mockImplementation(async (cmd: string) => {
      if (cmd === 'playlist_list') return playlistsGate;
      if (cmd === 'playlist_save') return savedPlaylist;
      return responses[cmd] ?? null;
    });
    const loading = useAppStore.getState().refreshAll();
    await vi.waitFor(() => expect(invokeMock.mock.calls.some(([cmd]) => cmd === 'playlist_list')).toBe(true));
    // A save LANDS during the flight (playlistsSeq bump): the load's
    // playlist_list snapshot is stale for that slice, so it is discarded —
    // including its would-be `playlistsLoaded = true` normalization. The
    // prior false gate and the fresher saved playlist both survive.
    await useAppStore.getState().savePlaylist(savedPlaylist as never);
    expect(useAppStore.getState().playlists.map((p) => p.playlistId)).toEqual(['pl-new']);
    releasePlaylists([]);
    await loading;
    expect(useAppStore.getState().playlistsLoaded).toBe(false);
    expect(useAppStore.getState().playlists.map((p) => p.playlistId)).toEqual(['pl-new']);
  });

  for (const light of [false, true]) {
    it(`round-37 #2: refreshAll ${light ? 'light' : 'full'} settings stale guard — a fresher settings write landing during the flight is not overwritten by the load snapshot`, async () => {
      useAppStore.setState({ settings: { fpsCap: 30, transitionType: 'crossfade' } as never });
      let releaseSettings!: (settings: unknown) => void;
      const settingsGate = new Promise<unknown>((resolve) => { releaseSettings = resolve; });
      let settingsReads = 0;
      invokeMock.mockImplementation(async (cmd: string) => {
        if (cmd === 'settings_update') return null; // the fresher write below lands
        if (cmd === 'settings_get') {
          settingsReads += 1;
          if (settingsReads === 1) return settingsGate; // the load flight's read (call 1)
          // The fresher write's verify read (call 2): distinct canonical value.
          return { fpsCap: 99, transitionType: 'liquid_glass' };
        }
        return responses[cmd] ?? null;
      });
      const loading = useAppStore.getState().refreshAll(light ? { light: true } : undefined);
      await vi.waitFor(() => expect(settingsReads).toBe(1));
      // The fresher write lands DURING the flight (settingsSeq + landedSeq move).
      await useAppStore.getState().updateSettings({ fpsCap: 99 } as never);
      expect(useAppStore.getState().settings).toMatchObject({ fpsCap: 99, transitionType: 'liquid_glass' });
      // The load's pre-write snapshot (fpsCap 30 / crossfade) must be discarded.
      releaseSettings({ fpsCap: 30, transitionType: 'crossfade' });
      await loading;
      expect(useAppStore.getState().settings).toMatchObject({ fpsCap: 99, transitionType: 'liquid_glass' });
      expect(useAppStore.getState().settings?.fpsCap).not.toBe(30);
    });

    it(`round-37 #2: refreshAll ${light ? 'light' : 'full'} photoStatus stale guard — a fresher live status landing during the flight is not overwritten by the load snapshot`, async () => {
      const fresherStatus = { ...status, cachedBytes: 777001, historyCount: 555001 };
      const staleStatus = { ...status, cachedBytes: 111001, historyCount: 222001 };
      useAppStore.setState({ photoStatus: { ...status, cachedBytes: 999001 } });
      let releaseStatus!: (next: unknown) => void;
      const statusGate = new Promise<unknown>((resolve) => { releaseStatus = resolve; });
      let statusReads = 0;
      invokeMock.mockImplementation(async (cmd: string) => {
        if (cmd === 'photo_get_status') {
          statusReads += 1;
          if (statusReads === 1) return statusGate; // the load flight's read
          return fresherStatus; // refreshLive's fresher landing (call 2)
        }
        if (cmd === 'monitors_list') return [{ monitorId: 'M1', userPaused: false }];
        return responses[cmd] ?? null;
      });
      const loading = useAppStore.getState().refreshAll(light ? { light: true } : undefined);
      await vi.waitFor(() => expect(statusReads).toBe(1));
      // refreshLive lands the fresher status DURING the flight
      // (livePhotoLandedSeq moves), owning the photoStatus slice.
      await useAppStore.getState().refreshLive();
      expect(useAppStore.getState().photoStatus).toEqual(fresherStatus);
      releaseStatus(staleStatus);
      await loading;
      expect(useAppStore.getState().photoStatus).toEqual(fresherStatus);
      expect(useAppStore.getState().photoStatus?.cachedBytes).not.toBe(staleStatus.cachedBytes);
    });
  }

  it('round-37 #2: refreshAll albums stale guard — an album added during the flight survives the load snapshot (flags keep prior values)', async () => {
    const freshAlbum = { albumSlug: 'fresh-album-37', displayName: 'Fresh Album', albumUrl: '', isEnabled: true, addedAt: 37 };
    useAppStore.setState({ savedAlbums: [], savedAlbumsLoaded: false, albumsLoadFailed: false });
    let releaseAlbums!: (albums: unknown) => void;
    const albumsGate = new Promise<unknown>((resolve) => { releaseAlbums = resolve; });
    let albumReads = 0;
    invokeMock.mockImplementation(async (cmd: string) => {
      if (cmd === 'photo_list_albums') { albumReads += 1; return albumsGate; }
      if (cmd === 'photo_add_album') return freshAlbum;
      return responses[cmd] ?? null;
    });
    const loading = useAppStore.getState().refreshAll();
    await vi.waitFor(() => expect(albumReads).toBe(1));
    // The add LANDS during the flight (albumsSeq bumps via setSavedAlbums).
    await useAppStore.getState().addAlbum('fresh-album-37', 'Fresh Album');
    expect(useAppStore.getState().savedAlbums).toEqual([freshAlbum]);
    // The stale snapshot (a different album entirely) must be discarded,
    // including its would-be loaded=true normalization.
    releaseAlbums([{ albumSlug: 'stale-album-37', displayName: 'Stale', albumUrl: '', isEnabled: true, addedAt: 1 }]);
    await loading;
    expect(useAppStore.getState().savedAlbums).toEqual([freshAlbum]);
    expect(useAppStore.getState().savedAlbumsLoaded).toBe(false);
    expect(useAppStore.getState().albumsLoadFailed).toBe(false);
  });

  it('round-37 #2: refreshAll presets stale guard — a preset saved during the flight survives the load snapshot (flags keep prior values)', async () => {
    const freshPreset = { presetId: 'p-fresh-37', wallpaperId: 'workshop:1', name: 'Fresh37', properties: { a: 37 }, adjustments: {} };
    useAppStore.setState({
      wallpapers: [{ wallpaperId: 'workshop:1', userProperties: {}, adjustments: {} } as never],
      presetsByWallpaper: { 'workshop:1': [] },
      presetsLoaded: false, presetsLoadFailed: false,
    });
    let releasePresets!: (presets: unknown) => void;
    const presetsGate = new Promise<unknown>((resolve) => { releasePresets = resolve; });
    let presetReads = 0;
    invokeMock.mockImplementation(async (cmd: string) => {
      if (cmd === 'wallpaper_list_presets') { presetReads += 1; return presetsGate; }
      if (cmd === 'wallpaper_save_preset') return freshPreset;
      return responses[cmd] ?? null;
    });
    const loading = useAppStore.getState().refreshAll();
    await vi.waitFor(() => expect(presetReads).toBe(1));
    // The preset save LANDS during the flight (presetsSeq bumps).
    await useAppStore.getState().savePreset('workshop:1', 'Fresh37');
    expect(useAppStore.getState().presetsByWallpaper['workshop:1']).toEqual([freshPreset]);
    releasePresets({ 'workshop:1': [{ presetId: 'p-stale-37', wallpaperId: 'workshop:1', name: 'Stale', properties: {}, adjustments: {} }] });
    await loading;
    expect(useAppStore.getState().presetsByWallpaper['workshop:1']).toEqual([freshPreset]);
    expect(useAppStore.getState().presetsLoaded).toBe(false);
    expect(useAppStore.getState().presetsLoadFailed).toBe(false);
  });

  it('round-37 #2: refreshAll steamAccount stale guard — a sign-in landing during the flight is not overwritten by the load snapshot', async () => {
    useAppStore.setState({ steamAccount: 'prior-account-37' });
    let releaseSteam!: (account: unknown) => void;
    const steamGate = new Promise<unknown>((resolve) => { releaseSteam = resolve; });
    let steamReads = 0;
    invokeMock.mockImplementation(async (cmd: string) => {
      if (cmd === 'steam_account') { steamReads += 1; return steamGate; }
      if (cmd === 'steam_login_credentials') return 'fresher-user-37';
      return responses[cmd] ?? null;
    });
    const loading = useAppStore.getState().refreshAll();
    await vi.waitFor(() => expect(steamReads).toBe(1));
    // The sign-in LANDS during the flight (steamAccountLandedSeq bumps).
    await useAppStore.getState().submitSteamCredentials('fresher-user-37', 'pw');
    expect(useAppStore.getState().steamAccount).toBe('fresher-user-37');
    releaseSteam('stale-load-user-37');
    await loading;
    expect(useAppStore.getState().steamAccount).toBe('fresher-user-37');
    expect(useAppStore.getState().steamAccount).not.toBe('stale-load-user-37');
  });

  for (const light of [false, true]) {
    it(`landed-empty monitors+wallpapers slices own their slices during a ${light ? 'light' : 'full'} load flight`, async () => {
      useAppStore.setState({
        wallpapers: [{ wallpaperId: 'workshop:1', userProperties: {}, adjustments: {} } as never],
        monitors: [{ monitorId: 'M1', userPaused: false } as never],
        selectedMonitorId: 'M1',
      });
      let releaseMonitors!: (monitors: unknown) => void;
      const monitorsGate = new Promise<unknown>((resolve) => { releaseMonitors = resolve; });
      let releaseWallpapers!: (listed: unknown) => void;
      const wallpapersGate = new Promise<unknown>((resolve) => { releaseWallpapers = resolve; });
      let monitorCalls = 0;
      let wallpaperCalls = 0;
      invokeMock.mockImplementation(async (cmd: string) => {
        if (cmd === 'monitors_list') {
          monitorCalls += 1;
          return monitorCalls === 1 ? monitorsGate : [];
        }
        if (cmd === 'library_list_wallpapers') {
          wallpaperCalls += 1;
          return wallpaperCalls === 1 ? wallpapersGate : responses[cmd] ?? null;
        }
        return responses[cmd] ?? null;
      });
      const loading = useAppStore.getState().refreshAll(light ? { light: true } : undefined);
      await vi.waitFor(() => expect(monitorCalls).toBe(1));
      await vi.waitFor(() => expect(wallpaperCalls).toBe(1));
      // Landed-empty landings during the flight: a live refresh lands ZERO
      // monitors, and deleting the only wallpaper lands an EMPTY wallpapers
      // slice. Emptiness is not "never landed": both landed seqs moved, so
      // the load snapshot must not resurrect either slice.
      await useAppStore.getState().refreshLive();
      expect(useAppStore.getState().monitors).toEqual([]);
      await useAppStore.getState().deleteWallpaper('workshop:1');
      expect(useAppStore.getState().wallpapers).toEqual([]);
      releaseMonitors([{ monitorId: 'M-load', userPaused: false }]);
      releaseWallpapers([{ wallpaperId: 'workshop:loaded', userProperties: {}, adjustments: {} }]);
      await loading;
      expect(useAppStore.getState().monitors).toEqual([]);
      expect(useAppStore.getState().wallpapers).toEqual([]);
      expect(useAppStore.getState().selectedMonitorId).toBeNull();
    });
  }

  it('deleteWallpaper error-path re-list: stale merge keeps fresher local data, adds snapshot-only items, and still scrubs the target + its playlist/monitor', async () => {
    useAppStore.setState({
      wallpapers: [
        { wallpaperId: 'workshop:1', userProperties: {}, adjustments: {} } as never,
        { wallpaperId: 'workshop:2', isFavorite: false, userProperties: {}, adjustments: {} } as never,
      ],
      playlists: [{ playlistId: 'pl1', name: 'P1', mode: 'mixed', intervalSeconds: 60, items: [{ kind: 'workshop', wallpaperId: 'workshop:1' }] } as never],
      selectedPlaylistId: 'pl1',
      monitors: [{ monitorId: 'M1', userPaused: false, activeSource: { kind: 'playlist', playlistId: 'pl1' }, activeWallpaperId: 'workshop:1' } as never],
    });
    let releaseList!: (listed: unknown) => void;
    const listGate = new Promise<unknown>((resolve) => { releaseList = resolve; });
    const imported = { wallpaperId: 'workshop:3', userProperties: {}, adjustments: {} };
    invokeMock.mockImplementation(async (cmd: string) => {
      if (cmd === 'library_delete_wallpaper') throw new Error('files locked');
      if (cmd === 'library_list_wallpapers') return listGate;
      if (cmd === 'library_import_local') return imported;
      return responses[cmd] ?? null;
    });
    const deleting = useAppStore.getState().deleteWallpaper('workshop:1');
    const deletingAssert = expect(deleting).rejects.toThrow('files locked');
    await vi.waitFor(() => expect(invokeMock.mock.calls.some(([cmd]) => cmd === 'library_list_wallpapers')).toBe(true));
    // Fresher landings during the error-path re-list: a favorite on
    // workshop:2 and a locally imported workshop:3.
    await useAppStore.getState().setWallpaperFavorite('workshop:2', true);
    await useAppStore.getState().importLocalWallpaper('/walls/new');
    // Stale snapshot: the backend row is already gone (post-row file-removal
    // failure — the re-list confirms the row deletion), workshop:2
    // unfavorited, and a backend-only workshop:4.
    releaseList([
      { wallpaperId: 'workshop:2', isFavorite: false, userProperties: {}, adjustments: {} },
      { wallpaperId: 'workshop:4', userProperties: {}, adjustments: {} },
    ]);
    await deletingAssert;
    const wallpapers = useAppStore.getState().wallpapers;
    // Target scrubbed from local state…
    expect(wallpapers.map((w) => w.wallpaperId)).not.toContain('workshop:1');
    // …the mid-flight favorite and import survive the stale merge…
    expect(wallpapers.find((w) => w.wallpaperId === 'workshop:2')?.isFavorite).toBe(true);
    expect(wallpapers.map((w) => w.wallpaperId)).toContain('workshop:3');
    // …and the snapshot-only item is still added (upsert-only stale branch).
    expect(wallpapers.map((w) => w.wallpaperId)).toContain('workshop:4');
    // The local scrub mirrors the backend's: emptied playlist dropped,
    // its display falls back to Photos, selection repaired.
    expect(useAppStore.getState().playlists).toEqual([]);
    expect(useAppStore.getState().selectedPlaylistId).toBeNull();
    expect(useAppStore.getState().monitors[0]).toMatchObject({ activeSource: { kind: 'photo_api' }, activeWallpaperId: null });
  });

  it('deleteWallpaper scrub DIRECT-WORKSHOP branch: a display sourced directly to the deleted wallpaper falls back on that clause alone (activeWallpaperId null, playlist survives)', async () => {
    useAppStore.setState({
      wallpapers: [
        { wallpaperId: 'workshop:1', userProperties: {}, adjustments: {} } as never,
        { wallpaperId: 'workshop:2', userProperties: {}, adjustments: {} } as never,
      ],
      playlists: [{ playlistId: 'pl-survivor', name: 'Survivor', mode: 'mixed', intervalSeconds: 60, items: [{ kind: 'photo_api_draw' }] } as never],
      selectedPlaylistId: 'pl-survivor',
      monitors: [
        // Direct-workshop display: the ONLY scrub clause that can catch it
        // is `activeSource.kind === 'workshop' && wallpaperId matches`
        // (activeWallpaperId is null, and no playlist is dropped).
        { monitorId: 'M1', userPaused: false, activeSource: { kind: 'workshop', wallpaperId: 'workshop:1' }, activeWallpaperId: null } as never,
        { monitorId: 'M2', userPaused: false, activeSource: { kind: 'playlist', playlistId: 'pl-survivor' }, activeWallpaperId: 'workshop:2' } as never,
      ],
    });
    await useAppStore.getState().deleteWallpaper('workshop:1');
    expect(useAppStore.getState().monitors[0]).toMatchObject({ activeSource: { kind: 'photo_api' }, activeWallpaperId: null });
    // The surviving playlist display is untouched (control).
    expect(useAppStore.getState().monitors[1]).toMatchObject({ activeSource: { kind: 'playlist', playlistId: 'pl-survivor' }, activeWallpaperId: 'workshop:2' });
    expect(useAppStore.getState().playlists.map((p) => p.playlistId)).toEqual(['pl-survivor']);
    expect(useAppStore.getState().selectedPlaylistId).toBe('pl-survivor');
  });

  it('deleteWallpaper scrub SURVIVING-PLAYLIST branch: a display still sourced to a surviving playlist falls back via its deleted activeWallpaperId while the playlist itself survives', async () => {
    useAppStore.setState({
      wallpapers: [
        { wallpaperId: 'workshop:1', userProperties: {}, adjustments: {} } as never,
        { wallpaperId: 'workshop:2', userProperties: {}, adjustments: {} } as never,
      ],
      playlists: [{ playlistId: 'pl1', name: 'P1', mode: 'mixed', intervalSeconds: 60, items: [{ kind: 'workshop', wallpaperId: 'workshop:1' }, { kind: 'workshop', wallpaperId: 'workshop:2' }] } as never],
      selectedPlaylistId: 'pl1',
      monitors: [
        // Surviving-playlist display showing the deleted item: pl1 is NOT
        // dropped (workshop:2 remains), so only the
        // `activeWallpaperId === deleted` clause can fall this display back.
        { monitorId: 'M1', userPaused: false, activeSource: { kind: 'playlist', playlistId: 'pl1' }, activeWallpaperId: 'workshop:1' } as never,
      ],
    });
    await useAppStore.getState().deleteWallpaper('workshop:1');
    // Playlist survives with just workshop:2, selection kept…
    expect(useAppStore.getState().playlists).toHaveLength(1);
    expect(useAppStore.getState().playlists[0].items).toEqual([{ kind: 'workshop', wallpaperId: 'workshop:2' }]);
    expect(useAppStore.getState().selectedPlaylistId).toBe('pl1');
    // …yet the display falls back to Photos (not left showing the deleted item).
    expect(useAppStore.getState().monitors[0]).toMatchObject({ activeSource: { kind: 'photo_api' }, activeWallpaperId: null });
  });

  it('deleteWallpaper PRE-row failure leaves local state intact when the re-list still contains the row', async () => {
    useAppStore.setState({
      wallpapers: [
        { wallpaperId: 'workshop:1', userProperties: {}, adjustments: {} } as never,
        { wallpaperId: 'workshop:2', userProperties: {}, adjustments: {} } as never,
      ],
      playlists: [{ playlistId: 'pl1', name: 'P1', mode: 'mixed', intervalSeconds: 60, items: [{ kind: 'workshop', wallpaperId: 'workshop:1' }] } as never],
      selectedPlaylistId: 'pl1',
      monitors: [{ monitorId: 'M1', userPaused: false, activeSource: { kind: 'playlist', playlistId: 'pl1' }, activeWallpaperId: 'workshop:1' } as never],
    });
    invokeMock.mockImplementation(async (cmd: string) => {
      if (cmd === 'library_delete_wallpaper') throw new Error('Wallpaper is not in the library');
      if (cmd === 'library_list_wallpapers') {
        // Row still there: the backend aborted BEFORE the row delete, so no
        // playlist/monitor scrub has happened backend-side either.
        return [
          { wallpaperId: 'workshop:1', userProperties: {}, adjustments: {} },
          { wallpaperId: 'workshop:2', userProperties: {}, adjustments: {} },
        ];
      }
      return responses[cmd] ?? null;
    });
    await expect(useAppStore.getState().deleteWallpaper('workshop:1')).rejects.toThrow('not in the library');
    // Pre-row intact (the `listed !== null` rowGone branch): the failed
    // delete must not scrub the wallpaper, its playlist references, its
    // display, or the selection locally.
    expect(useAppStore.getState().wallpapers.map((w) => w.wallpaperId)).toEqual(['workshop:1', 'workshop:2']);
    expect(useAppStore.getState().playlists.map((p) => p.playlistId)).toEqual(['pl1']);
    expect(useAppStore.getState().selectedPlaylistId).toBe('pl1');
    expect(useAppStore.getState().monitors[0]).toMatchObject({ activeSource: { kind: 'playlist', playlistId: 'pl1' }, activeWallpaperId: 'workshop:1' });
  });

  it('deleteWallpaper error path with a FAILED re-list scrubs on the post-row wording branch', async () => {
    useAppStore.setState({
      wallpapers: [
        { wallpaperId: 'workshop:1', userProperties: {}, adjustments: {} } as never,
        { wallpaperId: 'workshop:2', userProperties: {}, adjustments: {} } as never,
      ],
      playlists: [{ playlistId: 'pl1', name: 'P1', mode: 'mixed', intervalSeconds: 60, items: [{ kind: 'workshop', wallpaperId: 'workshop:1' }] } as never],
      selectedPlaylistId: 'pl1',
      monitors: [{ monitorId: 'M1', userPaused: false, activeSource: { kind: 'playlist', playlistId: 'pl1' }, activeWallpaperId: 'workshop:1' } as never],
    });
    invokeMock.mockImplementation(async (cmd: string) => {
      if (cmd === 'library_delete_wallpaper') throw new Error('Removed from library but deleting files failed: locked');
      if (cmd === 'library_list_wallpapers') throw new Error('list down');
      return responses[cmd] ?? null;
    });
    await expect(useAppStore.getState().deleteWallpaper('workshop:1')).rejects.toThrow('Removed from library but');
    // The re-list failed, so `rowGone` came from the post-row error wording
    // alone: the local scrub must still land (target gone, emptied playlist
    // dropped, display falls back to Photos, selection repaired).
    expect(useAppStore.getState().wallpapers.map((w) => w.wallpaperId)).toEqual(['workshop:2']);
    expect(useAppStore.getState().playlists).toEqual([]);
    expect(useAppStore.getState().selectedPlaylistId).toBeNull();
    expect(useAppStore.getState().monitors[0]).toMatchObject({ activeSource: { kind: 'photo_api' }, activeWallpaperId: null });
  });

  it('deleteWallpaper error path with a FAILED re-list leaves state intact on the pre-row wording branch', async () => {
    useAppStore.setState({
      wallpapers: [
        { wallpaperId: 'workshop:1', userProperties: {}, adjustments: {} } as never,
        { wallpaperId: 'workshop:2', userProperties: {}, adjustments: {} } as never,
      ],
      playlists: [{ playlistId: 'pl1', name: 'P1', mode: 'mixed', intervalSeconds: 60, items: [{ kind: 'workshop', wallpaperId: 'workshop:1' }] } as never],
      selectedPlaylistId: 'pl1',
      monitors: [{ monitorId: 'M1', userPaused: false, activeSource: { kind: 'playlist', playlistId: 'pl1' }, activeWallpaperId: 'workshop:1' } as never],
    });
    invokeMock.mockImplementation(async (cmd: string) => {
      if (cmd === 'library_delete_wallpaper') throw new Error('files locked');
      if (cmd === 'library_list_wallpapers') throw new Error('list down');
      return responses[cmd] ?? null;
    });
    await expect(useAppStore.getState().deleteWallpaper('workshop:1')).rejects.toThrow('files locked');
    // Same failed re-list, generic wording: NOT a confirmed post-row
    // failure, so nothing is scrubbed locally (the other wording branch).
    expect(useAppStore.getState().wallpapers.map((w) => w.wallpaperId)).toEqual(['workshop:1', 'workshop:2']);
    expect(useAppStore.getState().playlists.map((p) => p.playlistId)).toEqual(['pl1']);
    expect(useAppStore.getState().selectedPlaylistId).toBe('pl1');
    expect(useAppStore.getState().monitors[0]).toMatchObject({ activeSource: { kind: 'playlist', playlistId: 'pl1' }, activeWallpaperId: 'workshop:1' });
  });

  it('deleteWallpaper error-path scrub bumps the monitors landed-epoch: an in-flight load snapshot must not overwrite the scrubbed monitors', async () => {
    useAppStore.setState({
      wallpapers: [
        { wallpaperId: 'workshop:1', userProperties: {}, adjustments: {} } as never,
        { wallpaperId: 'workshop:2', userProperties: {}, adjustments: {} } as never,
      ],
      playlists: [{ playlistId: 'pl1', name: 'P1', mode: 'mixed', intervalSeconds: 60, items: [{ kind: 'workshop', wallpaperId: 'workshop:1' }] } as never],
      selectedPlaylistId: 'pl1',
      monitors: [{ monitorId: 'M1', userPaused: false, activeSource: { kind: 'playlist', playlistId: 'pl1' }, activeWallpaperId: 'workshop:1' } as never],
      selectedMonitorId: 'M1',
    });
    let releaseMonitors!: (monitors: unknown) => void;
    const monitorsGate = new Promise<unknown>((resolve) => { releaseMonitors = resolve; });
    let monitorCalls = 0;
    invokeMock.mockImplementation(async (cmd: string) => {
      if (cmd === 'library_delete_wallpaper') throw new Error('files locked');
      if (cmd === 'monitors_list') {
        monitorCalls += 1;
        return monitorCalls === 1 ? monitorsGate : [{ monitorId: 'M1', userPaused: false }];
      }
      if (cmd === 'library_list_wallpapers') {
        return [{ wallpaperId: 'workshop:2', userProperties: {}, adjustments: {} }];
      }
      return responses[cmd] ?? null;
    });
    const loading = useAppStore.getState().refreshAll();
    await vi.waitFor(() => expect(monitorCalls).toBe(1));
    // The delete fails, its error-path re-list + scrub land during the load
    // flight (bumps the monitors landed-epoch and rewrites M1 locally).
    await expect(useAppStore.getState().deleteWallpaper('workshop:1')).rejects.toThrow('files locked');
    expect(useAppStore.getState().monitors[0]).toMatchObject({ activeSource: { kind: 'photo_api' }, activeWallpaperId: null });
    // The load's stale monitors snapshot still shows the deleted playlist
    // playing on M1: landing it would undo the scrub.
    releaseMonitors([{ monitorId: 'M1', userPaused: false, activeSource: { kind: 'playlist', playlistId: 'pl1' }, activeWallpaperId: 'workshop:1', name: 'stale-load' }]);
    await loading;
    expect(useAppStore.getState().monitors[0]).toMatchObject({ activeSource: { kind: 'photo_api' }, activeWallpaperId: null });
    expect(useAppStore.getState().monitors[0]).not.toMatchObject({ name: 'stale-load' });
  });

  it('a pre-delete refreshLive landing after the delete scrub is dropped (the refreshLiveSeq bump distinguishes it)', async () => {
    // refreshLive (not refreshAll) variant of the scrub-epoch pin above: the
    // live snapshot was READ before the delete, the scrub lands during its
    // flight, and deleteWallpaper's refreshLiveSeq bump is what distinguishes
    // this pre-delete flight from a refresh started after the scrub (which
    // must land normally). The stale snapshot must not resurrect the scrubbed
    // playlist source on M1.
    useAppStore.setState({
      wallpapers: [
        { wallpaperId: 'workshop:1', userProperties: {}, adjustments: {} } as never,
        { wallpaperId: 'workshop:2', userProperties: {}, adjustments: {} } as never,
      ],
      playlists: [{ playlistId: 'pl1', name: 'P1', mode: 'mixed', intervalSeconds: 60, items: [{ kind: 'workshop', wallpaperId: 'workshop:1' }] } as never],
      selectedPlaylistId: 'pl1',
      monitors: [{ monitorId: 'M1', userPaused: false, activeSource: { kind: 'playlist', playlistId: 'pl1' }, activeWallpaperId: 'workshop:1' } as never],
      selectedMonitorId: 'M1',
    });
    let releaseMonitors!: (monitors: unknown) => void;
    const monitorsGate = new Promise<unknown>((resolve) => { releaseMonitors = resolve; });
    let releaseRelaunched!: (monitors: unknown) => void;
    const relaunchedGate = new Promise<unknown>((resolve) => { releaseRelaunched = resolve; });
    let monitorCalls = 0;
    invokeMock.mockImplementation(async (cmd: string) => {
      if (cmd === 'monitors_list') {
        monitorCalls += 1;
        // First call is the pre-delete refreshLive (held).
        if (monitorCalls === 1) return monitorsGate;
        // Second call is the refreshLive relaunched when the dropped
        // pre-delete refresh settles (also held, so it cannot mask a
        // transient wrong landing of the stale snapshot below).
        if (monitorCalls === 2) return relaunchedGate;
        return [{ monitorId: 'M1', userPaused: false, activeSource: { kind: 'photo_api' }, activeWallpaperId: null, name: 'post-scrub-extra' }];
      }
      return responses[cmd] ?? null;
    });
    const refreshing = useAppStore.getState().refreshLive();
    await vi.waitFor(() => expect(monitorCalls).toBe(1));
    // The delete succeeds and its scrub lands during the refresh flight.
    await useAppStore.getState().deleteWallpaper('workshop:1');
    expect(useAppStore.getState().monitors[0]).toMatchObject({ activeSource: { kind: 'photo_api' }, activeWallpaperId: null });
    // The pre-delete snapshot still shows the deleted playlist playing on M1.
    releaseMonitors([{ monitorId: 'M1', userPaused: false, activeSource: { kind: 'playlist', playlistId: 'pl1' }, activeWallpaperId: 'workshop:1', name: 'stale-refresh' }]);
    await refreshing;
    await Promise.resolve();
    await Promise.resolve();
    // INTERMEDIATE state (cf. the relaunched-refreshLive pin above): the
    // dropped pre-delete refresh has SETTLED and its relaunch is in flight
    // (monitorCalls 2, still gated) — the scrubbed monitors must still be
    // exactly there. This distinguishes the refreshLiveSeq guard dropping
    // the stale snapshot from a relaunch that landed over a transient
    // wrong landing: if the stale snapshot had landed, the playlist
    // source / stale-refresh name would show NOW, before the relaunch.
    expect(monitorCalls).toBe(2);
    expect(useAppStore.getState().monitors[0]).toMatchObject({ activeSource: { kind: 'photo_api' }, activeWallpaperId: null });
    expect(useAppStore.getState().monitors[0]).not.toMatchObject({ name: 'stale-refresh' });
    expect(useAppStore.getState().monitors[0].name).not.toBe('stale-refresh');
    // The relaunched post-scrub refresh (seq-distinguishable: started after
    // the delete bump) lands normally over the scrub.
    releaseRelaunched([{ monitorId: 'M1', userPaused: false, activeSource: { kind: 'photo_api' }, activeWallpaperId: null, name: 'post-scrub-refresh' }]);
    await vi.waitFor(() => expect(useAppStore.getState().monitors[0].name).toBe('post-scrub-refresh'));
    expect(useAppStore.getState().monitors[0]).toMatchObject({ activeSource: { kind: 'photo_api' }, activeWallpaperId: null });
    expect(useAppStore.getState().monitors[0]).not.toMatchObject({ name: 'stale-refresh' });
  });

  it('write-error recovery does not resurrect the failed item when it was deleted mid-fetch (resurrectsDeleted fallback)', async () => {
    useAppStore.setState({
      wallpapers: [
        { wallpaperId: 'workshop:1', workshopId: '1', isFavorite: false, userProperties: { rain_speed: 1 }, adjustments: {} } as never,
        { wallpaperId: 'workshop:2', workshopId: '2', isFavorite: false, userProperties: {}, adjustments: {} } as never,
      ],
    });
    let releaseList!: (listed: unknown) => void;
    const listGate = new Promise<unknown>((resolve) => { releaseList = resolve; });
    invokeMock.mockImplementation(async (cmd: string) => {
      if (cmd === 'monitor_update_property') throw new Error('write refused');
      if (cmd === 'library_list_wallpapers') return listGate;
      return responses[cmd] ?? null;
    });
    const writing = useAppStore.getState().updateWallpaperProperty('workshop:1', 'rain_speed', 9.9);
    const writingAssert = expect(writing).rejects.toThrow('write refused');
    await vi.waitFor(() => expect(invokeMock.mock.calls.some(([cmd]) => cmd === 'library_list_wallpapers')).toBe(true));
    // The FAILED item itself is deleted while the recovery fetch is in
    // flight (tombstone landed after fetch start).
    await useAppStore.getState().deleteWallpaper('workshop:1');
    expect(useAppStore.getState().wallpapers.map((w) => w.wallpaperId)).toEqual(['workshop:2']);
    // Recovery snapshot carries the backend rollback for the failed item
    // plus a genuinely new workshop:3.
    releaseList([
      { wallpaperId: 'workshop:1', workshopId: '1', isFavorite: false, userProperties: { rain_speed: 1 }, adjustments: {} },
      { wallpaperId: 'workshop:2', workshopId: '2', isFavorite: false, userProperties: {}, adjustments: {} },
      { wallpaperId: 'workshop:3', workshopId: '3', isFavorite: false, userProperties: {}, adjustments: {} },
    ]);
    await writingAssert;
    // resurrectsDeleted(fresh) is true, so the targeted rollback is skipped
    // and the fallback mergeNew only adds the never-deleted new item.
    expect(useAppStore.getState().wallpapers.map((w) => w.wallpaperId)).not.toContain('workshop:1');
    // Round-38 #5: EXACT list (order included) — arrayContaining let a
    // phantom extra entry (or a wrong order) pass the stale-merge pin.
    expect(useAppStore.getState().wallpapers.map((w) => w.wallpaperId)).toEqual(['workshop:2', 'workshop:3']);
    expect(useAppStore.getState().writeError).toContain('write refused');
  });

  it('round-34: write-error recovery ABSENT-at-start twin — the failed item absent at recovery start, deleted mid-fetch, is not resurrected (tombstone-only)', async () => {
    // Twin of the resurrectsDeleted pin above: there the failed item was
    // present at recovery start, so the present-at-start-gone clause
    // could save it. Here the failed id is ABSENT at recovery start —
    // only wasDeletedDuringFlight (tombstone generation moved during
    // the recovery fetch) can keep it out.
    const absent = 'workshop:recovery-absent-34d';
    const fresh = 'workshop:recovery-new-34d';
    useAppStore.setState({
      wallpapers: [
        { wallpaperId: 'workshop:2', workshopId: '2', isFavorite: false, userProperties: {}, adjustments: {} } as never,
      ],
    });
    let releaseList!: (listed: unknown) => void;
    const listGate = new Promise<unknown>((resolve) => { releaseList = resolve; });
    invokeMock.mockImplementation(async (cmd: string) => {
      if (cmd === 'monitor_update_property') throw new Error('write refused');
      if (cmd === 'library_list_wallpapers') return listGate;
      return responses[cmd] ?? null;
    });
    const writing = useAppStore.getState().updateWallpaperProperty(absent, 'rain_speed', 9.9);
    const writingAssert = expect(writing).rejects.toThrow('write refused');
    await vi.waitFor(() => expect(invokeMock.mock.calls.some(([cmd]) => cmd === 'library_list_wallpapers')).toBe(true));
    // The failed (absent) item is deleted while the recovery fetch flies.
    await useAppStore.getState().deleteWallpaper(absent);
    releaseList([
      { wallpaperId: absent, workshopId: '34d', isFavorite: false, userProperties: { rain_speed: 1 }, adjustments: {} },
      { wallpaperId: 'workshop:2', workshopId: '2', isFavorite: false, userProperties: {}, adjustments: {} },
      { wallpaperId: fresh, workshopId: '34d-new', isFavorite: false, userProperties: {}, adjustments: {} },
    ]);
    await writingAssert;
    expect(useAppStore.getState().wallpapers.map((w) => w.wallpaperId)).not.toContain(absent);
    // Round-38 #5: EXACT list (order included), as the resurrectsDeleted twin.
    expect(useAppStore.getState().wallpapers.map((w) => w.wallpaperId)).toEqual(['workshop:2', fresh]);
    expect(useAppStore.getState().writeError).toContain('write refused');
  });

  it('deletePlaylist reload race: a monitors landing during the reload makes the stale reload snapshot skip entirely', async () => {
    await useAppStore.getState().initAppListeners();
    useAppStore.setState({
      playlists: [{ playlistId: 'a', name: 'A' } as never, { playlistId: 'b', name: 'B' } as never],
      selectedPlaylistId: 'a',
      monitors: [{ monitorId: 'M1', userPaused: false, activeSource: { kind: 'playlist', playlistId: 'a' }, activeWallpaperId: null } as never],
    });
    let releaseMonitors!: (monitors: unknown) => void;
    const monitorsGate = new Promise<unknown>((resolve) => { releaseMonitors = resolve; });
    invokeMock.mockImplementation(async (cmd: string) => {
      if (cmd === 'monitors_list') return monitorsGate;
      return responses[cmd] ?? null;
    });
    // Round-29 #2: clear invocations so the waitFor below can only be
    // satisfied by deletePlaylist's gated reload — initAppListeners' own
    // load already called monitors_list once and would satisfy it early
    // (before the reload fetch is even entered).
    invokeMock.mockClear();
    const deleting = useAppStore.getState().deletePlaylist('a');
    await vi.waitFor(() => expect(invokeMock.mock.calls.some(([cmd]) => cmd === 'monitors_list')).toBe(true));
    // A wallpaper://changed landing during the reload is fresher than the
    // reload snapshot (monitors landed-epoch moved).
    listeners.get('wallpaper://changed')!({
      payload: {
        monitorId: 'M1',
        source: { kind: 'workshop', wallpaperId: 'workshop:9' },
        currentItem: { wallpaperId: 'workshop:9', title: 'Fresh', type: 'video' },
        transitionUsed: 'crossfade',
      } as never,
    });
    expect(useAppStore.getState().monitors[0].activeSource).toEqual({ kind: 'workshop', wallpaperId: 'workshop:9' });
    releaseMonitors([{ monitorId: 'M1', userPaused: false, activeSource: { kind: 'playlist', playlistId: 'a' }, activeWallpaperId: null, name: 'stale-reload' }]);
    await deleting;
    expect(useAppStore.getState().playlists.map((p) => p.playlistId)).toEqual(['b']);
    expect(useAppStore.getState().selectedPlaylistId).toBeNull();
    // Stale reload skipped: the fresher event's source survives.
    expect(useAppStore.getState().monitors[0].activeSource).toEqual({ kind: 'workshop', wallpaperId: 'workshop:9' });
    expect(useAppStore.getState().monitors[0]).not.toMatchObject({ name: 'stale-reload' });
  });

  it('deletePlaylist reload race: a fresh landing that REMOVES the selected monitor repairs selectedMonitorId, and the stale reload does not resurrect either', async () => {
    await useAppStore.getState().initAppListeners();
    useAppStore.setState({
      playlists: [{ playlistId: 'a', name: 'A' } as never, { playlistId: 'b', name: 'B' } as never],
      selectedPlaylistId: 'a',
      selectedMonitorId: 'M1',
      monitors: [
        { monitorId: 'M1', userPaused: false, activeSource: { kind: 'playlist', playlistId: 'a' }, activeWallpaperId: null } as never,
        { monitorId: 'M2', userPaused: false, activeSource: { kind: 'photo_api' }, activeWallpaperId: null } as never,
      ],
    });
    let releaseReload!: (monitors: unknown) => void;
    const reloadGate = new Promise<unknown>((resolve) => { releaseReload = resolve; });
    let monitorCalls = 0;
    invokeMock.mockImplementation(async (cmd: string) => {
      if (cmd === 'monitors_list') {
        monitorCalls += 1;
        // First call is deletePlaylist's reload fetch (held); the fresher
        // refreshLive landing below reads a backend with ONLY M2 left.
        return monitorCalls === 1 ? reloadGate : [{ monitorId: 'M2', userPaused: false, activeSource: { kind: 'photo_api' }, activeWallpaperId: null }];
      }
      return responses[cmd] ?? null;
    });
    const deleting = useAppStore.getState().deletePlaylist('a');
    await vi.waitFor(() => expect(monitorCalls).toBe(1));
    // Fresher landing REMOVES the selected monitor M1 entirely.
    await useAppStore.getState().refreshLive();
    expect(useAppStore.getState().monitors.map((m) => m.monitorId)).toEqual(['M2']);
    // The fresh landing itself repairs the selection to the remaining display.
    expect(useAppStore.getState().selectedMonitorId).toBe('M2');
    // The stale reload snapshot still lists M1: landing it would resurrect
    // the removed display AND its selection claim — it must skip wholesale.
    releaseReload([
      { monitorId: 'M1', userPaused: false, activeSource: { kind: 'playlist', playlistId: 'a' }, activeWallpaperId: null },
      { monitorId: 'M2', userPaused: false, activeSource: { kind: 'photo_api' }, activeWallpaperId: null },
    ]);
    await deleting;
    expect(useAppStore.getState().monitors.map((m) => m.monitorId)).toEqual(['M2']);
    expect(useAppStore.getState().selectedMonitorId).toBe('M2');
    expect(useAppStore.getState().playlists.map((p) => p.playlistId)).toEqual(['b']);
    expect(useAppStore.getState().selectedPlaylistId).toBeNull();
  });

  it('applyMonitorSource showList race: a monitors landing during the post-apply list fetch makes the stale list skip', async () => {
    await useAppStore.getState().initAppListeners();
    useAppStore.setState({
      monitors: [{ monitorId: 'M1', userPaused: false, activeSource: { kind: 'photo_api' }, activeWallpaperId: null } as never],
      wallpapers: [],
    });
    let releaseMonitors!: (monitors: unknown) => void;
    const monitorsGate = new Promise<unknown>((resolve) => { releaseMonitors = resolve; });
    invokeMock.mockImplementation(async (cmd: string) => {
      if (cmd === 'monitors_list') return monitorsGate;
      return responses[cmd] ?? null;
    });
    // Round-29 #2: clear invocations so the waitFor below proves the
    // gated showList fetch was entered — initAppListeners' load already
    // called monitors_list and would satisfy the bare wait early.
    invokeMock.mockClear();
    const applying = useAppStore.getState().applyMonitorSource('M1', { kind: 'photo_api' });
    await vi.waitFor(() => expect(invokeMock.mock.calls.some(([cmd]) => cmd === 'monitors_list')).toBe(true));
    // Fresher monitors landing during showList's fetch (epoch moved).
    listeners.get('wallpaper://changed')!({
      payload: {
        monitorId: 'M1',
        source: { kind: 'workshop', wallpaperId: 'workshop:9' },
        currentItem: { wallpaperId: 'workshop:9', title: 'Fresh', type: 'video' },
        transitionUsed: 'crossfade',
      } as never,
    });
    expect(useAppStore.getState().monitors[0].activeSource).toEqual({ kind: 'workshop', wallpaperId: 'workshop:9' });
    releaseMonitors([{ monitorId: 'M1', userPaused: false, activeSource: { kind: 'photo_api' }, activeWallpaperId: null, name: 'stale-showlist' }]);
    await applying;
    expect(useAppStore.getState().monitors[0].activeSource).toEqual({ kind: 'workshop', wallpaperId: 'workshop:9' });
    expect(useAppStore.getState().monitors[0]).not.toMatchObject({ name: 'stale-showlist' });
  });

  it('applyMonitorSource showList race: a monitors landing that REMOVES the monitor during the post-apply fetch is not re-inserted by the stale list', async () => {
    // Removed-monitor variant of the pin above: the fresher landing is a
    // refreshLive whose snapshot no longer contains M1 at all. Displays a
    // snapshot removes count as landed for their per-monitor seq, so the
    // stale showList snapshot (which still lists M1) must skip entirely —
    // merging it would re-insert the removed display.
    await useAppStore.getState().initAppListeners();
    useAppStore.setState({
      monitors: [{ monitorId: 'M1', userPaused: false, activeSource: { kind: 'photo_api' }, activeWallpaperId: null } as never],
      selectedMonitorId: 'M1',
      wallpapers: [],
    });
    let releaseShowList!: (monitors: unknown) => void;
    const showListGate = new Promise<unknown>((resolve) => { releaseShowList = resolve; });
    let monitorCalls = 0;
    invokeMock.mockImplementation(async (cmd: string) => {
      if (cmd === 'monitors_list') {
        monitorCalls += 1;
        // First call is the apply's showList fetch (held); the refreshLive
        // landing reads a backend that no longer has M1.
        return monitorCalls === 1 ? showListGate : [];
      }
      return responses[cmd] ?? null;
    });
    const applying = useAppStore.getState().applyMonitorSource('M1', { kind: 'photo_api' });
    await vi.waitFor(() => expect(monitorCalls).toBe(1));
    await useAppStore.getState().refreshLive();
    expect(useAppStore.getState().monitors).toEqual([]);
    // The fresh landing removed the SELECTED monitor: selection repaired to
    // null right there (no display remains to take it).
    expect(useAppStore.getState().selectedMonitorId).toBeNull();
    releaseShowList([{ monitorId: 'M1', userPaused: false, activeSource: { kind: 'photo_api' }, activeWallpaperId: null, name: 'stale-showlist' }]);
    await applying;
    expect(useAppStore.getState().monitors).toEqual([]);
    // And the skipped stale showList must not resurrect the selection either.
    expect(useAppStore.getState().selectedMonitorId).toBeNull();
  });

  it('a queued settings://changed whose consumption re-read REJECTS after a newer write landed does not publish its fallback payload (stillCurrent rejection guard)', async () => {
    await useAppStore.getState().initAppListeners();
    useAppStore.setState({ settings: { fpsCap: 30, qualityPreset: 'low' } as never });
    let releaseWrite!: () => void;
    const writeGate = new Promise<void>((resolve) => { releaseWrite = resolve; });
    let rejectReread!: (error: Error) => void;
    const rereadGate = new Promise<unknown>((_resolve, reject) => { rejectReread = reject; });
    let reads = 0;
    invokeMock.mockImplementation(async (cmd: string) => {
      if (cmd === 'settings_update') { await writeGate; return null; }
      if (cmd === 'settings_get') {
        reads += 1;
        if (reads === 1) return { fpsCap: 42, qualityPreset: 'write-read' };
        if (reads === 2) return rereadGate; // queued-event consumption re-read, held then rejected
        return { fpsCap: 60, qualityPreset: 'newer-write' };
      }
      return null;
    });
    const write = useAppStore.getState().updateSettings({ fpsCap: 99 } as never);
    listeners.get('settings://changed')!({ payload: { fpsCap: 111, qualityPreset: 'event-payload' } });
    releaseWrite();
    await vi.waitFor(() => expect(reads).toBe(2));
    // Newer write lands entirely during the held consumption re-read.
    const newerWrite = useAppStore.getState().updateSettings({ fpsCap: 60 } as never);
    await newerWrite;
    expect(useAppStore.getState().settings).toMatchObject({ fpsCap: 60, qualityPreset: 'newer-write' });
    // The consumption re-read now REJECTS: the catch-branch fallback to the
    // queued payload must ALSO be stillCurrent-guarded — publishing the
    // payload here would overwrite the newer write's confirmed value.
    rejectReread(new Error('re-read down'));
    await write;
    expect(useAppStore.getState().settings).toMatchObject({ fpsCap: 60, qualityPreset: 'newer-write' });
  });

  // ---- Round-24 #92 legs ----
  it('rollback-resolve canonical: landed update + failing verify read + rollback read showing the CANONICAL (lowercase) scheme resolves, not rejects', async () => {
    useAppStore.setState({ settings: { fpsCap: 30, photoSchemeColor: '' } as never });
    let reads = 0;
    invokeMock.mockImplementation(async (cmd: string) => {
      if (cmd === 'settings_update') return null; // the write LANDS backend-side
      if (cmd === 'settings_get') {
        reads += 1;
        if (reads === 1) throw new Error('verify read transiently down');
        // Rollback re-read: backend stores the canonical lowercase form of
        // the uppercase patch '#38BDF8' the ColorPicker emits.
        return { fpsCap: 30, photoSchemeColor: '#38bdf8' };
      }
      return null;
    });
    // A verbatim intended-compare ('#38BDF8' !== '#38bdf8') would falsely
    // reject this landed write; the canonical compare must resolve it and
    // publish the backend (canonical) settings.
    await expect(useAppStore.getState().updateSettings({ photoSchemeColor: '#38BDF8' } as never)).resolves.toBeUndefined();
    expect(reads).toBe(2);
    expect(useAppStore.getState().settings).toMatchObject({ photoSchemeColor: '#38bdf8' });
  });

  it('rollback-resolve canonical SUPERSEDED-but-landed variant: a superseded write whose update landed still resolves via its canonical rollback read, without publishing over the newer optimistic value', async () => {
    useAppStore.setState({ settings: { fpsCap: 30, photoSchemeColor: '' } as never });
    let updates = 0;
    let reads = 0;
    let rejectFirstRead!: (error: Error) => void;
    const firstReadGate = new Promise<unknown>((_resolve, reject) => { rejectFirstRead = reject; });
    let releaseSecondRead!: (settings: unknown) => void;
    const secondReadGate = new Promise<unknown>((resolve) => { releaseSecondRead = resolve; });
    invokeMock.mockImplementation(async (cmd: string) => {
      if (cmd === 'settings_update') { updates += 1; return null; }
      if (cmd === 'settings_get') {
        reads += 1;
        if (reads === 1) return firstReadGate; // write1 verify read, held then rejected
        if (reads === 2) return secondReadGate; // write2 verify read, held
        // read3 = write1's rollback re-read: canonical intended of write1.
        return { fpsCap: 30, photoSchemeColor: '#38bdf8' };
      }
      return null;
    });
    const first = useAppStore.getState().updateSettings({ photoSchemeColor: '#38BDF8' } as never);
    const firstAssert = expect(first).resolves.toBeUndefined();
    await vi.waitFor(() => expect(reads).toBe(1));
    // A NEWER write starts while write1's verify read is in flight: write1
    // is superseded, but its settings_update already LANDED.
    const second = useAppStore.getState().updateSettings({ photoSchemeColor: '#112233' } as never);
    expect(useAppStore.getState().settings).toMatchObject({ photoSchemeColor: '#112233' });
    await vi.waitFor(() => expect(reads).toBe(2));
    expect(updates).toBe(2);
    // Write1's verify fails NOW (superseded): the updateLanded branch must
    // still run the canonical rollback re-read (read3) and RESOLVE write1 —
    // a seq-only gate would falsely reject the landed write — while its
    // publish stays gated behind the newer write's optimistic value.
    rejectFirstRead(new Error('verify read transiently down'));
    await firstAssert;
    expect(useAppStore.getState().settings).toMatchObject({ photoSchemeColor: '#112233' });
    // Write2's verify read lands: it publishes its own canonical value.
    releaseSecondRead({ fpsCap: 30, photoSchemeColor: '#112233' });
    await second;
    expect(useAppStore.getState().settings).toMatchObject({ photoSchemeColor: '#112233' });
    expect(reads).toBe(3);
  });

  it('round-36 #9a: rollback canonical f32 — transitionDurationSeconds wire value (1.2) and CLAMPED bounds (7.5→3, 0.1→0.3) with failing verify read are accepted as landed', async () => {
    const runLeg = async (patchSeconds: number, backendSeconds: number) => {
      invokeMock.mockClear();
      useAppStore.setState({ settings: { fpsCap: 30, transitionDurationSeconds: 2.5 } as never });
      let reads = 0;
      invokeMock.mockImplementation(async (cmd: string) => {
        if (cmd === 'settings_update') return null; // the write LANDS backend-side
        if (cmd === 'settings_get') {
          reads += 1;
          if (reads === 1) throw new Error('verify read transiently down');
          // Backend wire form: the shortest repr of the stored f32,
          // clamped to 0.3..=3.0. For 1.2 that is `1.2`, while the
          // canonical intended is Math.fround(1.2) widened to a double —
          // only the fround-both-sides compare accepts this as landed.
          return { fpsCap: 30, transitionDurationSeconds: backendSeconds };
        }
        return null;
      });
      await expect(useAppStore.getState().updateSettings({ transitionDurationSeconds: patchSeconds } as never)).resolves.toBeUndefined();
      expect(reads).toBe(2);
      expect(useAppStore.getState().settings?.transitionDurationSeconds).toBe(backendSeconds);
    };
    await runLeg(1.2, 1.2); // f32 shortest-repr wire vs widened canonical
    await runLeg(7.5, 3); // clamped to the 3.0 ceiling
    await runLeg(0.1, 0.3); // clamped to the fround(0.3) floor, wire 0.3
    // Round-43 #91 RTN window: f32::MAX and just-below-boundary values
    // round (Rust f64->f32 cast) to the FINITE f32::MAX and clamp to
    // 3.0 — the canonical intended must agree, or a landed write
    // falsely rolls back. At the boundary (f32::MAX + 2^103) and
    // beyond, the cast is non-finite and the backend stores 1.2.
    await runLeg(3.4028234663852886e38, 3); // exactly f32::MAX → clamp
    await runLeg(3.4028234663852886e38 + 2 ** 102, 3); // inside the window → clamp
    await runLeg(3.4028234663852886e38 + 2 ** 103, 1.2); // at boundary → fallback
    // Round-44 #91: negative RTN window — inside clamps to the 0.3
    // floor (wire 0.3); at/beyond -boundary the canonical intended is
    // the 1.2 fallback (wire 1.2). A sign-blind canonicalizer would
    // clamp -Infinity to the floor at/beyond and falsely reject.
    await runLeg(-3.4028234663852886e38, 0.3); // exactly -f32::MAX → clamp floor
    await runLeg(-(3.4028234663852886e38 + 2 ** 102), 0.3); // negative inside → clamp floor
    await runLeg(-(3.4028234663852886e38 + 2 ** 103), 1.2); // negative at boundary → fallback
    await runLeg(-2 * (3.4028234663852886e38 + 2 ** 103), 1.2); // negative beyond → fallback
  });

  it('round-36 #9b: rollback canonical CLAMPED/LEGACY fields — landed update + failing verify read showing canonical backend values for every field resolves (not rejects)', async () => {
    useAppStore.setState({
      settings: {
        fpsCap: 30, transitionType: 'blur_dissolve', batteryPolicy: 'pause_animations', qualityPreset: 'low',
        rotationIntervalSeconds: 3600, maxPhotoCacheBytes: 500 * 1024 * 1024, photoDownloadsPerDay: 48,
        defaultFitMode: 'stretch', multiMonitorMode: 'span', photoSchemeColor: '',
      } as never,
    });
    const canonical = {
      fpsCap: 60, // 999 invalid → 60
      transitionType: 'crossfade', // legacy 'smooth_crossfade' → 'crossfade'
      batteryPolicy: 'continue_playing', // legacy 'continue' → 'continue_playing'
      qualityPreset: 'high', // 'bogus' invalid → 'high'
      rotationIntervalSeconds: 300, // 10 clamped to the 5-minute floor
      maxPhotoCacheBytes: 100 * 1024 * 1024, // 1 clamped to the 100MB floor
      photoDownloadsPerDay: 50, // 999 clamped to 50
      defaultFitMode: 'fill', // 'bogus-fit' invalid → 'fill'
      multiMonitorMode: 'independent', // 'bogus-mode' invalid → 'independent'
      photoSchemeColor: '#38bdf8', // bare uppercase hex → lowercase '#rrggbb'
    };
    let reads = 0;
    invokeMock.mockImplementation(async (cmd: string) => {
      if (cmd === 'settings_update') return null; // the write LANDS backend-side
      if (cmd === 'settings_get') {
        reads += 1;
        if (reads === 1) throw new Error('verify read transiently down');
        return { ...canonical };
      }
      return null;
    });
    // Every field differs verbatim from its canonical backend form, so a
    // verbatim intended-compare would falsely reject this landed write on
    // the first mismatching field; the canonical compare must resolve it
    // and publish the backend (canonical) settings wholesale.
    await expect(useAppStore.getState().updateSettings({
      fpsCap: 999, transitionType: 'smooth_crossfade', batteryPolicy: 'continue', qualityPreset: 'bogus',
      rotationIntervalSeconds: 10, maxPhotoCacheBytes: 1, photoDownloadsPerDay: 999,
      defaultFitMode: 'bogus-fit', multiMonitorMode: 'bogus-mode', photoSchemeColor: '38BDF8',
    } as never)).resolves.toBeUndefined();
    expect(reads).toBe(2);
    expect(useAppStore.getState().settings).toMatchObject(canonical);
  });

  it('round-39 #3: stray (non-KNOWN) settings keys are filtered at all three canonical sites — rollback intended-check, both-reads-fail synthesis, and the earlier-landed-patches merge', async () => {
    // Leg 1 — rollback INTENDED-check: the patch carries a stray key the
    // backend merge ignores (its re-read can never carry it) plus a known
    // field whose canonical form differs verbatim. First verify read
    // fails transiently; the re-read resolves the landed write ONLY if
    // the intended-check skips the stray key (comparing it against the
    // re-read's absent key would false-reject forever).
    {
      useAppStore.setState({ settings: { fpsCap: 30, qualityPreset: 'low' } as never });
      let reads = 0;
      invokeMock.mockImplementation(async (cmd: string) => {
        if (cmd === 'settings_update') return null; // write LANDS
        if (cmd === 'settings_get') {
          reads += 1;
          if (reads === 1) throw new Error('verify read transiently down');
          return { fpsCap: 60, qualityPreset: 'low' }; // canonical fpsCap, NO stray key
        }
        return null;
      });
      await expect(useAppStore.getState().updateSettings({ fpsCap: 999, bogusStrayKey: 'stray-leg1' } as never)).resolves.toBeUndefined();
      expect(reads).toBe(2);
      expect(useAppStore.getState().settings).toMatchObject({ fpsCap: 60, qualityPreset: 'low' });
      expect(Object.hasOwn(useAppStore.getState().settings as unknown as Record<string, unknown>, 'bogusStrayKey')).toBe(false);
    }
    // Leg 2 — SYNTHESIS (both verification reads fail, update landed):
    // the synthesized settings are built from the confirmed base + the
    // patch's KNOWN keys only. A stray key synthesized into the published
    // (and noted-confirmed) settings would poison the rollback target.
    {
      useAppStore.setState({ settings: { fpsCap: 30, qualityPreset: 'low', transitionType: 'crossfade' } as never });
      invokeMock.mockImplementation(async (cmd: string) => {
        if (cmd === 'settings_update') return null; // write LANDS
        if (cmd === 'settings_get') throw new Error('all reads down');
        return null;
      });
      await expect(useAppStore.getState().updateSettings({ fpsCap: 120, qualityPreset: 'ultra', bogusStrayKey: 'stray-leg2' } as never)).resolves.toBeUndefined();
      const s = useAppStore.getState().settings as unknown as Record<string, unknown>;
      expect(useAppStore.getState().settings).toMatchObject({ fpsCap: 120, qualityPreset: 'ultra', transitionType: 'crossfade' });
      expect(Object.hasOwn(s, 'bogusStrayKey')).toBe(false);
    }
    // Leg 3 — EARLIER-PATCHES MERGE: write1 (known fpsCap + stray) lands
    // but its verify read is held; write2 (known quality + its own stray)
    // lands and BOTH its reads fail FAST, so it synthesizes FIRST over
    // the pre-write1 confirmed base — merging write1's tracked landed
    // patch through the earlier-patches filter. Neither write's stray
    // key may reach the published settings NOR the noted-confirmed
    // target (proven by the refused write3 rollback publish below).
    {
      useAppStore.setState({ settings: { fpsCap: 30, qualityPreset: 'low', transitionType: 'crossfade' } as never });
      let rejectFirstVerify!: (error: Error) => void;
      const firstVerifyGate = new Promise<unknown>((_resolve, reject) => { rejectFirstVerify = reject; });
      let updates = 0;
      let reads = 0;
      invokeMock.mockImplementation(async (cmd: string) => {
        if (cmd === 'settings_update') {
          updates += 1;
          if (updates === 3) throw new Error('third write refused');
          return null; // writes 1+2 LAND
        }
        if (cmd === 'settings_get') {
          reads += 1;
          if (reads === 1) return firstVerifyGate; // write1 verify, held
          throw new Error('read down');
        }
        return null;
      });
      const first = useAppStore.getState().updateSettings({ fpsCap: 120, bogusStrayFromEarlier: 'stray-leg3a' } as never);
      await vi.waitFor(() => expect(reads).toBe(1));
      const second = useAppStore.getState().updateSettings({ qualityPreset: 'high', bogusStrayFromLater: 'stray-leg3b' } as never);
      await second; // synthesizes first, merging write1's tracked patch
      expect(reads).toBe(3);
      let s = useAppStore.getState().settings as unknown as Record<string, unknown>;
      expect(useAppStore.getState().settings).toMatchObject({ fpsCap: 120, qualityPreset: 'high', transitionType: 'crossfade' });
      expect(Object.hasOwn(s, 'bogusStrayFromEarlier')).toBe(false);
      expect(Object.hasOwn(s, 'bogusStrayFromLater')).toBe(false);
      // Write1's held verify now fails (+ its rollback read): it
      // synthesizes gated without publishing over write2's merged value.
      rejectFirstVerify(new Error('write1 verify down'));
      await first;
      expect(reads).toBe(4);
      expect(useAppStore.getState().settings).toMatchObject({ fpsCap: 120, qualityPreset: 'high' });
      // Confirmed-target poison check: a later REFUSED write with a
      // failing rollback read publishes the CONFIRMED settings — both
      // chained known fields survive, neither stray key is present.
      await expect(useAppStore.getState().updateSettings({ fpsCap: 99 } as never)).rejects.toThrow('third write refused');
      expect(reads).toBe(5);
      s = useAppStore.getState().settings as unknown as Record<string, unknown>;
      expect(useAppStore.getState().settings).toMatchObject({ fpsCap: 120, qualityPreset: 'high', transitionType: 'crossfade' });
      expect(Object.hasOwn(s, 'bogusStrayFromEarlier')).toBe(false);
      expect(Object.hasOwn(s, 'bogusStrayFromLater')).toBe(false);
    }
  });

  it('round-37 #4: rollback canonical nextHotkey/pauseHotkey/renderGpu/photoCaptionByMonitor — landed update + failing verify read showing canonical backend values resolves (not rejects)', async () => {
    useAppStore.setState({
      settings: {
        fpsCap: 30,
        nextHotkey: 'CmdOrCtrl+Alt+Right',
        pauseHotkey: 'CmdOrCtrl+Alt+P',
        renderGpu: 'dedicated',
        photoCaptionByMonitor: { M1: { time: true, album: false, exif: false } },
      } as never,
    });
    // Canonical backend forms, each DIFFERING verbatim from the patch:
    // - hotkeys: Rust-trimmed (NBSP/tab/ideographic-space padding gone)
    // - renderGpu: invalid value → 'auto'
    // - photoCaptionByMonitor: whitespace-only + control-char + overlong
    //   (>256) keys dropped, missing parts default false, extra part keys
    //   dropped — only M1/M2 survive, canonicalized.
    const canonicalCaptions = {
      M1: { time: false, album: true, exif: true },
      M2: { time: true, album: false, exif: false },
    };
    const canonical = {
      fpsCap: 30,
      nextHotkey: 'CmdOrCtrl+Alt+N',
      pauseHotkey: 'CmdOrCtrl+Alt+U',
      renderGpu: 'auto',
      photoCaptionByMonitor: canonicalCaptions,
    };
    let reads = 0;
    invokeMock.mockImplementation(async (cmd: string) => {
      if (cmd === 'settings_update') return null; // the write LANDS backend-side
      if (cmd === 'settings_get') {
        reads += 1;
        if (reads === 1) throw new Error('verify read transiently down');
        return { ...canonical };
      }
      return null;
    });
    await expect(useAppStore.getState().updateSettings({
      nextHotkey: '\u00a0CmdOrCtrl+Alt+N\t',
      pauseHotkey: 'CmdOrCtrl+Alt+U\u3000',
      renderGpu: 'bogus-gpu-value',
      photoCaptionByMonitor: {
        M2: { time: true },
        '   ': { time: true, album: true, exif: true },
        'bad\u0001key': { time: true, album: true, exif: true },
        ['x'.repeat(257)]: { time: true, album: true, exif: true },
        M1: { time: false, album: true, exif: true, bogusPart: true },
      },
    } as never)).resolves.toBeUndefined();
    expect(reads).toBe(2);
    expect(useAppStore.getState().settings).toMatchObject({
      nextHotkey: 'CmdOrCtrl+Alt+N',
      pauseHotkey: 'CmdOrCtrl+Alt+U',
      renderGpu: 'auto',
    });
    expect(useAppStore.getState().settings?.photoCaptionByMonitor).toEqual(canonicalCaptions);
  });

  it('round-38 #2: rollback canonical photoCaptionByMonitor BRANCHES — null map → {}, JSON-dropped entries excluded from the 64-cap, seq-form parts (landed + failing verify accepted and published canonical)', async () => {
    const runLeg = async (patchCaptions: unknown, backendCaptions: unknown) => {
      invokeMock.mockClear();
      useAppStore.setState({
        settings: { fpsCap: 30, photoCaptionByMonitor: { M9: { time: true, album: false, exif: false } } } as never,
      });
      let reads = 0;
      invokeMock.mockImplementation(async (cmd: string) => {
        if (cmd === 'settings_update') return null; // the write LANDS backend-side
        if (cmd === 'settings_get') {
          reads += 1;
          if (reads === 1) throw new Error('verify read transiently down');
          return { fpsCap: 30, photoCaptionByMonitor: backendCaptions };
        }
        return null;
      });
      await expect(useAppStore.getState().updateSettings({ photoCaptionByMonitor: patchCaptions } as never)).resolves.toBeUndefined();
      expect(reads).toBe(2);
      // The published settings are the backend's canonical map wholesale.
      expect(useAppStore.getState().settings?.photoCaptionByMonitor).toEqual(backendCaptions);
    };
    // Leg A — null map: the backend stores `{}` for a null caption map.
    // Canonicalizing null verbatim would falsely reject the landed write
    // (and poison confirmedSettings with null); canonical null -> {} is
    // what the re-read's `{}` must match.
    await runLeg(null, {});
    // Leg B — seq-form parts: `[time, album, exif]` arrays (the backend
    // tuple spelling) map BY INDEX. Object-field mapping alone would read
    // every part false and falsely reject; the canonical object form is
    // what the re-read carries (missing third element -> false).
    await runLeg(
      { M1: [true, false, true], M2: [false, true] },
      {
        M1: { time: true, album: false, exif: true },
        M2: { time: false, album: true, exif: false },
      },
    );
    // Leg C — JSON-dropped entries never reach the backend map, so they
    // must NOT count toward the 64-entry cap. The dropped keys sort FIRST
    // ('00…' < 'M…'): counting them toward the cap would truncate the
    // surviving map to 61 valid entries and falsely reject a landed write
    // whose backend kept all 64.
    const valid64 = Object.fromEntries(
      Array.from({ length: 64 }, (_, i) => [`M${String(i).padStart(3, '0')}`, { time: true, album: false, exif: false }]),
    );
    await runLeg(
      {
        '00-dropped-undefined': undefined,
        '01-dropped-function': () => {},
        '02-dropped-symbol': Symbol('dropped'),
        ...valid64,
      },
      valid64,
    );
    expect(Object.keys(useAppStore.getState().settings!.photoCaptionByMonitor!).length).toBe(64);
    // Leg D — PART-level `toJSON`: the part reaches the backend as its
    // JSON form, so the canonical intended must be decided by the WIRE
    // values. Reading the part's own (false) fields pre-round-trip would
    // falsely reject this landed write.
    await runLeg(
      { M1: { time: false, album: false, exif: false, toJSON: () => ({ time: true, album: true, exif: false }) } },
      { M1: { time: true, album: true, exif: false } },
    );
    // Leg E — FIELD-level `toJSON`: each field value's `toJSON` is honored
    // with its property key on the wire (`time`/`exif` serialize to true,
    // `album` stays false). Pre-round-trip `=== true` reads would miss both.
    await runLeg(
      { M1: { time: { toJSON: () => true }, album: false, exif: { toJSON: () => true } } },
      { M1: { time: true, album: false, exif: true } },
    );
    // Leg F — BOXED primitives: `new Boolean(true)` serializes to `true`
    // on the wire (and unwraps to false for `new Boolean(false)`), while
    // pre-round-trip `=== true` reads the boxed `true` as false. Only the
    // JSON round-trip decides this correctly.
    await runLeg(
      { M1: { time: new Boolean(true), album: new Boolean(false), exif: false } },
      { M1: { time: true, album: false, exif: false } },
    );
    // Legs G/H — REFRAMED (round-40 #2): the old legs drove these
    // unserializable patches through a mock `settings_update` that
    // ACCEPTED them (landed-resolve) — a shape production can never
    // reach, because Tauri's invoke JSON-serializes the patch BEFORE
    // the backend sees it: a circular part (or a throwing `toJSON`)
    // fails serialization at the invoke boundary and NEVER lands.
    // The mock never serializes, so the landed-resolve shape was
    // unreachable-in-prod and only proved the canonicalizer's fallback
    // against a backend that could not exist. The prod-reachable shape
    // is simulated instead: the invoke REJECTS with a
    // serialization-shaped error, and the write must reject with that
    // error and publish NOTHING (no-landed: the pre-write confirmed
    // map stands, never the intended patch).
    // Round-41 #3: the pre-write confirmed seed and the rollback re-read
    // return deliberately DIFFER (distinct maps) so the publish assertion
    // below can tell WHICH source published: the distinct rollback map,
    // never the identical-valued seed (with identical maps a broken
    // rollback publish that merely kept the seed would still pass).
    const confirmedSeedCaptions = { M9: { time: true, album: false, exif: false } };
    const rollbackRereadCaptions = { M8: { time: false, album: true, exif: true } };
    const runSerializeRejectLeg = async (patchCaptions: unknown, expectedMessage: RegExp) => {
      invokeMock.mockClear();
      useAppStore.setState({
        settings: { fpsCap: 30, photoCaptionByMonitor: confirmedSeedCaptions } as never,
      });
      let updateAttempts = 0;
      let settingsGetAttempts = 0;
      invokeMock.mockImplementation(async (cmd: string, args?: unknown) => {
        if (cmd === 'settings_update') {
          updateAttempts += 1;
          // Round-41 #2: the mock must ACTUALLY serialize the invoke args
          // (as Tauri's invoke boundary does) and throw only on a real
          // serialization failure (circular structure / throwing toJSON),
          // instead of unconditionally throwing — an unconditional throw
          // would also reject a serializable patch and could not
          // distinguish a leg whose patch became serializable.
          try {
            JSON.stringify(args);
          } catch (serializeError) {
            throw new Error(`Failed to serialize settings patch for invoke: ${(serializeError as Error).message}`);
          }
          // Serializable args would land in prod; returning here lets the
          // leg's rejects-assertion fail loudly if a patch stops being
          // unserializable, rather than hiding it behind a blanket throw.
          return null;
        }
        if (cmd === 'settings_get') {
          settingsGetAttempts += 1;
          return { fpsCap: 30, photoCaptionByMonitor: rollbackRereadCaptions };
        }
        return null;
      });
      await expect(useAppStore.getState().updateSettings({ photoCaptionByMonitor: patchCaptions } as never))
        .rejects.toThrow(expectedMessage);
      expect(updateAttempts).toBe(1);
      // The rollback re-read ran (its distinct map is the publish source)…
      expect(settingsGetAttempts).toBeGreaterThanOrEqual(1);
      // No-landed: the published map is the rollback re-read's DISTINCT
      // map — not the pre-write confirmed seed, and never the intended
      // M1 patch (which never landed or published).
      expect(useAppStore.getState().settings?.photoCaptionByMonitor).toEqual(rollbackRereadCaptions);
      expect(useAppStore.getState().settings?.photoCaptionByMonitor).not.toEqual(confirmedSeedCaptions);
    };
    // Leg G — circular part: unserializable before the backend; the
    // invoke rejects at the boundary and the write rejects no-landed.
    const circularPart: Record<string, unknown> = { time: true, album: true, exif: false };
    circularPart.self = circularPart;
    await runSerializeRejectLeg({ M1: circularPart }, /serialize settings patch/);
    // Leg H — throwing `toJSON` on an EXTRA field: stringify throws at
    // the invoke boundary in prod, so the write rejects no-landed
    // instead of resolving against a backend map that never received it.
    await runSerializeRejectLeg(
      { M1: { time: true, album: false, exif: true, bogus: { toJSON: () => { throw new Error('toJSON boom'); } } } },
      /serialize settings patch/,
    );
  });

  it('migration invalid-slug skip + "Invalid album" wording: flag written, legacy keys removed, no retry next launch', async () => {
    // One locally-unparseable slug (pre-check skip: parseCanonicalAlbumSlug
    // null, the backend invoke must never fire for it) and one parseable
    // slug the backend rejects with the permanent "Invalid album ..."
    // wording (defense-in-depth). Neither may set `failed`.
    localStorage.setItem('truongpaper.savedAlbums', JSON.stringify([
      { albumSlug: 'Bad Slug!', displayName: 'Bad', albumUrl: '', isEnabled: true, addedAt: 1 },
      { albumSlug: 'valid-looking-slug', displayName: 'Valid Looking', albumUrl: '', isEnabled: true, addedAt: 2 },
    ]));
    localStorage.setItem('truongpaper.presets', JSON.stringify([{ presetId: 'legacy-p1' }]));
    responses.photo_list_albums = [];
    invokeMock.mockImplementation(async (cmd: string, args?: { urlOrSlug?: string }) => {
      if (cmd === 'photo_add_album') {
        if (args?.urlOrSlug === 'valid-looking-slug') throw new Error('Invalid album URL or slug');
        return responses.photo_add_album;
      }
      return responses[cmd] ?? null;
    });
    try {
      await useAppStore.getState().refreshAll();
      await vi.waitFor(() => expect(localStorage.getItem('truongpaper.backendListsMigrated')).not.toBeNull());
      // The unparseable slug never reached the backend; the parseable one
      // was attempted exactly once and its permanent rejection did not
      // block the flag.
      expect(calls().filter(([cmd]) => cmd === 'photo_add_album')).toEqual([
        ['photo_add_album', { urlOrSlug: 'valid-looking-slug', displayName: 'Valid Looking' }],
      ]);
      expect(localStorage.getItem('truongpaper.savedAlbums')).toBeNull();
      expect(localStorage.getItem('truongpaper.presets')).toBeNull();
      // Next launch: flag written + keys gone -> no retry of either slug.
      invokeMock.mockClear();
      await useAppStore.getState().refreshAll();
      expect(calls().some(([cmd]) => cmd === 'photo_add_album')).toBe(false);
      // Flag-gate isolation (the leg above cannot distinguish the two):
      // re-seed BOTH legacy keys WITH the migrated flag still set. If the
      // backendListsMigrated gate were deleted, the re-seeded albums would
      // be imported (and the invalid-slug mock would fire) — only the flag
      // may suppress the retry here, since the keys are present again.
      expect(localStorage.getItem('truongpaper.backendListsMigrated')).not.toBeNull();
      localStorage.setItem('truongpaper.savedAlbums', JSON.stringify([
        { albumSlug: 'Bad Slug!', displayName: 'Bad', albumUrl: '', isEnabled: true, addedAt: 1 },
        { albumSlug: 'valid-looking-slug', displayName: 'Valid Looking', albumUrl: '', isEnabled: true, addedAt: 2 },
      ]));
      localStorage.setItem('truongpaper.presets', JSON.stringify([{ presetId: 'legacy-p1' }]));
      invokeMock.mockClear();
      await useAppStore.getState().refreshAll();
      expect(calls().some(([cmd]) => cmd === 'photo_add_album')).toBe(false);
    } finally {
      delete responses.photo_list_albums;
    }
  });

  it('park-time existence gate: monitor gone during the fingerprint await QUEUES (not occupies); replug + occupant settle promotes it', async () => {
    const appA = 'workshop:trust-park-gate-92k-a';
    const appB = 'workshop:trust-park-gate-92k-b';
    const appC = 'workshop:trust-park-gate-92k-c';
    const monA = 'MP1-92k';
    const monB = 'MP2-92k';
    const monC = 'MP3-92k';
    useAppStore.setState({
      monitors: [
        { monitorId: monA, userPaused: false, activeSource: { kind: 'photo_api' } } as never,
        { monitorId: monB, userPaused: false, activeSource: { kind: 'photo_api' } } as never,
      ],
      wallpapers: [
        { wallpaperId: appA, title: 'Park Gate App A', type: 'application', userProperties: {}, adjustments: {} } as never,
        { wallpaperId: appB, title: 'Park Gate App B', type: 'application', userProperties: {}, adjustments: {} } as never,
      ],
    });
    const trusted = new Set<string>();
    let releaseFpB!: () => void;
    const fpBGate = new Promise<void>((resolve) => { releaseFpB = resolve; });
    let fpBStarted = false;
    let releaseFpC!: () => void;
    const fpCGate = new Promise<void>((resolve) => { releaseFpC = resolve; });
    let fpCStarted = false;
    invokeMock.mockImplementation(async (cmd: string, args?: never) => {
      const a = (args ?? {}) as { wallpaperId?: string };
      if (cmd === 'application_is_trusted') return trusted.has(a.wallpaperId ?? '');
      if (cmd === 'application_fingerprint') {
        if (a.wallpaperId === appB) { fpBStarted = true; await fpBGate; return 'fp-park-gate-b-92k'; }
        if (a.wallpaperId === appC) { fpCStarted = true; await fpCGate; return 'fp-park-gate-c-92k'; }
        return 'fp-park-gate-a-92k';
      }
      if (cmd === 'application_set_trusted') { trusted.add(a.wallpaperId ?? ''); return null; }
      if (cmd === 'monitors_list') return [
        { monitorId: monA, userPaused: false, activeSource: { kind: 'workshop', wallpaperId: appA }, activeWallpaperId: appA },
        { monitorId: monB, userPaused: false, activeSource: { kind: 'workshop', wallpaperId: appB }, activeWallpaperId: appB },
      ];
      return responses[cmd] ?? null;
    });
    // A occupies the prompt slot on monA.
    await expect(useAppStore.getState().applyMonitorSource(monA, { kind: 'workshop', wallpaperId: appA }))
      .rejects.toMatchObject({ name: 'CancelledError' });
    expect(useAppStore.getState().pendingUntrustedApplication).toMatchObject({ wallpaperId: appA, monitorId: monA });
    // B's apply starts and hangs in the fingerprint await.
    const bApply = useAppStore.getState().applyMonitorSource(monB, { kind: 'workshop', wallpaperId: appB });
    const bAssert = expect(bApply).rejects.toMatchObject({ name: 'CancelledError' });
    await vi.waitFor(() => expect(fpBStarted).toBe(true));
    // monB is unplugged DURING the await, then the fingerprint lands: the
    // park-time existence gate must QUEUE B behind A instead of letting it
    // occupy the slot for a gone display.
    useAppStore.setState({ monitors: [{ monitorId: monA, userPaused: false, activeSource: { kind: 'photo_api' } } as never] });
    releaseFpB();
    await bAssert;
    expect(useAppStore.getState().pendingUntrustedApplication).toMatchObject({ wallpaperId: appA, monitorId: monA });
    // Replug monB, then settle occupant A: promotion must surface the
    // QUEUED B (proof it was queued, not discarded at park time).
    useAppStore.setState({
      monitors: [
        { monitorId: monA, userPaused: false, activeSource: { kind: 'photo_api' } } as never,
        { monitorId: monB, userPaused: false, activeSource: { kind: 'photo_api' } } as never,
      ],
    });
    await useAppStore.getState().confirmApplicationTrust(appA);
    expect(useAppStore.getState().pendingUntrustedApplication).toMatchObject({
      wallpaperId: appB, monitorId: monB, fingerprint: 'fp-park-gate-b-92k',
    });
    // EMPTY-SLOT twin (round-25): the legs above cannot catch a deleted
    // park-time existence gate — B queued behind A via the different-monitor
    // path regardless of the gate. Settle B so the slot is EMPTY, then park C
    // on a monitor unplugged during its fingerprint await: with no occupant
    // to queue behind, a missing gate would let C OCCUPY the slot for a gone
    // display (a stranded dead prompt). The gate must queue-and-drop it:
    // slot stays empty, no prompt.
    await useAppStore.getState().confirmApplicationTrust(appB);
    expect(useAppStore.getState().pendingUntrustedApplication).toBeNull();
    useAppStore.setState({
      monitors: [
        { monitorId: monA, userPaused: false, activeSource: { kind: 'photo_api' } } as never,
        { monitorId: monB, userPaused: false, activeSource: { kind: 'photo_api' } } as never,
        { monitorId: monC, userPaused: false, activeSource: { kind: 'photo_api' } } as never,
      ],
      wallpapers: [
        { wallpaperId: appA, title: 'Park Gate App A', type: 'application', userProperties: {}, adjustments: {} } as never,
        { wallpaperId: appB, title: 'Park Gate App B', type: 'application', userProperties: {}, adjustments: {} } as never,
        { wallpaperId: appC, title: 'Park Gate App C', type: 'application', userProperties: {}, adjustments: {} } as never,
      ],
    });
    expect(useAppStore.getState().pendingUntrustedApplication).toBeNull();
    const cApply = useAppStore.getState().applyMonitorSource(monC, { kind: 'workshop', wallpaperId: appC });
    const cAssert = expect(cApply).rejects.toMatchObject({ name: 'CancelledError' });
    await vi.waitFor(() => expect(fpCStarted).toBe(true));
    // monC unplugged DURING the fingerprint await, into an EMPTY slot.
    useAppStore.setState({
      monitors: [
        { monitorId: monA, userPaused: false, activeSource: { kind: 'photo_api' } } as never,
        { monitorId: monB, userPaused: false, activeSource: { kind: 'photo_api' } } as never,
      ],
    });
    releaseFpC();
    await cAssert;
    expect(useAppStore.getState().pendingUntrustedApplication).toBeNull();
  });

  it('importLocalWallpaper pending-write merge: re-importing a PRESENT wallpaper preserves a debounced edit in flight', async () => {
    const id = 'local:reimport-pending-92k';
    const importedAdjustments = { volume: 0.5, muted: false, audioSensitivity: 1, playbackSpeed: 1, fitMode: 'fill', zoom: 1, offsetX: 0, offsetY: 0, brightness: 0, contrast: 1, saturation: 1, hueShift: 0 };
    useAppStore.setState({
      wallpapers: [{ wallpaperId: id, title: 'clip', userProperties: { rain_speed: 0.1, other: 'keep' }, adjustments: { volume: 1 } } as never],
    });
    let releaseImport!: (item: unknown) => void;
    const importGate = new Promise<unknown>((resolve) => { releaseImport = resolve; });
    invokeMock.mockImplementation(async (cmd: string) => {
      if (cmd === 'library_import_local') return importGate;
      return responses[cmd] ?? null;
    });
    const importing = useAppStore.getState().importLocalWallpaper('/walls/clip.mp4');
    await vi.waitFor(() => expect(invokeMock.mock.calls.some(([cmd]) => cmd === 'library_import_local')).toBe(true));
    // A debounced property + adjustments edit lands locally while the
    // re-import flight is pending (its optimistic values are not yet sent).
    const localAdjustments = { ...importedAdjustments, volume: 0.11, brightness: 0.9, contrast: 2.5, saturation: 2.2 };
    const propWrite = useAppStore.getState().updateWallpaperProperty(id, 'rain_speed', 9.9);
    const adjWrite = useAppStore.getState().updateWallpaperAdjustments(id, localAdjustments as never);
    // The re-import snapshot carries stale values for BOTH touched fields:
    // properties merge PER KEY (rain_speed stays local, `other` takes the
    // snapshot's), while adjustments merge WHOLE-OBJECT — the local object
    // wins wholesale, including contrast (2.5 local vs 1 imported), which a
    // field-wise-from-imported merge would overwrite (round-31 #2).
    // Round-32: saturation (2.2 local vs 1 imported) is a second
    // untouched-field differentiator (it was spread-identical before).
    releaseImport({ wallpaperId: id, title: 'clip', userProperties: { rain_speed: 2.5, other: 'imported-other' }, adjustments: importedAdjustments });
    await importing;
    const wallpaper = useAppStore.getState().wallpapers.find((w) => w.wallpaperId === id)!;
    expect(wallpaper.userProperties).toEqual({ rain_speed: 9.9, other: 'imported-other' });
    expect(wallpaper.adjustments).toEqual(localAdjustments);
    // Let the debounced writes fire and settle so nothing leaks onward.
    await Promise.all([propWrite, adjWrite]);
  });

  it('importLocalWallpaper pending-write merge: an edit that SETTLED during the re-import flight is not clobbered by the imported snapshot (not merely still-pending)', async () => {
    // Settled twin of the pending-debounce import leg above (cf. the
    // applyPreset settled twins): releasing the import while the writes
    // are still debounced-pending passes via the LIVE-pending read even
    // if the flight-start capture is broken. Here both writes fully land
    // backend-side BEFORE the import snapshot is released, so nothing is
    // pending at merge time — preservation must key off the schedule
    // generation captured at flight start, not liveness.
    const id = 'local:reimport-settled-92k';
    const importedAdjustments = { volume: 0.5, muted: false, audioSensitivity: 1, playbackSpeed: 1, fitMode: 'fill', zoom: 1, offsetX: 0, offsetY: 0, brightness: 0, contrast: 1, saturation: 1, hueShift: 0 };
    useAppStore.setState({
      wallpapers: [{ wallpaperId: id, title: 'clip', userProperties: { rain_speed: 0.1, other: 'keep' }, adjustments: { volume: 1 } } as never],
    });
    let releaseImport!: (item: unknown) => void;
    const importGate = new Promise<unknown>((resolve) => { releaseImport = resolve; });
    invokeMock.mockImplementation(async (cmd: string) => {
      if (cmd === 'library_import_local') return importGate;
      return responses[cmd] ?? null;
    });
    const importing = useAppStore.getState().importLocalWallpaper('/walls/clip.mp4');
    await vi.waitFor(() => expect(invokeMock.mock.calls.some(([cmd]) => cmd === 'library_import_local')).toBe(true));
    // Both post-flight-start writes SETTLE (backend invokes land, nothing
    // debounced-pending remains) while the import is still gated.
    const localAdjustments = { ...importedAdjustments, volume: 0.11, brightness: 0.9, contrast: 2.5, saturation: 2.2 };
    await useAppStore.getState().updateWallpaperProperty(id, 'rain_speed', 9.9);
    await useAppStore.getState().updateWallpaperAdjustments(id, localAdjustments as never);
    expect(invokeMock.mock.calls.some(([cmd]) => cmd === 'monitor_update_property')).toBe(true);
    expect(invokeMock.mock.calls.some(([cmd]) => cmd === 'monitor_update_adjustments')).toBe(true);
    // The stale imported snapshot must not clobber the settled edits: the
    // property merges per-key, but the adjustments object wins WHOLESALE
    // from the settled write — contrast included (2.5 local vs 1 imported,
    // round-31 #2 twin).
    releaseImport({ wallpaperId: id, title: 'clip', userProperties: { rain_speed: 2.5, other: 'imported-other' }, adjustments: importedAdjustments });
    await importing;
    const wallpaper = useAppStore.getState().wallpapers.find((w) => w.wallpaperId === id)!;
    expect(wallpaper.userProperties).toEqual({ rain_speed: 9.9, other: 'imported-other' });
    expect(wallpaper.adjustments).toEqual(localAdjustments);
  });

  it('round-34: importLocalWallpaper delete mid-flight — CancelledError, no upsert, no selection', async () => {
    const id = 'local:import-delete-midflight-34e';
    useAppStore.setState({
      wallpapers: [
        { wallpaperId: id, title: 'clip', userProperties: { rain_speed: 0.1 }, adjustments: { volume: 1 } } as never,
        { wallpaperId: 'workshop:1', userProperties: {}, adjustments: {} } as never,
      ],
      selectedWallpaperId: id,
    });
    let releaseImport!: (item: unknown) => void;
    const importGate = new Promise<unknown>((resolve) => { releaseImport = resolve; });
    invokeMock.mockImplementation(async (cmd: string) => {
      if (cmd === 'library_import_local') return importGate;
      return responses[cmd] ?? null;
    });
    const importing = useAppStore.getState().importLocalWallpaper('/walls/clip.mp4');
    const importingAssert = expect(importing).rejects.toMatchObject({ name: 'CancelledError' });
    await vi.waitFor(() => expect(invokeMock.mock.calls.some(([cmd]) => cmd === 'library_import_local')).toBe(true));
    // The very row being imported is deleted while the invoke flies.
    await useAppStore.getState().deleteWallpaper(id);
    expect(useAppStore.getState().wallpapers.map((w) => w.wallpaperId)).toEqual(['workshop:1']);
    releaseImport({ wallpaperId: id, title: 'clip', userProperties: { rain_speed: 2.5 }, adjustments: { volume: 0.5 } });
    await importingAssert;
    // Tombstone-suppressed is not a success: no upsert, no selection claim.
    expect(useAppStore.getState().wallpapers.map((w) => w.wallpaperId)).not.toContain(id);
    expect(useAppStore.getState().selectedWallpaperId).not.toBe(id);
    expect(useAppStore.getState().selectedWallpaperId).toBeNull();
  });

  it('compareSavedAlbums BINARY tie-break: equal addedAt orders slugs by code unit, not locale collation', () => {
    const album = (albumSlug: string, addedAt: number): Parameters<typeof compareSavedAlbums>[0] =>
      ({ albumSlug, addedAt, displayName: albumSlug, albumUrl: '', isEnabled: true } as never);
    // Code-unit (SQLite BINARY) order: 'B'(66) < 'Z'(90) < 'a'(97) < 'b'(98)
    // < 'Ä'(196). localeCompare would interleave cases/accents differently
    // (apple/Banana/banana/Zebra/...), reordering on every refresh.
    const shuffled = [album('banana', 5), album('Ära', 5), album('apple', 5), album('Zebra', 5), album('Banana', 5)];
    expect([...shuffled].sort(compareSavedAlbums).map((a) => a.albumSlug)).toEqual(['Banana', 'Zebra', 'apple', 'banana', 'Ära']);
    // addedAt is still the primary key: an older 'zzz' beats a newer 'AAA'.
    expect(compareSavedAlbums(album('zzz', 1), album('AAA', 2))).toBeLessThan(0);
    expect(compareSavedAlbums(album('AAA', 2), album('zzz', 1))).toBeGreaterThan(0);
    expect(compareSavedAlbums(album('same', 5), album('same', 5))).toBe(0);
    // Round-30 #1: astral vs BMP-at-U+E000 pair pinning UTF-8 BINARY
    // order. UTF-8: '😀' (U+1F600) encodes F0 9F 98 80, '\uE000' encodes
    // EE 80 80 — byte order puts the emoji AFTER U+E000. Plain JS `<`
    // compares UTF-16 code units instead (lead surrogate U+D83D < U+E000)
    // and would flip this pair; only the byte compare passes.
    const emoji = '\u{1F600}';
    expect(emoji < '\uE000').toBe(true); // the plain-`<` order really is opposite
    expect(compareSavedAlbums(album(emoji, 5), album('\uE000', 5))).toBeGreaterThan(0);
    expect(compareSavedAlbums(album('\uE000', 5), album(emoji, 5))).toBeLessThan(0);
    expect([album(emoji, 5), album('\uE000', 5)].sort(compareSavedAlbums).map((a) => a.albumSlug))
      .toEqual(['\uE000', emoji]);
  });
});

it('round-39 #27 (slice96): settings.rs caption-refresh STRUCTURAL pin — gate at line start, next statement is the refresh, refresh NOT inside a settings-lock block (brace-depth aware; comments/strings stripped)', () => {
  // The Rust-side bare-text pin is escapable: the gate text in a comment,
  // an `else` arm, or a refresh moved inside the settings-lock closure
  // all satisfy a substring search. This pin reads the production source
  // (relative to THIS test file, never cwd), blanks comments/strings
  // (offsets/newlines preserved), and asserts the actual structure:
  //  1. exactly one refresh call in production code;
  //  2. exactly one gate line whose TRIMMED text EQUALS
  //     `if overlay_applied && !updater_shutdown() {` exactly (round-40
  //     #3: not `} else if`, not a comment, not a `|| true`-appended or
  //     inverted widening — comments are blanked before this check);
  //  3. the next non-empty statement line after the gate IS the refresh
  //     call (comments between gate and call don't count as statements);
  //  4. brace-depth: the innermost block enclosing the refresh call is
  //     the gate's own block (its `{` sits on the gate line and its
  //     header carries the latch recheck) — never a `.lock()` header,
  //     so an in-lock move fails here; and NO ancestor block of the
  //     refresh carries a `.lock()` header either (round-40 #1: every
  //     enclosing block is checked, not just the innermost); and the
  //     refresh sits AFTER the lock closure that publishes
  //     `*guard = after.clone()`.
  // jsdom makes import.meta.url an http URL (unusable for fs): the
  // vite-node filesystem dirname is the reliable anchor (uiFeatures pin).
  const testDir = (import.meta as unknown as { dirname?: string }).dirname
    ?? dirname(fileURLToPath(import.meta.url));
  const src = readFileSync(join(testDir, '../src-tauri/src/commands/settings.rs'), 'utf8');
  const prod = src.split('#[cfg(test)]')[0];
  // Blank line/block comments, string literals, and char literals,
  // preserving offsets and newlines so line/brace math stays aligned.
  const chars = prod.split('');
  const blank = (from: number, to: number) => {
    for (let i = from; i < to && i < chars.length; i += 1) {
      if (chars[i] !== '\n') chars[i] = ' ';
    }
  };
  let i = 0;
  while (i < chars.length) {
    const ch = chars[i];
    const next = chars[i + 1] ?? '';
    if (ch === '/' && next === '/') {
      let j = i;
      while (j < chars.length && chars[j] !== '\n') j += 1;
      blank(i, j);
      i = j;
    } else if (ch === '/' && next === '*') {
      let j = i + 2;
      while (j < chars.length && !(chars[j] === '*' && chars[j + 1] === '/')) j += 1;
      j = Math.min(j + 2, chars.length);
      blank(i, j);
      i = j;
    } else if (ch === '"') {
      let j = i + 1;
      while (j < chars.length && chars[j] !== '"') {
        if (chars[j] === '\\') j += 1;
        j += 1;
      }
      j = Math.min(j + 1, chars.length);
      blank(i, j);
      i = j;
    } else if (ch === "'") {
      // Char literal ('x' / '\n' / '{') vs lifetime ('a): only a closed
      // char literal on this segment is blanked; a lifetime is code.
      const m = /^'(\\.|[^'\\\n])'/.exec(prod.slice(i, i + 8));
      if (m) {
        blank(i, i + m[0].length);
        i += m[0].length;
      } else {
        i += 1;
      }
    } else {
      i += 1;
    }
  }
  const stripped = chars.join('');
  const lines = stripped.split('\n');
  const lineStartOffsets: number[] = [];
  {
    let off = 0;
    for (const line of lines) {
      lineStartOffsets.push(off);
      off += line.length + 1;
    }
  }
  // (1) Exactly one refresh call in production (stripped) code.
  const refreshRe = /crate::commands::photo::refresh_photo_captions\(&app\);/g;
  const refreshHits = [...stripped.matchAll(refreshRe)];
  expect(refreshHits).toHaveLength(1);
  const refreshOffset = refreshHits[0].index;
  // (2) Exactly one gate line whose TRIMMED TEXT EQUALS the gate exactly
  // (round-40 #3: exact equality, not startsWith — a `|| true` / trailing-
  // condition append would satisfy startsWith and invert the latch gate
  // while passing; exact trimmed equality pins
  // `if overlay_applied && !updater_shutdown() {` verbatim, so the gate
  // cannot be inverted or widened). NOTE: the Rust-side twin pin
  // (settings.rs `caption_refresh_rechecks_updater_shutdown...`, ~:511)
  // still uses a substring `find` — strengthening THAT one is the backend
  // owner's fix; this JS pin is the exact-match twin.
  const gateLineIdxs = lines
    .map((line, idx) => ({ line: line.trim(), idx }))
    .filter(({ line }) => line === 'if overlay_applied && !updater_shutdown() {')
    .map(({ idx }) => idx);
  expect(gateLineIdxs).toHaveLength(1);
  const gateLineIdx = gateLineIdxs[0];
  expect(refreshOffset).toBeGreaterThan(lineStartOffsets[gateLineIdx]);
  // (3) The next non-empty statement line after the gate IS the refresh
  // (exact trimmed equality, same no-append rule as the gate line).
  let nextStmtIdx = gateLineIdx + 1;
  while (nextStmtIdx < lines.length && lines[nextStmtIdx].trim() === '') nextStmtIdx += 1;
  expect(lines[nextStmtIdx].trim()).toBe('crate::commands::photo::refresh_photo_captions(&app);');
  // (4) Brace-depth: innermost enclosing block of the refresh is the gate block.
  const pairs: Array<{ open: number; close: number }> = [];
  {
    const stack: number[] = [];
    for (let k = 0; k < stripped.length; k += 1) {
      if (stripped[k] === '{') stack.push(k);
      else if (stripped[k] === '}') {
        const open = stack.pop();
        if (open !== undefined) pairs.push({ open, close: k });
      }
    }
    expect(stack).toEqual([]); // production source is brace-balanced
  }
  const enclosing = pairs
    .filter(({ open, close }) => open < refreshOffset && refreshOffset < close)
    .sort((a, b) => (a.close - a.open) - (b.close - b.open));
  expect(enclosing.length).toBeGreaterThan(0);
  const innermost = enclosing[0];
  // Its `{` sits on the gate line itself.
  const gateLineEnd = lineStartOffsets[gateLineIdx] + lines[gateLineIdx].length;
  expect(innermost.open).toBeGreaterThanOrEqual(lineStartOffsets[gateLineIdx]);
  expect(innermost.open).toBeLessThanOrEqual(gateLineEnd);
  // Its header (statement text since the last `;`/`{`/`}` before the
  // `{`) is the latch-gated `if` — and crucially NOT a settings-lock
  // acquisition: an in-lock move would put the refresh inside a
  // `.lock()`-headed block and fail here.
  const headerStart = Math.max(
    stripped.lastIndexOf(';', innermost.open - 1),
    stripped.lastIndexOf('{', innermost.open - 1),
    stripped.lastIndexOf('}', innermost.open - 1),
  ) + 1;
  const header = stripped.slice(headerStart, innermost.open).trim();
  // Exact header equality (round-40 #3): the gate condition verbatim —
  // `overlay_applied && !updater_shutdown()`, never inverted
  // (`!overlay_applied || updater_shutdown()`), widened, or appended to.
  expect(header).toBe('if overlay_applied && !updater_shutdown()');
  expect(header).not.toContain('settings.lock()');
  expect(header).not.toContain('.lock()');
  // Round-40 #1: EVERY enclosing block (not just the innermost) is
  // lock-free — the refresh must not sit inside ANY `.lock()` closure
  // anywhere up the ancestor chain. Track the header of every block
  // enclosing the refresh (fn body, gate block, …) and fail if any
  // ancestor header carries a lock acquisition: moving the refresh
  // inside the settings-lock closure (or wrapping the gate block in a
  // locked scope) previously escaped the innermost-only check whenever
  // an inner non-lock block intervened. Exactly one ancestor is the
  // gate itself (the innermost, pinned above).
  const ancestorHeaders = enclosing.map(({ open }) => {
    const start = Math.max(
      stripped.lastIndexOf(';', open - 1),
      stripped.lastIndexOf('{', open - 1),
      stripped.lastIndexOf('}', open - 1),
    ) + 1;
    return stripped.slice(start, open).trim();
  });
  for (const ancestorHeader of ancestorHeaders) {
    expect(ancestorHeader).not.toContain('.lock()');
    expect(ancestorHeader).not.toContain('settings.lock');
  }
  expect(ancestorHeaders.filter((h) => h === 'if overlay_applied && !updater_shutdown()')).toHaveLength(1);
  // Round-41 #1: headers alone are escapable — a lock acquired by a
  // STATEMENT inside an enclosing block (e.g. `let _g =
  // state.settings.lock();` as a direct statement of the fn body or of
  // the gate block, before the refresh) holds the lock across the
  // refresh while no ancestor HEADER carries `.lock()`. Track, for
  // EVERY enclosing block, its DIRECT statements before the refresh:
  // blank out every nested `{...}` block inside the enclosing span
  // (closed siblings such as the lock-publish closure, and the child
  // block on the path to the refresh), leaving only text at this
  // block's own depth. A `settings.lock()` (or any `.lock()`)
  // acquisition in that direct text is a lock held at the refresh and
  // fails. The legitimate earlier lock closure does NOT trip this: it
  // is a nested block, blanked here, and it releases before the gate.
  for (const block of enclosing) {
    const direct = stripped.slice(block.open + 1, refreshOffset).split('');
    for (const nested of pairs) {
      if (nested.open <= block.open || nested.close >= block.close) continue;
      const from = Math.max(nested.open - (block.open + 1), 0);
      const to = Math.min(nested.close - (block.open + 1) + 1, direct.length);
      for (let k = from; k < to; k += 1) {
        if (direct[k] !== '\n') direct[k] = ' ';
      }
      // The child block enclosing the refresh extends past refreshOffset:
      // blanking up to its close (clamped above) already covered the
      // segment end; its interior statements are checked at ITS level.
    }
    const directText = direct.join('');
    expect(directText).not.toContain('settings.lock');
    expect(directText).not.toContain('.lock()');
  }
  // And the refresh is AFTER the settings-lock closure that publishes
  // the new settings (the lock release the recheck exists for).
  const lockPublish = stripped.indexOf('*guard = after.clone();');
  expect(lockPublish).toBeGreaterThan(-1);
  expect(refreshOffset).toBeGreaterThan(lockPublish);
});

describe('round-42 store legs (slice 91)', () => {
  it('toggleAlbum flips the CANONICAL row for an UPPERCASE /ALBUM/ marker URL spelling', async () => {
    const cape = { albumSlug: 'cape-horn-11-7', displayName: 'Cape Horn', albumUrl: '', isEnabled: true, addedAt: 1 };
    const bald = { albumSlug: 'bald-mountain-11-1', displayName: 'Bald Mountain', albumUrl: '', isEnabled: true, addedAt: 2 };
    useAppStore.setState({ savedAlbums: [cape, bald] as never, photoStatus: status as never });
    const urlSpelling = 'https://iantruongphotography.com/ALBUM/Cape-Horn-11-7/';
    await useAppStore.getState().toggleAlbum(urlSpelling, false);
    // The invoke carries the caller's spelling verbatim (the backend
    // canonicalizes), but the LOCAL flip must match by canonical slug —
    // the uppercase marker must name the same slug as /album/.
    expect(calls()[0]).toEqual(['photo_toggle_album', { albumSlug: urlSpelling, enabled: false }]);
    const albums = useAppStore.getState().savedAlbums;
    expect(albums.find((a) => a.albumSlug === 'cape-horn-11-7')?.isEnabled).toBe(false);
    expect(albums.find((a) => a.albumSlug === 'bald-mountain-11-1')?.isEnabled).toBe(true);
  });

  it('caption trimmed-duplicate legs: valid first + bogus second skipped-unvalidated, padded-256 retained, dup does not consume the 64 cap', async () => {
    const runLeg = async (patchCaptions: unknown, backendCaptions: unknown) => {
      invokeMock.mockClear();
      useAppStore.setState({
        settings: { fpsCap: 30, photoCaptionByMonitor: { M9: { time: true, album: false, exif: false } } } as never,
      });
      let reads = 0;
      invokeMock.mockImplementation(async (cmd: string) => {
        if (cmd === 'settings_update') return null;
        if (cmd === 'settings_get') {
          reads += 1;
          if (reads === 1) throw new Error('verify read transiently down');
          return { fpsCap: 30, photoCaptionByMonitor: backendCaptions };
        }
        return null;
      });
      await expect(useAppStore.getState().updateSettings({ photoCaptionByMonitor: patchCaptions } as never)).resolves.toBeUndefined();
      expect(useAppStore.getState().settings?.photoCaptionByMonitor).toEqual(backendCaptions);
    };
    // Valid first (padded spelling) + bogus non-object second with the same
    // trimmed key: the dup is skipped unvalidated (first wins) — trusting
    // the bogus second would falsely reject the landed write.
    await runLeg(
      { '  M1  ': { time: true, album: false, exif: false }, M1: 'bogus-non-object' },
      { M1: { time: true, album: false, exif: false } },
    );
    // Valid first + wrong-typed-parts duplicate. Entries process in
    // SORTED raw-key order (backend BTreeMap), so the valid spelling
    // 'M1' must sort before the duplicate 'M1\t'.
    await runLeg(
      { M1: { time: false, album: true, exif: false }, 'M1\t': { time: 'yes' } },
      { M1: { time: false, album: true, exif: false } },
    );
    // Padded-256: trims to exactly 256 code points -> retained.
    const key256 = 'x'.repeat(256);
    await runLeg(
      { [`  ${key256}  `]: { time: true, album: false, exif: false } },
      { [key256]: { time: true, album: false, exif: false } },
    );
    // A trimmed duplicate does not consume a cap slot: 63 distinct keys, a
    // duplicate of the first, then the 64th distinct key lands.
    const backend64: Record<string, { time: boolean; album: boolean; exif: boolean }> = {};
    const patch64: Record<string, unknown> = {};
    for (let i = 0; i < 63; i += 1) {
      const k = `M${String(i).padStart(3, '0')}`;
      patch64[k] = { time: true, album: false, exif: false };
      backend64[k] = { time: true, album: false, exif: false };
    }
    patch64['M000 '] = 'bogus-duplicate'; // sorts after 'M000' (valid first in sorted order)
    patch64.M063 = { time: false, album: true, exif: false };
    backend64.M063 = { time: false, album: true, exif: false };
    await runLeg(patch64, backend64);
    expect(Object.keys(useAppStore.getState().settings!.photoCaptionByMonitor!)).toHaveLength(64);
    expect(useAppStore.getState().settings!.photoCaptionByMonitor!).toHaveProperty('M063');
  });

  it('round-43 #91: caption reversed-wire cap (store) — 70 entries in REVERSE wire order cap to the sorted-first 64 backend-side and the landed write resolves', async () => {
    const runLeg = async (patchCaptions: unknown, backendCaptions: unknown) => {
      invokeMock.mockClear();
      useAppStore.setState({
        settings: { fpsCap: 30, photoCaptionByMonitor: { M9: { time: true, album: false, exif: false } } } as never,
      });
      let reads = 0;
      invokeMock.mockImplementation(async (cmd: string) => {
        if (cmd === 'settings_update') return null;
        if (cmd === 'settings_get') {
          reads += 1;
          if (reads === 1) throw new Error('verify read transiently down');
          return { fpsCap: 30, photoCaptionByMonitor: backendCaptions };
        }
        return null;
      });
      await expect(useAppStore.getState().updateSettings({ photoCaptionByMonitor: patchCaptions } as never)).resolves.toBeUndefined();
      expect(reads).toBe(2);
      expect(useAppStore.getState().settings?.photoCaptionByMonitor).toEqual(backendCaptions);
    };
    // Wire order is fully reversed (MON-069 first); the backend merges
    // through a sorted BTreeMap, so the cap keeps MON-000..MON-063. A
    // canonicalizer following WIRE order keeps the reversed head
    // (069..006) and falsely rejects this landed write.
    const patch: Record<string, { time: boolean; album: boolean; exif: boolean }> = {};
    for (let i = 69; i >= 0; i -= 1) {
      patch[`MON-${String(i).padStart(3, '0')}`] = { time: true, album: false, exif: false };
    }
    const backend64: Record<string, { time: boolean; album: boolean; exif: boolean }> = {};
    for (let i = 0; i < 64; i += 1) backend64[`MON-${String(i).padStart(3, '0')}`] = { time: true, album: false, exif: false };
    await runLeg(patch, backend64);
    expect(Object.keys(useAppStore.getState().settings!.photoCaptionByMonitor!)).toHaveLength(64);
    expect(useAppStore.getState().settings!.photoCaptionByMonitor!).toHaveProperty('MON-063');
    expect(useAppStore.getState().settings!.photoCaptionByMonitor!).not.toHaveProperty('MON-064');
  });

  it('round-43 #91: caption astral-vs-BMP ordering (store) — code-point sort keeps U+FFFD as the 64th key over the astral key', async () => {
    const runLeg = async (patchCaptions: unknown, backendCaptions: unknown) => {
      invokeMock.mockClear();
      useAppStore.setState({
        settings: { fpsCap: 30, photoCaptionByMonitor: { M9: { time: true, album: false, exif: false } } } as never,
      });
      let reads = 0;
      invokeMock.mockImplementation(async (cmd: string) => {
        if (cmd === 'settings_update') return null;
        if (cmd === 'settings_get') {
          reads += 1;
          if (reads === 1) throw new Error('verify read transiently down');
          return { fpsCap: 30, photoCaptionByMonitor: backendCaptions };
        }
        return null;
      });
      await expect(useAppStore.getState().updateSettings({ photoCaptionByMonitor: patchCaptions } as never)).resolves.toBeUndefined();
      expect(reads).toBe(2);
      expect(useAppStore.getState().settings?.photoCaptionByMonitor).toEqual(backendCaptions);
    };
    // Code-point order: 'M000'.. < U+FFFD (65533) < U+10000 (65536);
    // UTF-16 code-unit order inverts the last two (0xD800 < 0xFFFD).
    // 63 ASCII + BMP + astral = 65 distinct: the backend keeps the
    // BMP key as #64 and drops the astral one.
    const bmp = '\uFFFD';
    const astral = '\u{10000}';
    const patch: Record<string, { time: boolean; album: boolean; exif: boolean }> = {};
    patch[astral] = { time: true, album: false, exif: false };
    patch[bmp] = { time: false, album: true, exif: false };
    const backend64: Record<string, { time: boolean; album: boolean; exif: boolean }> = {};
    for (let i = 0; i < 63; i += 1) {
      const k = `M${String(i).padStart(3, '0')}`;
      patch[k] = { time: true, album: false, exif: false };
      backend64[k] = { time: true, album: false, exif: false };
    }
    backend64[bmp] = { time: false, album: true, exif: false };
    await runLeg(patch, backend64);
    const landed = useAppStore.getState().settings!.photoCaptionByMonitor!;
    expect(Object.keys(landed)).toHaveLength(64);
    expect(landed).toHaveProperty(bmp);
    expect(landed).not.toHaveProperty(astral);
  });

  it('cache-limit settings://changed landing: mirror lands after payload generation, payload carries a stale limit, final = latest confirmed', async () => {
    const MB = 1024 * 1024;
    const STALE_LIMIT = 222 * MB;
    const NEW_LIMIT = 500 * MB;
    useAppStore.setState({ settings: { fpsCap: 30, maxPhotoCacheBytes: 111 * MB } as never });
    let releaseRead!: () => void;
    const readGate = new Promise<void>((resolve) => { releaseRead = resolve; });
    invokeMock.mockImplementation(async (cmd: string) => {
      if (cmd === 'settings_get') {
        await readGate;
        return { fpsCap: 30, maxPhotoCacheBytes: 111 * MB, transitionType: 'crossfade' };
      }
      if (cmd === 'photo_set_cache_limit') return null;
      return responses[cmd] ?? null;
    });
    // The initial load is gated at settings_get, so settings://changed
    // landings are deferred (updateDisplay queue) while it flies.
    const init = useAppStore.getState().initAppListeners();
    await vi.waitFor(() => expect(listeners.has('settings://changed')).toBe(true));
    // Payload generated BEFORE the cache mirror lands, carrying a stale
    // limit — but a different fresh field (fpsCap 111) that must survive.
    listeners.get('settings://changed')!({ payload: { fpsCap: 111, maxPhotoCacheBytes: STALE_LIMIT } });
    // The cache mirror now lands (setCacheLimit success, no write in flight).
    await useAppStore.getState().setCacheLimit(NEW_LIMIT);
    expect(useAppStore.getState().settings?.maxPhotoCacheBytes).toBe(NEW_LIMIT);
    releaseRead();
    await init;
    // Deferred landing published the payload's fresh field, but merged the
    // LATEST CONFIRMED cache limit over the payload's stale one.
    expect(useAppStore.getState().settings).toMatchObject({ fpsCap: 111, maxPhotoCacheBytes: NEW_LIMIT });
    expect(useAppStore.getState().settings?.maxPhotoCacheBytes).not.toBe(STALE_LIMIT);
  });

  it('fingerprintMatches rustTrim (shortcut path): FEFF-padded current fingerprint MISMATCHES (FEFF is not Rust whitespace)', async () => {
    const appId = 'workshop:trust-r42-feff';
    useAppStore.setState({
      monitors: [{ monitorId: 'M1', userPaused: false, activeSource: { kind: 'photo_api' } } as never],
      pendingUntrustedApplication: {
        wallpaperId: appId, monitorId: 'M1', source: { kind: 'workshop', wallpaperId: appId },
        fingerprint: 'fp-r42-plain', expectedFingerprint: 'fp-r42-plain',
      } as never,
    });
    invokeMock.mockImplementation(async (cmd: string) => {
      if (cmd === 'application_is_trusted') return true;
      if (cmd === 'application_fingerprint') return '\ufefffp-r42-plain';
      if (cmd === 'application_set_trusted') throw new Error('set_trusted must not be reached on the changed-since shortcut path');
      return responses[cmd] ?? null;
    });
    await expect(useAppStore.getState().confirmApplicationTrust(appId)).rejects.toThrow(/changed since it was reviewed/);
    // JS trim() would strip FEFF and falsely match; rustTrim does not, so
    // the shortcut refuses and the prompt re-surfaces with the refreshed
    // (FEFF-padded) current fingerprint verbatim.
    expect(useAppStore.getState().pendingUntrustedApplication).toMatchObject({
      wallpaperId: appId, monitorId: 'M1', fingerprint: '\ufefffp-r42-plain', expectedFingerprint: '\ufefffp-r42-plain',
    });
    expect(calls().some(([cmd]) => cmd === 'application_set_trusted')).toBe(false);
    expect(calls().some(([cmd]) => cmd === 'monitor_apply_wallpaper')).toBe(false);
    expect(calls().filter(([cmd]) => cmd === 'application_fingerprint')).toHaveLength(2);
  });

  it('fingerprintMatches rustTrim (shortcut path): NEL-padded current fingerprint MATCHES (NEL is Rust whitespace) and replays without set_trusted', async () => {
    const appId = 'workshop:trust-r42-nel';
    useAppStore.setState({
      monitors: [{ monitorId: 'M1', userPaused: false, activeSource: { kind: 'photo_api' } } as never],
      pendingUntrustedApplication: {
        wallpaperId: appId, monitorId: 'M1', source: { kind: 'workshop', wallpaperId: appId },
        fingerprint: 'fp-r42-nel', expectedFingerprint: 'fp-r42-nel',
      } as never,
    });
    invokeMock.mockImplementation(async (cmd: string) => {
      if (cmd === 'application_is_trusted') return true;
      if (cmd === 'application_fingerprint') return '\u0085fp-r42-nel\u0085';
      if (cmd === 'application_set_trusted') throw new Error('set_trusted must not be reached on the trusted shortcut path');
      return responses[cmd] ?? null;
    });
    await useAppStore.getState().confirmApplicationTrust(appId);
    expect(useAppStore.getState().pendingUntrustedApplication).toBeNull();
    expect(calls()).toContainEqual(['monitor_apply_wallpaper', { monitorId: 'M1', source: { kind: 'workshop', wallpaperId: appId } }]);
    expect(calls().some(([cmd]) => cmd === 'application_set_trusted')).toBe(false);
  });
});

describe('round-45 #91 store/mock legs', () => {
  it('albums non-array soft-fail DISTINCT leg: resolved non-array keeps savedAlbumsLoaded=false (vs reject-settled true), prior albums survive, no migration flag/legacy delete', async () => {
    const priorAlbums = [{ albumSlug: 'keep-album-45', displayName: 'Keep 45', albumUrl: '', isEnabled: true, addedAt: 45 } as never];
    const legacyJson = JSON.stringify([{ albumSlug: 'legacy-45', displayName: 'Legacy 45', albumUrl: '', isEnabled: true, addedAt: 44 }]);
    localStorage.setItem('truongpaper.savedAlbums', legacyJson);
    localStorage.removeItem('truongpaper.backendListsMigrated');
    useAppStore.setState({ savedAlbums: priorAlbums, savedAlbumsLoaded: true, albumsLoadFailed: false });
    responses.photo_list_albums = { bogus: 'not-an-array' } as never;
    await expect(useAppStore.getState().refreshAll()).resolves.toBeUndefined();
    const s = useAppStore.getState();
    expect(s.loaded).toBe(true);
    // DISTINCT from the caught-reject leg (savedAlbumsLoaded settles true
    // there): a shape failure does not claim the slice loaded.
    expect(s.savedAlbumsLoaded).toBe(false);
    expect(s.albumsLoadFailed).toBe(true);
    expect(s.savedAlbums).toEqual(priorAlbums);
    // No migration on a malformed read: no add calls, flag unwritten,
    // legacy key byte-identical.
    expect(calls().some(([cmd]) => cmd === 'photo_add_album')).toBe(false);
    expect(localStorage.getItem('truongpaper.backendListsMigrated')).toBeNull();
    expect(localStorage.getItem('truongpaper.savedAlbums')).toBe(legacyJson);
    delete responses.photo_list_albums;
  });

  it('catalog non-array leg: rejects, restores last successful catalog, and does NOT record the bogus payload as last-successful', async () => {
    const good = [{ slug: 'good-45' }];
    invokeMock.mockImplementation(async (cmd: string) => {
      if (cmd === 'photo_fetch_public_catalog') return good;
      return responses[cmd] ?? null;
    });
    await expect(useAppStore.getState().fetchPublicCatalog()).resolves.toEqual(good);
    expect(useAppStore.getState().publicCatalog).toEqual(good);
    invokeMock.mockImplementation(async (cmd: string) => {
      if (cmd === 'photo_fetch_public_catalog') return { not: 'an-array' };
      return responses[cmd] ?? null;
    });
    await expect(useAppStore.getState().fetchPublicCatalog()).rejects.toThrow(/malformed catalog/);
    // Restored to the last successful catalog, never the bogus payload.
    expect(useAppStore.getState().publicCatalog).toEqual(good);
    // A later genuine failure restores the SAME good catalog — proving
    // the bogus payload was not recorded as the last success.
    invokeMock.mockImplementation(async (cmd: string) => {
      if (cmd === 'photo_fetch_public_catalog') throw new Error('catalog down 45');
      return responses[cmd] ?? null;
    });
    await expect(useAppStore.getState().fetchPublicCatalog()).rejects.toThrow('catalog down 45');
    expect(useAppStore.getState().publicCatalog).toEqual(good);
  });

  it('migration truthy-nonbool legs: flag values 1 and "true" (JSON string) do NOT count as migrated — migration runs and writes boolean true', async () => {
    for (const flagValue of ['1', '"true"']) {
      invokeMock.mockClear();
      localStorage.clear();
      localStorage.setItem('truongpaper.backendListsMigrated', flagValue);
      localStorage.setItem('truongpaper.savedAlbums', JSON.stringify([{ albumSlug: 'transient-album', displayName: 'Transient 45', albumUrl: '', isEnabled: true, addedAt: 1 }]));
      useAppStore.setState({ savedAlbums: [], savedAlbumsLoaded: false, albumsLoadFailed: false });
      invokeMock.mockImplementation(async (cmd: string) => {
        if (cmd === 'photo_list_albums') return [];
        if (cmd === 'photo_add_album') return {};
        return responses[cmd] ?? [];
      });
      await useAppStore.getState().refreshAll();
      await vi.waitFor(() => expect(localStorage.getItem('truongpaper.backendListsMigrated')).toBe('true'));
      expect(calls().filter(([cmd]) => cmd === 'photo_add_album').map(([, a]) => (a as { urlOrSlug: string }).urlOrSlug), flagValue).toEqual(['transient-album']);
      expect(localStorage.getItem('truongpaper.savedAlbums'), flagValue).toBeNull();
    }
  });

  it('addAlbum malformed ack legs: null / missing-slug / throwing getter all resolve a synthesized usable album (stored, never the malformed object)', async () => {
    // null ack: backend committed, payload unusable -> synthesized from request.
    responses.photo_add_album = null as never;
    const fromNull = await useAppStore.getState().addAlbum('new-album-45', 'New Album 45');
    expect(fromNull.albumSlug).toBe('new-album-45');
    expect(fromNull.displayName).toBe('New Album 45');
    expect(fromNull.albumUrl).toBe('https://iantruongphotography.com/album/new-album-45');
    expect(fromNull.isEnabled).toBe(true);
    expect(useAppStore.getState().savedAlbums.some((a) => a.albumSlug === 'new-album-45')).toBe(true);
    // Missing-slug ack with usable sibling fields: synthesized slug from
    // the request, usable fields preserved.
    responses.photo_add_album = { displayName: 'Given Name 45', albumUrl: 'https://example.com/a45', isEnabled: false, coverThumbnailUrl: null, imageCount: 3, addedAt: 42 } as never;
    const fromMissingSlug = await useAppStore.getState().addAlbum('missing-slug-45');
    expect(fromMissingSlug.albumSlug).toBe('missing-slug-45');
    expect(fromMissingSlug.displayName).toBe('Given Name 45');
    expect(fromMissingSlug.albumUrl).toBe('https://example.com/a45');
    expect(fromMissingSlug.isEnabled).toBe(false);
    expect(fromMissingSlug.addedAt).toBe(42);
    expect(useAppStore.getState().savedAlbums.some((a) => a.albumSlug === 'missing-slug-45')).toBe(true);
    // Throwing albumSlug getter: the single guarded read degrades to
    // null and the plain fallback is returned/stored — no post-commit throw.
    const hostile: Record<string, unknown> = { displayName: 'Hostile 45' };
    Object.defineProperty(hostile, 'albumSlug', {
      configurable: true,
      get() { throw new Error('slug getter exploded 45'); },
    });
    responses.photo_add_album = hostile as never;
    const fromHostile = await useAppStore.getState().addAlbum('hostile-album-45');
    expect(fromHostile.albumSlug).toBe('hostile-album-45');
    expect(fromHostile).not.toBe(hostile);
    expect(useAppStore.getState().savedAlbums.some((a) => a.albumSlug === 'hostile-album-45')).toBe(true);
    // A following ordinary add for a previously-malformed slug still works
    // (start stamp cleared finally-style: no stranded in-flight state).
    responses.photo_add_album = { albumSlug: 'hostile-album-45', displayName: 'Hostile 45', albumUrl: '', isEnabled: true, addedAt: 43 } as never;
    const again = await useAppStore.getState().addAlbum('hostile-album-45');
    expect(again.albumSlug).toBe('hostile-album-45');
    expect(useAppStore.getState().savedAlbums.filter((a) => a.albumSlug === 'hostile-album-45')).toHaveLength(1);
  });

  it('importLocal malformed ack legs: null synthesized from path, wrong-typed fields repaired, throwing getter degraded — all land + select without throwing', async () => {
    // null ack -> fully synthesized from the request path.
    responses.library_import_local = null as never;
    const fromNull = await useAppStore.getState().importLocalWallpaper('/Users/me/My Folder/clip.mp4');
    expect(fromNull.wallpaperId).toBe('local:clip');
    expect(fromNull.title).toBe('clip');
    expect(fromNull.type).toBe('video');
    expect(useAppStore.getState().selectedWallpaperId).toBe('local:clip');
    expect(useAppStore.getState().wallpapers.some((w) => w.wallpaperId === 'local:clip')).toBe(true);
    // Wrong-typed fields on a usable id: repaired to synthesized values.
    responses.library_import_local = {
      wallpaperId: 'local:wt-45', title: 42, type: 'bogus', previewPath: 7, installDir: '',
      bytes: -5, audioReactive: 'yes', windowsOnly: 'no', projectJson: 'nope',
      userProperties: [], adjustments: null, isFavorite: 'yes', workshopId: 9,
    } as never;
    const repaired = await useAppStore.getState().importLocalWallpaper('/media/Repaired Scene');
    expect(repaired.wallpaperId).toBe('local:wt-45');
    expect(repaired.title).toBe('Repaired Scene');
    expect(repaired.type).toBe('scene');
    expect(repaired.previewPath).toBe('');
    expect(repaired.installDir).toBe('/media/Repaired Scene');
    expect(repaired.bytes).toBe(0);
    expect(repaired.audioReactive).toBe(false);
    expect(repaired.windowsOnly).toBe(false);
    expect(repaired.projectJson).toMatchObject({ title: 'Repaired Scene', type: 'scene' });
    expect(repaired.userProperties).toEqual({});
    expect(repaired.adjustments).toMatchObject({ volume: 1, muted: false });
    expect(repaired.isFavorite).toBeUndefined();
    expect((repaired as unknown as Record<string, unknown>).workshopId).toBeUndefined();
    expect(useAppStore.getState().selectedWallpaperId).toBe('local:wt-45');
    // Throwing getter poisons the snapshot spread -> degraded to the
    // path-synthesized item, no throw, still lands + selects.
    const hostile: Record<string, unknown> = { wallpaperId: 'local:hostile-45' };
    Object.defineProperty(hostile, 'title', {
      configurable: true,
      enumerable: true,
      get() { throw new Error('title getter exploded 45'); },
    });
    responses.library_import_local = hostile as never;
    const degraded = await useAppStore.getState().importLocalWallpaper('/media/Hostile Scene');
    expect(degraded.wallpaperId).toBe('local:hostile-scene');
    expect(degraded.title).toBe('Hostile Scene');
    expect(useAppStore.getState().selectedWallpaperId).toBe('local:hostile-scene');
    expect(useAppStore.getState().wallpapers.some((w) => w.wallpaperId === 'local:hostile-scene')).toBe(true);
    delete responses.library_import_local;
  });
});

describe('round-46 #91 store/mock legs', () => {
  it('catalog malformed-entry legs: [good,null] and numeric slug both reject + restore last success (never recorded)', async () => {
    const good = [{ slug: 'good-46' }];
    invokeMock.mockImplementation(async (cmd: string) => {
      if (cmd === 'photo_fetch_public_catalog') return good;
      return responses[cmd] ?? null;
    });
    await expect(useAppStore.getState().fetchPublicCatalog()).resolves.toEqual(good);
    expect(useAppStore.getState().publicCatalog).toEqual(good);
    // [good, null]: ANY malformed entry fails the whole payload (no
    // sanitize-drop success), restores the last successful catalog.
    invokeMock.mockImplementation(async (cmd: string) => {
      if (cmd === 'photo_fetch_public_catalog') return [{ slug: 'good-46' }, null];
      return responses[cmd] ?? null;
    });
    await expect(useAppStore.getState().fetchPublicCatalog()).rejects.toThrow(/malformed catalog/);
    expect(useAppStore.getState().publicCatalog).toEqual(good);
    // Numeric slug entry: same whole-payload failure + restore.
    invokeMock.mockImplementation(async (cmd: string) => {
      if (cmd === 'photo_fetch_public_catalog') return [{ slug: 42 }];
      return responses[cmd] ?? null;
    });
    await expect(useAppStore.getState().fetchPublicCatalog()).rejects.toThrow(/malformed catalog/);
    expect(useAppStore.getState().publicCatalog).toEqual(good);
    // A later genuine failure restores the SAME good catalog — neither
    // malformed payload was recorded as the last success.
    invokeMock.mockImplementation(async (cmd: string) => {
      if (cmd === 'photo_fetch_public_catalog') throw new Error('catalog down 46');
      return responses[cmd] ?? null;
    });
    await expect(useAppStore.getState().fetchPublicCatalog()).rejects.toThrow('catalog down 46');
    expect(useAppStore.getState().publicCatalog).toEqual(good);
  });

  it('albums malformed-entry legs: null / slug-less / numeric-slug entries shape-fail with savedAlbumsLoaded=false (distinct), prior survives, no migration', async () => {
    const priorAlbums = [{ albumSlug: 'keep-album-46', displayName: 'Keep 46', albumUrl: '', isEnabled: true, addedAt: 46 } as never];
    const legacyJson = JSON.stringify([{ albumSlug: 'legacy-46', displayName: 'Legacy 46', albumUrl: '', isEnabled: true, addedAt: 44 }]);
    const malformedPayloads: unknown[] = [
      [null],
      [{ displayName: 'Slug-less 46', albumUrl: '', isEnabled: true, addedAt: 1 }],
      [{ albumSlug: 42, displayName: 'Numeric 46', albumUrl: '', isEnabled: true, addedAt: 1 }],
    ];
    for (const payload of malformedPayloads) {
      invokeMock.mockClear();
      localStorage.clear();
      localStorage.setItem('truongpaper.savedAlbums', legacyJson);
      localStorage.removeItem('truongpaper.backendListsMigrated');
      useAppStore.setState({ savedAlbums: priorAlbums, savedAlbumsLoaded: true, albumsLoadFailed: false });
      responses.photo_list_albums = payload as never;
      await expect(useAppStore.getState().refreshAll()).resolves.toBeUndefined();
      const s = useAppStore.getState();
      expect(s.loaded).toBe(true);
      // Shape failure does NOT claim the slice loaded (distinct from the
      // caught-reject leg where it settles true).
      expect(s.savedAlbumsLoaded).toBe(false);
      expect(s.albumsLoadFailed).toBe(true);
      expect(s.savedAlbums).toEqual(priorAlbums);
      expect(calls().some(([cmd]) => cmd === 'photo_add_album')).toBe(false);
      expect(localStorage.getItem('truongpaper.backendListsMigrated')).toBeNull();
      expect(localStorage.getItem('truongpaper.savedAlbums')).toBe(legacyJson);
    }
    delete responses.photo_list_albums;
  });

  it('photo-queue malformed payload legs: null/string/array neither land nor bump the landed seq (gated light load still lands its snapshot)', async () => {
    await useAppStore.getState().initAppListeners();
    const priorStatus = { ...status, cachedBytes: 11146 };
    useAppStore.setState({ photoStatus: priorStatus });
    const snapshotStatus = { ...status, cachedBytes: 77746 };
    let releaseStatus!: (value: unknown) => void;
    const statusGate = new Promise<unknown>((resolve) => { releaseStatus = resolve; });
    invokeMock.mockImplementation(async (cmd: string) => {
      if (cmd === 'photo_get_status') return statusGate;
      return responses[cmd] ?? null;
    });
    invokeMock.mockClear();
    const loading = useAppStore.getState().refreshAll({ light: true });
    await vi.waitFor(() => expect(calls().some(([cmd]) => cmd === 'photo_get_status')).toBe(true));
    for (const garbage of [null, 'not-a-status', [{ cachedBytes: 1 }]] as never[]) {
      listeners.get('photo-queue://updated')!({ payload: garbage });
      // No land: the prior status stands byte-for-byte.
      expect(useAppStore.getState().photoStatus).toEqual(priorStatus);
    }
    releaseStatus(snapshotStatus);
    await loading;
    // No seq bump: a bumped livePhotoLandedSeq would have made the gated
    // light snapshot read stale and kept the prior status instead.
    expect(useAppStore.getState().photoStatus).toEqual(snapshotStatus);
  });

  it('addAlbum wrong-typed sibling legs: displayName 42 / isEnabled "yes" / addedAt "x" repair from the fallback; array ack synthesizes clean', async () => {
    const before = Date.now();
    responses.photo_add_album = {
      displayName: 42, isEnabled: 'yes', addedAt: 'x', albumUrl: 7, coverThumbnailUrl: 9, imageCount: 'many',
    } as never;
    const repaired = await useAppStore.getState().addAlbum('wrong-typed-46');
    // Slug missing + every sibling wrong-typed: the synthesized fallback
    // wins wholesale (request-derived name, enabled, fresh timestamp).
    expect(repaired.albumSlug).toBe('wrong-typed-46');
    expect(repaired.displayName).toBe('wrong typed 46');
    expect(repaired.isEnabled).toBe(true);
    expect(repaired.albumUrl).toBe('https://iantruongphotography.com/album/wrong-typed-46');
    expect(repaired.coverThumbnailUrl).toBeNull();
    expect(repaired.imageCount).toBeNull();
    expect(typeof repaired.addedAt).toBe('number');
    expect(repaired.addedAt).toBeGreaterThanOrEqual(before);
    expect(useAppStore.getState().savedAlbums.some((a) => a.albumSlug === 'wrong-typed-46')).toBe(true);
    const stored = useAppStore.getState().savedAlbums.find((a) => a.albumSlug === 'wrong-typed-46')!;
    expect(stored.displayName).not.toBe(42 as never);
    expect(stored.isEnabled).not.toBe('yes' as never);
    expect(stored.addedAt).not.toBe('x' as never);
    // Array ack: synthesized clean from the request, never the array.
    responses.photo_add_album = ['not', 'an', 'album'] as never;
    const fromArray = await useAppStore.getState().addAlbum('array-ack-46', 'Array Ack 46');
    expect(Array.isArray(fromArray)).toBe(false);
    expect(fromArray.albumSlug).toBe('array-ack-46');
    expect(fromArray.displayName).toBe('Array Ack 46');
    expect(fromArray.isEnabled).toBe(true);
    expect(fromArray.albumUrl).toBe('https://iantruongphotography.com/album/array-ack-46');
    expect(useAppStore.getState().savedAlbums.some((a) => a.albumSlug === 'array-ack-46')).toBe(true);
    delete responses.photo_add_album;
  });
});

describe('round-47 #91 store/mock legs (final variants)', () => {
  it('catalog malformed-entry NEW shapes: string entry / array entry / throwing slug getter reject + restore last success; empty-string slug is ACCEPTED (sparse-row rule) and recorded', async () => {
    const good = [{ slug: 'good-47' }];
    invokeMock.mockImplementation(async (cmd: string) => {
      if (cmd === 'photo_fetch_public_catalog') return good;
      return responses[cmd] ?? null;
    });
    await expect(useAppStore.getState().fetchPublicCatalog()).resolves.toEqual(good);
    const throwingSlug: Record<string, unknown> = {};
    Object.defineProperty(throwingSlug, 'slug', { configurable: true, enumerable: true, get() { throw new Error('slug getter exploded47'); } });
    const payloads: unknown[] = [
      ['cape-horn-47'],
      [[]],
      [throwingSlug],
    ];
    for (const payload of payloads) {
      invokeMock.mockImplementation(async (cmd: string) => {
        if (cmd === 'photo_fetch_public_catalog') return payload;
        return responses[cmd] ?? null;
      });
      await expect(useAppStore.getState().fetchPublicCatalog()).rejects.toThrow(/malformed catalog/);
      expect(useAppStore.getState().publicCatalog).toEqual(good);
    }
    // Sparse-row rule (isValidCatalogEntry): a PRESENT slug must be a
    // string, but '' is a string — accepted and recorded as the last
    // success (distinct from the non-empty rule albums/monitors use).
    invokeMock.mockImplementation(async (cmd: string) => {
      if (cmd === 'photo_fetch_public_catalog') return [{ slug: '' }];
      return responses[cmd] ?? null;
    });
    await expect(useAppStore.getState().fetchPublicCatalog()).resolves.toEqual([{ slug: '' }]);
    expect(useAppStore.getState().publicCatalog).toEqual([{ slug: '' }]);
    invokeMock.mockImplementation(async (cmd: string) => {
      if (cmd === 'photo_fetch_public_catalog') throw new Error('catalog down47');
      return responses[cmd] ?? null;
    });
    await expect(useAppStore.getState().fetchPublicCatalog()).rejects.toThrow('catalog down47');
    expect(useAppStore.getState().publicCatalog).toEqual([{ slug: '' }]);
  });

  it('albums malformed-entry NEW shapes: empty slug / string entry / array entry / [good, empty-slug] shape-fail with savedAlbumsLoaded=false, prior survives, no migration', async () => {
    const priorAlbums = [{ albumSlug: 'keep-album-47', displayName: 'Keep 47', albumUrl: '', isEnabled: true, addedAt: 47 } as never];
    const legacyJson = JSON.stringify([{ albumSlug: 'legacy-47', displayName: 'Legacy 47', albumUrl: '', isEnabled: true, addedAt: 44 }]);
    const goodEntry = { albumSlug: 'good-47', displayName: 'Good 47', albumUrl: '', isEnabled: true, addedAt: 1 };
    const malformedPayloads: unknown[] = [
      [{ albumSlug: '', displayName: 'Empty 47', albumUrl: '', isEnabled: true, addedAt: 1 }],
      ['not-an-album-47'],
      [[]],
      [goodEntry, { albumSlug: '', displayName: 'Empty Tail 47', albumUrl: '', isEnabled: true, addedAt: 1 }],
    ];
    for (const payload of malformedPayloads) {
      invokeMock.mockClear();
      localStorage.clear();
      localStorage.setItem('truongpaper.savedAlbums', legacyJson);
      localStorage.removeItem('truongpaper.backendListsMigrated');
      useAppStore.setState({ savedAlbums: priorAlbums, savedAlbumsLoaded: true, albumsLoadFailed: false });
      responses.photo_list_albums = payload as never;
      await expect(useAppStore.getState().refreshAll()).resolves.toBeUndefined();
      const s = useAppStore.getState();
      expect(s.loaded).toBe(true);
      expect(s.savedAlbumsLoaded).toBe(false);
      expect(s.albumsLoadFailed).toBe(true);
      expect(s.savedAlbums).toEqual(priorAlbums);
      expect(calls().some(([cmd]) => cmd === 'photo_add_album')).toBe(false);
      expect(localStorage.getItem('truongpaper.backendListsMigrated')).toBeNull();
      expect(localStorage.getItem('truongpaper.savedAlbums')).toBe(legacyJson);
    }
    delete responses.photo_list_albums;
  });

  it('photo-queue malformed payload NEW shapes: 42 / true / undefined neither land nor bump the landed seq (gated light load still lands its snapshot)', async () => {
    await useAppStore.getState().initAppListeners();
    const priorStatus = { ...status, cachedBytes: 11147 };
    useAppStore.setState({ photoStatus: priorStatus });
    const snapshotStatus = { ...status, cachedBytes: 77747 };
    let releaseStatus!: (value: unknown) => void;
    const statusGate = new Promise<unknown>((resolve) => { releaseStatus = resolve; });
    invokeMock.mockImplementation(async (cmd: string) => {
      if (cmd === 'photo_get_status') return statusGate;
      return responses[cmd] ?? null;
    });
    invokeMock.mockClear();
    const loading = useAppStore.getState().refreshAll({ light: true });
    await vi.waitFor(() => expect(calls().some(([cmd]) => cmd === 'photo_get_status')).toBe(true));
    for (const garbage of [42, true, undefined] as never[]) {
      listeners.get('photo-queue://updated')!({ payload: garbage });
      expect(useAppStore.getState().photoStatus).toEqual(priorStatus);
    }
    releaseStatus(snapshotStatus);
    await loading;
    expect(useAppStore.getState().photoStatus).toEqual(snapshotStatus);
  });

  it('addAlbum VALID-slug wrong-typed siblings: per-field repair (fallback for wrong-typed, verbatim keep for correctly-typed incl. isEnabled=false)', async () => {
    const before = Date.now();
    // All siblings wrong-typed, slug valid: slug kept, every sibling falls
    // back per-field (given displayName wins for the name fallback).
    responses.photo_add_album = {
      albumSlug: 'sibling-47', displayName: 42, isEnabled: 'yes', addedAt: 'x', albumUrl: 7, coverThumbnailUrl: 9, imageCount: 'many',
    } as never;
    const repaired = await useAppStore.getState().addAlbum('sibling-47', 'Given Name47');
    expect(repaired.albumSlug).toBe('sibling-47');
    expect(repaired.displayName).toBe('Given Name47');
    expect(repaired.isEnabled).toBe(true);
    expect(repaired.albumUrl).toBe('https://iantruongphotography.com/album/sibling-47');
    expect(repaired.coverThumbnailUrl).toBeNull();
    expect(repaired.imageCount).toBeNull();
    expect(typeof repaired.addedAt).toBe('number');
    expect(repaired.addedAt).toBeGreaterThanOrEqual(before);
    // Mixed: correctly-typed siblings KEPT verbatim (isEnabled false must
    // NOT be repaired to true; finite addedAt/imageCount 0 kept), only the
    // wrong-typed ones fall back.
    responses.photo_add_album = {
      albumSlug: 'mixed-47', displayName: 'Kept Name47', isEnabled: false, addedAt: 12345, albumUrl: 7, coverThumbnailUrl: 9, imageCount: Number.NaN,
    } as never;
    const mixed = await useAppStore.getState().addAlbum('mixed-47', 'Given Mixed47');
    expect(mixed.albumSlug).toBe('mixed-47');
    expect(mixed.displayName).toBe('Kept Name47');
    expect(mixed.isEnabled).toBe(false);
    expect(mixed.addedAt).toBe(12345);
    expect(mixed.albumUrl).toBe('https://iantruongphotography.com/album/mixed-47');
    expect(mixed.coverThumbnailUrl).toBeNull();
    expect(mixed.imageCount).toBeNull();
    const stored = useAppStore.getState().savedAlbums.find((a) => a.albumSlug === 'mixed-47')!;
    expect(stored).toMatchObject({ displayName: 'Kept Name47', isEnabled: false, addedAt: 12345 });
    delete responses.photo_add_album;
  });

  it('refreshLive malformed-monitors leg: validMonitorIdsOf no-op (monitors/policy/selection identity preserved, NO landed bump) while the photo slice lands', async () => {
    const priorMonitors = [{ monitorId: 'M1-47', userPaused: false, name: 'Prior47' } as never];
    const priorPolicy = { 'M1-47': { paused: false } } as never;
    useAppStore.setState({
      monitors: priorMonitors, policyStateByMonitor: priorPolicy, selectedMonitorId: 'M1-47',
      photoStatus: { ...status, cachedBytes: 10047 },
    });
    const livePhoto = { ...status, cachedBytes: 20047 };
    let releaseLightPhoto!: (value: unknown) => void;
    const lightPhotoGate = new Promise<unknown>((resolve) => { releaseLightPhoto = resolve; });
    let photoCalls = 0;
    invokeMock.mockImplementation(async (cmd: string) => {
      if (cmd === 'photo_get_status') {
        photoCalls += 1;
        if (photoCalls === 1) return lightPhotoGate; // the gated light load below
        return livePhoto;
      }
      if (cmd === 'monitors_list') {
        // Call 1 = gated light load snapshot; call 2 = the malformed refresh.
        return photoCalls <= 1
          ? [{ monitorId: 'M-snap47', userPaused: false }]
          : [{ monitorId: 'M2-47', userPaused: false }, null];
      }
      return responses[cmd] ?? null;
    });
    invokeMock.mockClear();
    photoCalls = 0;
    const loading = useAppStore.getState().refreshAll({ light: true });
    await vi.waitFor(() => expect(photoCalls).toBe(1));
    await useAppStore.getState().refreshLive();
    const mid = useAppStore.getState();
    // Malformed monitors: NO-OP landing — slice identities stand.
    expect(mid.monitors).toBe(priorMonitors);
    expect(mid.policyStateByMonitor).toBe(priorPolicy);
    expect(mid.selectedMonitorId).toBe('M1-47');
    // ...while the valid photo slice lands its distinct snapshot.
    expect(mid.photoStatus).toEqual(livePhoto);
    // NO-BUMP witness: the gated light snapshot (fetched BEFORE the
    // malformed refresh) still lands its monitors slice. Had the
    // malformed refresh bumped the monitors landed epoch, the light
    // load would read its snapshot stale and keep the prior monitors.
    releaseLightPhoto({ ...status, cachedBytes: 30047 });
    await loading;
    expect(useAppStore.getState().monitors.map((m) => m.monitorId)).toEqual(['M-snap47']);
    expect(useAppStore.getState().selectedMonitorId).toBe('M-snap47');
  });

  it('loadAll malformed monitors_list entries: per-slice soft land (prior monitors/policy/selection survive, every other slice lands, NO whole-load reject)', async () => {
    const priorMonitors = [{ monitorId: 'M1-47b', userPaused: false, name: 'Prior47b' } as never];
    const priorPolicy = { 'M1-47b': { paused: true } } as never;
    const landedPhoto = { ...status, cachedBytes: 51547 };
    const malformedPayloads: unknown[] = [
      [{ monitorId: 'M-good47', userPaused: false }, null],
      [{ monitorId: 42, userPaused: false }],
      [{ userPaused: false }],
    ];
    for (const payload of malformedPayloads) {
      useAppStore.setState({
        monitors: priorMonitors, policyStateByMonitor: priorPolicy, selectedMonitorId: 'M1-47b',
        loaded: false, loadFailed: false,
      });
      invokeMock.mockImplementation(async (cmd: string) => {
        if (cmd === 'monitors_list') return payload;
        if (cmd === 'photo_get_status') return landedPhoto;
        if (cmd === 'settings_get') return { transitionType: 'crossfade', fpsCap: 47 };
        return responses[cmd] ?? null;
      });
      await expect(useAppStore.getState().refreshAll()).resolves.toBeUndefined();
      const s = useAppStore.getState();
      expect(s.loaded).toBe(true);
      expect(s.loadFailed).toBe(false);
      // Monitors slice soft-failed in place: prior list/policy/selection stand.
      expect(s.monitors).toEqual(priorMonitors);
      expect(s.policyStateByMonitor).toEqual(priorPolicy);
      expect(s.selectedMonitorId).toBe('M1-47b');
      // Every other slice still lands its distinct backend value.
      expect(s.photoStatus).toEqual(landedPhoto);
      expect(s.settings).toMatchObject({ fpsCap: 47 });
    }
  });

  it('loadAll malformed library_list entries: per-slice soft land (prior wallpapers survive, selected repaired against the PRIOR list, other slices land)', async () => {
    const priorWallpapers = [
      { wallpaperId: 'workshop:keep47', title: 'Keep47', userProperties: {}, adjustments: {} } as never,
    ];
    const landedPhoto = { ...status, cachedBytes: 61647 };
    const malformedPayloads: unknown[] = [
      [{ wallpaperId: 'workshop:numtitle47', title: 42 }],
      [{ wallpaperId: 42, title: 'Numeric Id47' }],
      [{ wallpaperId: 'workshop:good47', title: 'Good47' }, null],
    ];
    for (const payload of malformedPayloads) {
      useAppStore.setState({
        wallpapers: priorWallpapers, selectedWallpaperId: 'workshop:keep47',
        loaded: false, loadFailed: false, photoStatus: null, settings: null,
      });
      invokeMock.mockImplementation(async (cmd: string) => {
        if (cmd === 'library_list_wallpapers') return payload;
        if (cmd === 'photo_get_status') return landedPhoto;
        if (cmd === 'settings_get') return { transitionType: 'crossfade', fpsCap: 61 };
        return responses[cmd] ?? null;
      });
      await expect(useAppStore.getState().refreshAll()).resolves.toBeUndefined();
      const s = useAppStore.getState();
      expect(s.loaded).toBe(true);
      expect(s.loadFailed).toBe(false);
      expect(s.wallpapers).toEqual(priorWallpapers);
      expect(s.selectedWallpaperId).toBe('workshop:keep47');
      expect(s.photoStatus).toEqual(landedPhoto);
      expect(s.settings).toMatchObject({ fpsCap: 61 });
    }
  });

  it('isValidWallpaperList throw site — syncLocalSteamFolders: numeric title / numeric id entries throw the sync-specific error, prior library untouched', async () => {
    const prior = [{ wallpaperId: 'workshop:keep47s', title: 'Keep47s', userProperties: {}, adjustments: {} } as never];
    useAppStore.setState({ wallpapers: prior });
    for (const payload of [
      [{ wallpaperId: 'workshop:new47s', title: 42 }],
      [{ wallpaperId: 42, title: 'Numeric47s' }],
    ]) {
      responses.steam_sync_local_folders = payload as never;
      await expect(useAppStore.getState().syncLocalSteamFolders()).rejects.toThrow('steam_sync_local_folders returned a malformed wallpaper list');
      expect(useAppStore.getState().wallpapers).toEqual(prior);
    }
    delete responses.steam_sync_local_folders;
  });

  it('isValidWallpaperList throw site — download completion: malformed re-list retries once, toasts the refresh failure, prior library untouched', async () => {
    await useAppStore.getState().initAppListeners();
    const prior = [{ wallpaperId: 'workshop:1', workshopId: '1', isFavorite: false, userProperties: {}, adjustments: {} } as never];
    useAppStore.setState({ wallpapers: prior });
    useFeedback.setState({ toasts: [] });
    let listCalls = 0;
    invokeMock.mockImplementation(async (cmd: string) => {
      if (cmd === 'library_list_wallpapers') {
        listCalls += 1;
        return [{ wallpaperId: 'workshop:dl47', title: 42 }];
      }
      return responses[cmd] ?? null;
    });
    listeners.get('steam-download://progress')!({ payload: { workshopId: 'dl47', title: 'DL47', progressPercent: 100, state: 'completed' } });
    await vi.waitFor(() => expect(useFeedback.getState().toasts.at(-1)).toMatchObject({
      tone: 'error',
      message: expect.stringContaining('Download finished but the library could not be refreshed'),
    }));
    const toast = useFeedback.getState().toasts.at(-1)!;
    expect(toast.message).toContain('library_list_wallpapers returned a malformed wallpaper list');
    expect(listCalls).toBe(2); // one retry, no loop
    expect(useAppStore.getState().wallpapers).toEqual(prior);
    expect(useAppStore.getState().downloadsById['dl47'].state).toBe('completed');
  });

  it('isValidWallpaperList throw site — write-error recovery: malformed re-list keeps the optimistic values and the ORIGINAL write error text', async () => {
    const optimistic = [
      { wallpaperId: 'workshop:1', title: 'Optimistic47', userProperties: { rain: 9 }, adjustments: {} } as never,
    ];
    useAppStore.setState({ wallpapers: optimistic, writeError: null });
    invokeMock.mockImplementation(async (cmd: string) => {
      if (cmd === 'library_list_wallpapers') return [{ wallpaperId: 'workshop:1', title: 42 }];
      return responses[cmd] ?? null;
    });
    await expect(useAppStore.getState().recoverFromWriteError(new Error('write refused47'), 'workshop:1')).resolves.toBeUndefined();
    // Recovery read failed validation: optimistic values stand (no merge
    // of the malformed row), and the surfaced write error is the ORIGINAL
    // write failure, not the malformed-list error.
    expect(useAppStore.getState().wallpapers).toEqual(optimistic);
    expect(useAppStore.getState().writeError).toContain('write refused47');
    expect(useAppStore.getState().writeError).not.toContain('malformed');
  });

  it('delete-recovery resolved-malformed re-list: null entry preserves the ORIGINAL delete error, NO scrub (monitor/playlist intact), deferred changed re-add flushes', async () => {
    await useAppStore.getState().initAppListeners();
    const target = 'workshop:del47';
    useAppStore.setState({
      wallpapers: [
        { wallpaperId: target, title: 'Original47', userProperties: {}, adjustments: {} } as never,
        { wallpaperId: 'workshop:other47', title: 'Other47', userProperties: {}, adjustments: {} } as never,
      ],
      monitors: [{ monitorId: 'M1', userPaused: false, activeSource: { kind: 'workshop', wallpaperId: target }, activeWallpaperId: target } as never],
      playlists: [{ playlistId: 'pl-del47', name: 'Del47', mode: 'mixed', intervalSeconds: 60, items: [{ kind: 'workshop', wallpaperId: target }] } as never],
    });
    let rejectDelete!: (error: Error) => void;
    const deleteGate = new Promise<never>((_resolve, reject) => { rejectDelete = reject; });
    invokeMock.mockImplementation(async (cmd: string) => {
      if (cmd === 'library_delete_wallpaper') return deleteGate;
      if (cmd === 'library_list_wallpapers') {
        return [{ wallpaperId: 'workshop:other47', title: 'Other47' }, null];
      }
      return responses[cmd] ?? null;
    });
    invokeMock.mockClear();
    const deleting = useAppStore.getState().deleteWallpaper(target);
    await vi.waitFor(() => expect(invokeMock.mock.calls.some(([cmd]) => cmd === 'library_delete_wallpaper')).toBe(true));
    // A changed event for the target DURING the delete flight defers its
    // re-add (tombstone + still in flight) instead of upserting now.
    listeners.get('wallpaper://changed')!({
      payload: {
        monitorId: 'M1',
        source: { kind: 'workshop', wallpaperId: target },
        currentItem: { wallpaperId: target, title: 'Deferred47', type: 'video' },
        transitionUsed: 'crossfade',
      } as never,
    });
    expect(useAppStore.getState().wallpapers.find((w) => w.wallpaperId === target)?.title).toBe('Original47');
    rejectDelete(new Error('delete exploded47'));
    // The ORIGINAL delete error survives — no TypeError from the null
    // re-list entry may replace it.
    await expect(deleting).rejects.toThrow('delete exploded47');
    const s = useAppStore.getState();
    // NO scrub: the row was never proven gone (malformed re-list proves
    // nothing), so monitor source + playlist membership stand...
    expect(s.monitors[0].activeSource).toEqual({ kind: 'workshop', wallpaperId: target });
    expect(s.playlists[0].items).toEqual([{ kind: 'workshop', wallpaperId: target }]);
    // ...and the deferred re-add FLUSHED in the finally: the deferred
    // item (title Deferred47) replaced the original row.
    expect(s.wallpapers.find((w) => w.wallpaperId === target)?.title).toBe('Deferred47');
    expect(s.wallpapers.map((w) => w.wallpaperId)).toContain('workshop:other47');
  });

  it('delete-recovery control: REJECTED re-list (generic delete error) does NOT flush the deferred re-add (row may be gone; original title stands)', async () => {
    await useAppStore.getState().initAppListeners();
    const target = 'workshop:del47b';
    useAppStore.setState({
      wallpapers: [
        { wallpaperId: target, title: 'Original47b', userProperties: {}, adjustments: {} } as never,
      ],
      monitors: [{ monitorId: 'M1', userPaused: false, activeSource: { kind: 'workshop', wallpaperId: target }, activeWallpaperId: target } as never],
      playlists: [],
    });
    let rejectDelete!: (error: Error) => void;
    const deleteGate = new Promise<never>((_resolve, reject) => { rejectDelete = reject; });
    invokeMock.mockImplementation(async (cmd: string) => {
      if (cmd === 'library_delete_wallpaper') return deleteGate;
      if (cmd === 'library_list_wallpapers') throw new Error('re-list down47b');
      return responses[cmd] ?? null;
    });
    invokeMock.mockClear();
    const deleting = useAppStore.getState().deleteWallpaper(target);
    await vi.waitFor(() => expect(invokeMock.mock.calls.some(([cmd]) => cmd === 'library_delete_wallpaper')).toBe(true));
    listeners.get('wallpaper://changed')!({
      payload: {
        monitorId: 'M1',
        source: { kind: 'workshop', wallpaperId: target },
        currentItem: { wallpaperId: target, title: 'Deferred47b', type: 'video' },
        transitionUsed: 'crossfade',
      } as never,
    });
    rejectDelete(new Error('delete exploded47b'));
    await expect(deleting).rejects.toThrow('delete exploded47b');
    // Uncertain outcome (failed re-list, generic wording): no scrub AND
    // no flush — the original row stands byte-for-byte.
    expect(useAppStore.getState().wallpapers.find((w) => w.wallpaperId === target)?.title).toBe('Original47b');
    expect(useAppStore.getState().monitors[0].activeSource).toEqual({ kind: 'workshop', wallpaperId: target });
  });

  it('wallpaper://changed non-string title degradation: monitor/source half lands, wallpaper half is "no item" (no upsert); throwing title getter same; string title control upserts', async () => {
    await useAppStore.getState().initAppListeners();
    useAppStore.setState({
      wallpapers: [{ wallpaperId: 'workshop:keep47c', title: 'Keep47c', userProperties: {}, adjustments: {} } as never],
      monitors: [{ monitorId: 'M1', userPaused: false, activeSource: { kind: 'photo_api' }, activeWallpaperId: null } as never],
      photoStatus: { ...status },
    });
    const changed = listeners.get('wallpaper://changed')!;
    // Numeric title: degraded — source lands, no wallpaper upsert.
    changed({
      payload: {
        monitorId: 'M1',
        source: { kind: 'workshop', wallpaperId: 'workshop:numtitle47c' },
        currentItem: { wallpaperId: 'workshop:numtitle47c', title: 42, type: 'video' },
        transitionUsed: 'crossfade',
      } as never,
    });
    expect(useAppStore.getState().monitors[0].activeSource).toEqual({ kind: 'workshop', wallpaperId: 'workshop:numtitle47c' });
    expect(useAppStore.getState().wallpapers.map((w) => w.wallpaperId)).toEqual(['workshop:keep47c']);
    // Throwing title getter: same degradation, no escape from the listener.
    const throwingTitle: Record<string, unknown> = { wallpaperId: 'workshop:throwtitle47c', type: 'video' };
    Object.defineProperty(throwingTitle, 'title', { configurable: true, enumerable: true, get() { throw new Error('title getter exploded47c'); } });
    expect(() => changed({
      payload: {
        monitorId: 'M1',
        source: { kind: 'workshop', wallpaperId: 'workshop:throwtitle47c' },
        currentItem: throwingTitle,
        transitionUsed: 'crossfade',
      } as never,
    })).not.toThrow();
    expect(useAppStore.getState().wallpapers.map((w) => w.wallpaperId)).toEqual(['workshop:keep47c']);
    // Control: a string title upserts normally.
    changed({
      payload: {
        monitorId: 'M1',
        source: { kind: 'workshop', wallpaperId: 'workshop:good47c' },
        currentItem: { wallpaperId: 'workshop:good47c', title: 'Good47c', type: 'video' },
        transitionUsed: 'crossfade',
      } as never,
    });
    expect(useAppStore.getState().wallpapers.map((w) => w.wallpaperId)).toContain('workshop:good47c');
  });

  it('reentrant updateSettings chain reservation: a subscriber reentering during the outer optimistic set invokes SECOND (outer slot was reserved at entry)', async () => {
    useAppStore.setState({ settings: { fpsCap: 30 } as never });
    let backendFps: unknown = 30;
    invokeMock.mockImplementation(async (cmd: string, args?: unknown) => {
      if (cmd === 'settings_update') {
        backendFps = (args as { settings: { fpsCap: unknown } }).settings.fpsCap;
        return null;
      }
      if (cmd === 'settings_get') return { fpsCap: backendFps };
      return responses[cmd] ?? null;
    });
    invokeMock.mockClear();
    let reentered = false;
    let innerWrite: Promise<void> | null = null;
    const unsubscribe = useAppStore.subscribe((state) => {
      if (!reentered && (state.settings as { fpsCap?: unknown } | null)?.fpsCap === 60) {
        reentered = true;
        innerWrite = useAppStore.getState().updateSettings({ fpsCap: 120 } as never);
      }
    });
    try {
      const outerWrite = useAppStore.getState().updateSettings({ fpsCap: 60 } as never);
      await outerWrite;
      expect(reentered).toBe(true);
      expect(innerWrite).not.toBeNull();
      await innerWrite!;
    } finally {
      unsubscribe();
    }
    // Outer reserved its chain slot BEFORE the optimistic set, so the
    // reentrant inner write (started from the set's notification) queued
    // behind it: backend invoke order is 60 then 120, never inverted.
    const updates = invokeMock.mock.calls
      .filter(([cmd]) => cmd === 'settings_update')
      .map(([, args]) => (args as { settings: { fpsCap: unknown } }).settings.fpsCap);
    expect(updates).toEqual([60, 120]);
    expect(useAppStore.getState().settings).toMatchObject({ fpsCap: 120 });
  });

  it('reentrant ask() during feedback push/dismiss publish: asked-then-dropped entry settles FALSE (never hangs)', async () => {
    // Phase A — during a toast PUSH publish.
    {
      let asked: Promise<boolean> | null = null;
      let fired = false;
      const unsubscribe = useFeedback.subscribe(() => {
        if (fired) return;
        fired = true;
        asked = useFeedback.getState().ask({ title: 'Reentrant push47?', confirmLabel: 'Yes47' });
        // Drop the just-published entry while its publish is on the stack
        // (simulates a reset racing the publish): the ask must settle
        // false via the absent-token mop-up, not hang forever.
        useFeedback.setState({ confirm: null, confirmQueue: [] });
      });
      try {
        useFeedback.getState().push({ tone: 'success', message: 'push47 trigger' });
        expect(fired).toBe(true);
        expect(asked).not.toBeNull();
        await expect(asked!).resolves.toBe(false);
      } finally {
        unsubscribe();
      }
    }
    // Phase B — during a DISMISS publish.
    {
      const toastId = useFeedback.getState().push({ tone: 'success', message: 'dismiss47 trigger' });
      let asked: Promise<boolean> | null = null;
      let fired = false;
      const unsubscribe = useFeedback.subscribe(() => {
        if (fired) return;
        fired = true;
        asked = useFeedback.getState().ask({ title: 'Reentrant dismiss47?', confirmLabel: 'Yes47' });
        useFeedback.setState({ confirm: null, confirmQueue: [] });
      });
      try {
        useFeedback.getState().dismiss(toastId);
        expect(fired).toBe(true);
        expect(asked).not.toBeNull();
        await expect(asked!).resolves.toBe(false);
      } finally {
        unsubscribe();
      }
    }
  });
});

describe('round-48 #91 store/mock legs', () => {
  it('truthy-NONBOOLEAN application_is_trusted (known-local gate): "yes"/1/{…} still PARK — only ===true skips the park', async () => {
    const verdicts: Array<{ label: string; value: unknown }> = [
      { label: 'string yes', value: 'yes' },
      { label: 'number 1', value: 1 },
      { label: 'object', value: { trusted: true } },
    ];
    for (const { label, value } of verdicts) {
      invokeMock.mockClear();
      const appId = `workshop:trust48-${label.length}-${label.charCodeAt(0)}`;
      const mon = `M-trust48-${label.length}`;
      useAppStore.setState({
        monitors: [{ monitorId: mon, userPaused: false, activeSource: { kind: 'photo_api' } } as never],
        wallpapers: [{ wallpaperId: appId, title: 'Truth48 App', type: 'application', userProperties: {}, adjustments: {} } as never],
        pendingUntrustedApplication: null,
      });
      invokeMock.mockImplementation(async (cmd: string) => {
        if (cmd === 'application_is_trusted') return value;
        if (cmd === 'application_fingerprint') return 'fp-truth48';
        return responses[cmd] ?? null;
      });
      await expect(useAppStore.getState().applyMonitorSource(mon, { kind: 'workshop', wallpaperId: appId }), label)
        .rejects.toMatchObject({ name: 'CancelledError' });
      // Parked, not applied: a truthiness mutant would skip the park
      // and issue monitor_apply_wallpaper for unreviewed bytes.
      expect(useAppStore.getState().pendingUntrustedApplication, label).toMatchObject({
        wallpaperId: appId, monitorId: mon, fingerprint: 'fp-truth48', expectedFingerprint: 'fp-truth48',
      });
      expect(calls().some(([cmd]) => cmd === 'monitor_apply_wallpaper'), label).toBe(false);
      expect(calls().filter(([cmd]) => cmd === 'application_fingerprint'), label).toHaveLength(1);
      useAppStore.getState().dismissUntrustedApplication();
      // Control twin: real boolean true applies (no park).
      invokeMock.mockImplementation(async (cmd: string) => {
        if (cmd === 'application_is_trusted') return true;
        if (cmd === 'monitors_list') return [{ monitorId: mon, userPaused: false, activeSource: { kind: 'workshop', wallpaperId: appId }, activeWallpaperId: appId }];
        return responses[cmd] ?? null;
      });
      await useAppStore.getState().applyMonitorSource(mon, { kind: 'workshop', wallpaperId: appId });
      expect(calls().some(([cmd]) => cmd === 'monitor_apply_wallpaper'), `${label} control`).toBe(true);
      expect(useAppStore.getState().pendingUntrustedApplication, `${label} control`).toBeNull();
    }
  });

  it('truthy-NONBOOLEAN application_is_trusted (probe gate + confirm gate): probe parks on 1; confirm records trust instead of shortcutting on "true"', async () => {
    // Probe gate: locally-unknown app, fingerprint readable, verdict 1.
    const probeId = 'workshop:trust48-probe';
    useAppStore.setState({
      monitors: [{ monitorId: 'M1', userPaused: false, activeSource: { kind: 'photo_api' } } as never],
      wallpapers: [],
      pendingUntrustedApplication: null,
    });
    invokeMock.mockImplementation(async (cmd: string) => {
      if (cmd === 'library_list_wallpapers') return [];
      if (cmd === 'application_fingerprint') return 'fp-probe48';
      if (cmd === 'application_is_trusted') return 1;
      return responses[cmd] ?? null;
    });
    await expect(useAppStore.getState().applyMonitorSource('M1', { kind: 'workshop', wallpaperId: probeId }))
      .rejects.toMatchObject({ name: 'CancelledError' });
    expect(useAppStore.getState().pendingUntrustedApplication).toMatchObject({
      wallpaperId: probeId, fingerprint: 'fp-probe48', probeParked: true,
    });
    expect(calls().some(([cmd]) => cmd === 'monitor_apply_wallpaper')).toBe(false);
    useAppStore.getState().dismissUntrustedApplication();

    // Confirm gate: seeded park; first verdict is the STRING "true"
    // (truthy, not ===true) — confirm must RECORD trust via
    // set_trusted, not take the already-trusted shortcut (which
    // would compare fingerprints and replay without recording).
    const appId = 'workshop:trust48-confirm';
    let recorded = false;
    useAppStore.setState({
      monitors: [{ monitorId: 'M1', userPaused: false, activeSource: { kind: 'photo_api' } } as never],
      wallpapers: [{ wallpaperId: appId, title: 'Confirm48 App', type: 'application', userProperties: {}, adjustments: {} } as never],
      pendingUntrustedApplication: {
        wallpaperId: appId, monitorId: 'M1', source: { kind: 'workshop', wallpaperId: appId },
        fingerprint: 'fp-confirm48', expectedFingerprint: 'fp-confirm48',
      } as never,
    });
    invokeMock.mockImplementation(async (cmd: string) => {
      if (cmd === 'application_is_trusted') return recorded ? true : 'true';
      if (cmd === 'application_fingerprint') return 'fp-confirm48';
      if (cmd === 'application_set_trusted') { recorded = true; return null; }
      if (cmd === 'monitors_list') return [{ monitorId: 'M1', userPaused: false, activeSource: { kind: 'workshop', wallpaperId: appId }, activeWallpaperId: appId }];
      return responses[cmd] ?? null;
    });
    invokeMock.mockClear();
    await useAppStore.getState().confirmApplicationTrust(appId);
    expect(calls().filter(([cmd]) => cmd === 'application_set_trusted')).toEqual([
      ['application_set_trusted', { wallpaperId: appId, expectedFingerprint: 'fp-confirm48' }],
    ]);
    expect(calls().some(([cmd]) => cmd === 'monitor_apply_wallpaper')).toBe(true);
    expect(useAppStore.getState().pendingUntrustedApplication).toBeNull();
  });

  it('whitespace fingerprint legs (store paths): known-park whitespace aborts before prompting; probe whitespace falls through to apply; confirm skips whitespace fields, all-whitespace refuses, shortcut whitespace falls through to set_trusted', async () => {
    // Known-local park: Rust-whitespace-only fingerprint (space+NBSP+
    // NEL+tab) is MISSING — abort BEFORE any park/apply.
    const appId = 'workshop:ws48-known';
    useAppStore.setState({
      monitors: [{ monitorId: 'M1', userPaused: false, activeSource: { kind: 'photo_api' } } as never],
      wallpapers: [{ wallpaperId: appId, title: 'Ws48 App', type: 'application', userProperties: {}, adjustments: {} } as never],
      pendingUntrustedApplication: null,
    });
    invokeMock.mockImplementation(async (cmd: string) => {
      if (cmd === 'application_is_trusted') return false;
      if (cmd === 'application_fingerprint') return ' \u00a0\u0085\t ';
      return responses[cmd] ?? null;
    });
    invokeMock.mockClear();
    await expect(useAppStore.getState().applyMonitorSource('M1', { kind: 'workshop', wallpaperId: appId }))
      .rejects.toThrow(/Could not read the current executable fingerprint/);
    expect(useAppStore.getState().pendingUntrustedApplication).toBeNull();
    expect(calls().some(([cmd]) => cmd === 'monitor_apply_wallpaper')).toBe(false);
    expect(calls().filter(([cmd]) => cmd === 'application_is_trusted')).toHaveLength(1);
    expect(calls().filter(([cmd]) => cmd === 'application_fingerprint')).toHaveLength(1);

    // Probe path: locally unknown, list miss (not failure),
    // whitespace fingerprint → no park, no trust check; the normal
    // apply proceeds so the backend surfaces its own verdict.
    const probeId = 'workshop:ws48-probe';
    useAppStore.setState({ wallpapers: [], pendingUntrustedApplication: null });
    invokeMock.mockImplementation(async (cmd: string) => {
      if (cmd === 'library_list_wallpapers') return [];
      if (cmd === 'application_fingerprint') return '   ';
      if (cmd === 'monitors_list') return [{ monitorId: 'M1', userPaused: false, activeSource: { kind: 'workshop', wallpaperId: probeId }, activeWallpaperId: probeId }];
      return responses[cmd] ?? null;
    });
    invokeMock.mockClear();
    await useAppStore.getState().applyMonitorSource('M1', { kind: 'workshop', wallpaperId: probeId });
    expect(calls().map(([cmd]) => cmd)).toEqual([
      'library_list_wallpapers', 'application_fingerprint', 'monitor_apply_wallpaper', 'monitors_list',
    ]);
    expect(useAppStore.getState().pendingUntrustedApplication).toBeNull();

    // Confirm: whitespace expected fields are SKIPPED in order; the
    // first Rust-non-blank field (fingerprintSha256) binds consent.
    const confId = 'workshop:ws48-confirm';
    let recorded48 = false;
    useAppStore.setState({
      wallpapers: [{ wallpaperId: confId, title: 'Ws48 Confirm', type: 'application', userProperties: {}, adjustments: {} } as never],
      pendingUntrustedApplication: {
        wallpaperId: confId, monitorId: 'M1', source: { kind: 'workshop', wallpaperId: confId },
        fingerprint: '\u0085', expectedFingerprint: '   ', fingerprintSha256: 'fp-sha48', sha256: 'fp-sha48',
      } as never,
    });
    invokeMock.mockImplementation(async (cmd: string) => {
      if (cmd === 'application_is_trusted') return recorded48;
      if (cmd === 'application_set_trusted') { recorded48 = true; return null; }
      if (cmd === 'monitors_list') return [{ monitorId: 'M1', userPaused: false, activeSource: { kind: 'workshop', wallpaperId: confId }, activeWallpaperId: confId }];
      return responses[cmd] ?? null;
    });
    invokeMock.mockClear();
    await useAppStore.getState().confirmApplicationTrust(confId);
    expect(calls().filter(([cmd]) => cmd === 'application_set_trusted')).toEqual([
      ['application_set_trusted', { wallpaperId: confId, expectedFingerprint: 'fp-sha48' }],
    ]);
    expect(useAppStore.getState().pendingUntrustedApplication).toBeNull();

    // Confirm: EVERY candidate whitespace-only → require-re-park
    // refusal (no set_trusted, slot cleared, no apply).
    const blankId = 'workshop:ws48-blank';
    useAppStore.setState({
      pendingUntrustedApplication: {
        wallpaperId: blankId, monitorId: 'M1', source: { kind: 'workshop', wallpaperId: blankId },
        fingerprint: ' ', expectedFingerprint: '\u00a0', fingerprintSha256: '', sha256: '\t',
      } as never,
    });
    invokeMock.mockImplementation(async (cmd: string) => {
      if (cmd === 'application_is_trusted') return false;
      if (cmd === 'application_set_trusted') throw new Error('set_trusted must not be reached with no captured fingerprint');
      return responses[cmd] ?? null;
    });
    invokeMock.mockClear();
    await expect(useAppStore.getState().confirmApplicationTrust(blankId))
      .rejects.toThrow(/No executable fingerprint was captured/);
    expect(calls().some(([cmd]) => cmd === 'application_set_trusted')).toBe(false);
    expect(calls().some(([cmd]) => cmd === 'monitor_apply_wallpaper')).toBe(false);
    expect(useAppStore.getState().pendingUntrustedApplication).toBeNull();

    // Confirm shortcut: trusted=true but current fingerprint reads
    // whitespace-only → reads as MISSING, so the shortcut falls
    // through to recording trust (set_trusted) instead of applying
    // on an unverifiable shortcut.
    const shortId = 'workshop:ws48-shortcut';
    useAppStore.setState({
      wallpapers: [{ wallpaperId: shortId, title: 'Ws48 Shortcut', type: 'application', userProperties: {}, adjustments: {} } as never],
      pendingUntrustedApplication: {
        wallpaperId: shortId, monitorId: 'M1', source: { kind: 'workshop', wallpaperId: shortId },
        fingerprint: 'fp-short48', expectedFingerprint: 'fp-short48',
      } as never,
    });
    invokeMock.mockImplementation(async (cmd: string) => {
      if (cmd === 'application_is_trusted') return true;
      if (cmd === 'application_fingerprint') return '  \u0085 ';
      if (cmd === 'application_set_trusted') return null;
      if (cmd === 'monitors_list') return [{ monitorId: 'M1', userPaused: false, activeSource: { kind: 'workshop', wallpaperId: shortId }, activeWallpaperId: shortId }];
      return responses[cmd] ?? null;
    });
    invokeMock.mockClear();
    await useAppStore.getState().confirmApplicationTrust(shortId);
    expect(calls().filter(([cmd]) => cmd === 'application_set_trusted')).toEqual([
      ['application_set_trusted', { wallpaperId: shortId, expectedFingerprint: 'fp-short48' }],
    ]);
    expect(calls().some(([cmd]) => cmd === 'monitor_apply_wallpaper')).toBe(true);
    expect(useAppStore.getState().pendingUntrustedApplication).toBeNull();
  });

  it('loadAll malformed photo/settings legs (full): null/array/string/number slices soft-fail in place (prior kept by identity, other slice lands, loaded settles)', async () => {
    const priorPhoto = { ...status, cachedBytes: 11148 };
    const priorSettings = { transitionType: 'crossfade', fpsCap: 30 } as never;
    for (const garbage of [null, [], 'not-a-status', 42]) {
      useAppStore.setState({ photoStatus: priorPhoto, settings: priorSettings, loaded: false, loadFailed: false });
      responses.photo_get_status = garbage as never;
      responses.settings_get = { transitionType: 'blur_dissolve', fpsCap: 61 };
      await expect(useAppStore.getState().refreshAll()).resolves.toBeUndefined();
      const s = useAppStore.getState();
      expect(s.loaded).toBe(true);
      expect(s.loadFailed).toBe(false);
      expect(s.photoStatus).toBe(priorPhoto);
      expect(s.settings).toMatchObject({ fpsCap: 61 });
    }
    for (const garbage of [null, [], 42]) {
      const landedPhoto = { ...status, cachedBytes: 22248 };
      useAppStore.setState({ photoStatus: null, settings: priorSettings, loaded: false, loadFailed: false });
      responses.photo_get_status = landedPhoto;
      responses.settings_get = garbage as never;
      await expect(useAppStore.getState().refreshAll()).resolves.toBeUndefined();
      const s = useAppStore.getState();
      expect(s.loaded).toBe(true);
      expect(s.settings).toBe(priorSettings);
      expect(s.photoStatus).toEqual(landedPhoto);
    }
    // Both malformed at once: both priors stand, the load still settles.
    useAppStore.setState({ photoStatus: priorPhoto, settings: priorSettings, loaded: false, loadFailed: false });
    responses.photo_get_status = null;
    responses.settings_get = 'garbage-settings' as never;
    await expect(useAppStore.getState().refreshAll()).resolves.toBeUndefined();
    expect(useAppStore.getState().photoStatus).toBe(priorPhoto);
    expect(useAppStore.getState().settings).toBe(priorSettings);
    expect(useAppStore.getState().loaded).toBe(true);
    delete responses.photo_get_status;
    delete responses.settings_get;
  });

  it('settings://changed malformed legs: null/array/string/number/null-event/throwing-payload never land/publish/queue; a later valid payload still lands', async () => {
    await useAppStore.getState().initAppListeners();
    const seed = { fpsCap: 30, transitionType: 'crossfade' } as never;
    useAppStore.setState({ settings: seed });
    const changed = listeners.get('settings://changed')!;
    for (const garbage of [null, [], 'not-settings', 42, undefined]) {
      expect(() => changed({ payload: garbage as never })).not.toThrow();
      expect(useAppStore.getState().settings).toBe(seed);
    }
    expect(() => changed(null as never)).not.toThrow();
    expect(useAppStore.getState().settings).toBe(seed);
    const hostileEvent: Record<string, unknown> = {};
    Object.defineProperty(hostileEvent, 'payload', {
      configurable: true,
      get() { throw new Error('settings payload getter exploded48'); },
    });
    expect(() => changed(hostileEvent as never)).not.toThrow();
    expect(useAppStore.getState().settings).toBe(seed);
    // No seq/published poisoning: the next VALID broadcast lands.
    changed({ payload: { fpsCap: 55, transitionType: 'crossfade' } as never });
    expect(useAppStore.getState().settings).toMatchObject({ fpsCap: 55 });

    // Mid-write: a malformed arrival must not QUEUE (guard precedes
    // queueing) — the write's single success read publishes, with no
    // consumption re-read for the garbage.
    useAppStore.setState({ settings: { fpsCap: 30 } as never });
    let releaseWrite!: () => void;
    const writeGate = new Promise<void>((resolve) => { releaseWrite = resolve; });
    invokeMock.mockImplementation(async (cmd: string) => {
      if (cmd === 'settings_update') { await writeGate; return null; }
      if (cmd === 'settings_get') return { fpsCap: 99 };
      return null;
    });
    invokeMock.mockClear();
    const write = useAppStore.getState().updateSettings({ fpsCap: 99 } as never);
    changed({ payload: null as never });
    changed({ payload: ['garbage'] as never });
    releaseWrite();
    await write;
    expect(useAppStore.getState().settings).toMatchObject({ fpsCap: 99 });
    expect(calls().map(([cmd]) => cmd)).toEqual(['settings_update', 'settings_get']);
  });

  it('isValidWallpaperList remaining site — applyPreset re-list: numeric-title/null/non-array re-lists reject with the malformed-list error, prior wallpapers untouched', async () => {
    const prior = [{ wallpaperId: 'workshop:1', title: 'Keep48', userProperties: { rain_speed: 0.1 }, adjustments: { volume: 1 } } as never];
    for (const payload of [
      [{ wallpaperId: 'workshop:1', title: 42 }],
      [null],
      [{ wallpaperId: 'workshop:1', title: 'Ok48' }, { wallpaperId: 42 }],
      { not: 'an-array' },
    ]) {
      useAppStore.setState({ wallpapers: prior, presetsByWallpaper: { 'workshop:1': [] } });
      invokeMock.mockImplementation(async (cmd: string) => {
        if (cmd === 'library_list_wallpapers') return payload;
        return responses[cmd] ?? null;
      });
      invokeMock.mockClear();
      await expect(useAppStore.getState().applyPreset('workshop:1', 'unknown48'))
        .rejects.toThrow('library_list_wallpapers returned a malformed wallpaper list');
      expect(useAppStore.getState().wallpapers).toEqual(prior);
      expect(calls().map(([cmd]) => cmd)).toEqual(['wallpaper_apply_preset', 'library_list_wallpapers']);
    }
  });

  it('isValidWallpaperList remaining site — applyMonitorSource fetch: malformed list is a FAILED fetch (probe decides: valid fingerprint parks probe-style with NO upsert; unreadable fingerprint aborts; trusted applies un-upserted)', async () => {
    const mon = 'M-fetch48';
    const seedLocalMiss = (_appId: string) => useAppStore.setState({
      monitors: [{ monitorId: mon, userPaused: false, activeSource: { kind: 'photo_api' } } as never],
      wallpapers: [],
      pendingUntrustedApplication: null,
    });
    // A — malformed list + readable fingerprint + untrusted → probe park.
    {
      const appId = 'workshop:fetch48-a';
      seedLocalMiss(appId);
      invokeMock.mockImplementation(async (cmd: string) => {
        if (cmd === 'library_list_wallpapers') return [{ wallpaperId: 42, title: 'Bad48' }];
        if (cmd === 'application_fingerprint') return 'fp-fetch48-a';
        if (cmd === 'application_is_trusted') return false;
        return responses[cmd] ?? null;
      });
      invokeMock.mockClear();
      await expect(useAppStore.getState().applyMonitorSource(mon, { kind: 'workshop', wallpaperId: appId }))
        .rejects.toMatchObject({ name: 'CancelledError' });
      expect(calls().map(([cmd]) => cmd)).toEqual([
        'library_list_wallpapers', 'application_fingerprint', 'application_is_trusted',
      ]);
      expect(useAppStore.getState().pendingUntrustedApplication).toMatchObject({
        wallpaperId: appId, fingerprint: 'fp-fetch48-a', probeParked: true,
      });
      // NOTHING was upserted from the malformed list.
      expect(useAppStore.getState().wallpapers).toEqual([]);
      useAppStore.getState().dismissUntrustedApplication();
    }
    // B — malformed list (non-array) + unreadable fingerprint →
    // abort like a failed fetch, never a blind apply.
    {
      const appId = 'workshop:fetch48-b';
      seedLocalMiss(appId);
      invokeMock.mockImplementation(async (cmd: string) => {
        if (cmd === 'library_list_wallpapers') return 'not-a-list';
        if (cmd === 'application_fingerprint') throw new Error('fp down48');
        return responses[cmd] ?? null;
      });
      invokeMock.mockClear();
      await expect(useAppStore.getState().applyMonitorSource(mon, { kind: 'workshop', wallpaperId: appId }))
        .rejects.toThrow(/Could not read the current executable fingerprint/);
      expect(useAppStore.getState().pendingUntrustedApplication).toBeNull();
      expect(calls().some(([cmd]) => cmd === 'monitor_apply_wallpaper')).toBe(false);
      expect(calls().some(([cmd]) => cmd === 'application_is_trusted')).toBe(false);
    }
    // C — malformed list + readable fingerprint + TRUSTED → applies,
    // still without upserting anything from the malformed list.
    {
      const appId = 'workshop:fetch48-c';
      seedLocalMiss(appId);
      invokeMock.mockImplementation(async (cmd: string) => {
        if (cmd === 'library_list_wallpapers') return [null];
        if (cmd === 'application_fingerprint') return 'fp-fetch48-c';
        if (cmd === 'application_is_trusted') return true;
        if (cmd === 'monitors_list') return [{ monitorId: mon, userPaused: false, activeSource: { kind: 'workshop', wallpaperId: appId }, activeWallpaperId: appId }];
        return responses[cmd] ?? null;
      });
      invokeMock.mockClear();
      await useAppStore.getState().applyMonitorSource(mon, { kind: 'workshop', wallpaperId: appId });
      expect(calls().filter(([cmd]) => cmd === 'monitor_apply_wallpaper')).toEqual([
        ['monitor_apply_wallpaper', { monitorId: mon, source: { kind: 'workshop', wallpaperId: appId } }],
      ]);
      expect(useAppStore.getState().pendingUntrustedApplication).toBeNull();
      expect(useAppStore.getState().wallpapers).toEqual([]);
    }
  });

  it('wallpaper://changed per-half guards: throwing albumSlug keeps the wallpaper half; throwing wallpaperId keeps the photo half (monitor/source lands in both, listener never throws)', async () => {
    await useAppStore.getState().initAppListeners();
    const priorPhoto = { id: 'photo-prior48', albumSlug: 'prior-album-48' } as never;
    useAppStore.setState({
      wallpapers: [{ wallpaperId: 'workshop:keep48', title: 'Keep48', userProperties: {}, adjustments: {} } as never],
      monitors: [{ monitorId: 'M1', userPaused: false, activeSource: { kind: 'photo_api' }, activeWallpaperId: null } as never],
      photoStatus: { ...status, currentPhotoByMonitor: { M1: priorPhoto } },
    });
    const changed = listeners.get('wallpaper://changed')!;
    // A — valid wallpaper fields, THROWING albumSlug: wallpaper half
    // upserts; photo half degrades to null (never the prior photo).
    {
      const itemA: Record<string, unknown> = { wallpaperId: 'workshop:half48-a', title: 'Half48 A', type: 'video' };
      Object.defineProperty(itemA, 'albumSlug', {
        configurable: true, enumerable: true,
        get() { throw new Error('albumSlug getter exploded48a'); },
      });
      expect(() => changed({
        payload: {
          monitorId: 'M1',
          source: { kind: 'workshop', wallpaperId: 'workshop:half48-a' },
          currentItem: itemA,
          transitionUsed: 'crossfade',
        } as never,
      })).not.toThrow();
      const s = useAppStore.getState();
      expect(s.monitors[0].activeSource).toEqual({ kind: 'workshop', wallpaperId: 'workshop:half48-a' });
      expect(s.wallpapers.find((w) => w.wallpaperId === 'workshop:half48-a')?.title).toBe('Half48 A');
      expect(s.photoStatus!.currentPhotoByMonitor.M1).toBeNull();
    }
    // B — THROWING wallpaperId, valid albumSlug: wallpaper half is
    // "no item" (no upsert, activeWallpaperId null); photo half
    // lands the very currentItem; monitor/source still lands.
    {
      const itemB: Record<string, unknown> = { title: 'Half48 B', type: 'photo', albumSlug: 'half-album-48' };
      Object.defineProperty(itemB, 'wallpaperId', {
        configurable: true, enumerable: true,
        get() { throw new Error('wallpaperId getter exploded48b'); },
      });
      const beforeIds = useAppStore.getState().wallpapers.map((w) => w.wallpaperId);
      expect(() => changed({
        payload: {
          monitorId: 'M1',
          source: { kind: 'workshop', wallpaperId: 'workshop:half48-b' },
          currentItem: itemB,
          transitionUsed: 'crossfade',
        } as never,
      })).not.toThrow();
      const s = useAppStore.getState();
      expect(s.monitors[0].activeSource).toEqual({ kind: 'workshop', wallpaperId: 'workshop:half48-b' });
      expect(s.monitors[0].activeWallpaperId).toBeNull();
      expect(s.wallpapers.map((w) => w.wallpaperId)).toEqual(beforeIds);
      // Round-55: photo half lands the arrival snapshot COPY (plain fields
      // captured at arrival), not the raw payload object.
      const landedPhoto = s.photoStatus!.currentPhotoByMonitor.M1 as unknown as Record<string, unknown>;
      expect(Object.is(landedPhoto, itemB)).toBe(false);
      expect(landedPhoto.title).toBe('Half48 B');
      expect(landedPhoto.albumSlug).toBe('half-album-48');
    }
  });

  it('wallpaper://diagnostics malformed payload legs: every garbage shape drops BEFORE any arrival record (gated-load prune witness); non-string message elements land verbatim', async () => {
    await useAppStore.getState().initAppListeners();
    useAppStore.setState({ diagnosticsByWallpaper: { 'workshop:1': ['keep48'] } });
    const diagnostics = listeners.get('wallpaper://diagnostics')!;
    const throwingMessages: Record<string, unknown> = { wallpaperId: 'workshop:1' };
    Object.defineProperty(throwingMessages, 'messages', {
      configurable: true, enumerable: true,
      get() { throw new Error('messages getter exploded48'); },
    });
    const throwingWid: Record<string, unknown> = { messages: ['x'] };
    Object.defineProperty(throwingWid, 'wallpaperId', {
      configurable: true, enumerable: true,
      get() { throw new Error('diagnostics wid getter exploded48'); },
    });
    const garbageEvents: unknown[] = [
      null,
      { payload: null },
      { payload: [] },
      { payload: { wallpaperId: 42, messages: ['x'] } },
      { payload: { wallpaperId: '', messages: ['x'] } },
      { payload: { wallpaperId: 'workshop:1' } },
      { payload: { wallpaperId: 'workshop:1', messages: 'not-array' } },
      { payload: throwingMessages },
      { payload: throwingWid },
    ];
    for (const evt of garbageEvents) {
      expect(() => diagnostics(evt as never)).not.toThrow();
      expect(useAppStore.getState().diagnosticsByWallpaper).toEqual({ 'workshop:1': ['keep48'] });
    }
    // Element types are NOT validated: the list is copied verbatim.
    diagnostics({ payload: { wallpaperId: 'workshop:1', messages: [42, null] } as never });
    expect(useAppStore.getState().diagnosticsByWallpaper['workshop:1']).toEqual([42, null]);

    // Arrival witness: a malformed event DURING a gated load must not
    // record an arrival for its id — the landing still prunes it.
    // The valid twin DOES record and survives the same prune.
    const runGatedPhase = async (fire: () => void, kept: boolean) => {
      useAppStore.setState({
        diagnosticsByWallpaper: { 'workshop:gone48': ['stale48'] },
        wallpapers: [{ wallpaperId: 'workshop:keep48', title: 'Keep48', userProperties: {}, adjustments: {} } as never],
      });
      let releasePhoto!: (value: unknown) => void;
      const photoGate = new Promise<unknown>((resolve) => { releasePhoto = resolve; });
      invokeMock.mockImplementation(async (cmd: string) => {
        if (cmd === 'photo_get_status') return photoGate;
        if (cmd === 'library_list_wallpapers') return [];
        return responses[cmd] ?? null;
      });
      invokeMock.mockClear();
      const loading = useAppStore.getState().refreshAll({ light: true });
      await vi.waitFor(() => expect(calls().some(([cmd]) => cmd === 'photo_get_status')).toBe(true));
      fire();
      releasePhoto({ ...status });
      await loading;
      if (kept) {
        expect(useAppStore.getState().diagnosticsByWallpaper['workshop:gone48']).toEqual(['arrived48']);
      } else {
        expect(useAppStore.getState().diagnosticsByWallpaper).toEqual({});
      }
    };
    await runGatedPhase(() => {
      diagnostics({ payload: { wallpaperId: 'workshop:gone48', messages: 'not-array' } as never });
    }, false);
    await runGatedPhase(() => {
      diagnostics({ payload: { wallpaperId: 'workshop:gone48', messages: ['arrived48'] } });
    }, true);
  });
});

describe('round-49 #91 store legs', () => {
  it('currentWallpaperForMonitor per-half legs (direct import): throwing activeWallpaperId keeps the photo half; throwing monitorId keeps the wallpaper half; throwing source kind / throwing entry id / throwing photo map each degrade only their half', () => {
    const photo = { id: 'photo-49', albumSlug: 'album-49' } as never;
    const photoStatus = { ...status, currentPhotoByMonitor: { M1: photo } } as never;
    const goodWallpaper = { wallpaperId: 'w-good49', title: 'Good49', type: 'video' } as never;
    const wallpapers = [goodWallpaper] as never;
    // Control: both halves resolve independently.
    expect(currentWallpaperForMonitor(
      { monitorId: 'M1', activeWallpaperId: 'w-good49', activeSource: { kind: 'workshop', wallpaperId: 'w-good49' } } as never,
      wallpapers, photoStatus,
    )).toEqual({ wallpaper: goodWallpaper, photo: undefined });
    expect(currentWallpaperForMonitor(
      { monitorId: 'M1', activeWallpaperId: null, activeSource: { kind: 'photo_api' } } as never,
      wallpapers, photoStatus,
    ).photo).toBe(photo);
    // A — throwing activeWallpaperId: wallpaper half lost, PHOTO half lands.
    {
      const monitor: Record<string, unknown> = { monitorId: 'M1', activeSource: { kind: 'photo_api' } };
      Object.defineProperty(monitor, 'activeWallpaperId', { configurable: true, get() { throw new Error('activeWallpaperId exploded49'); } });
      const resolved = currentWallpaperForMonitor(monitor as never, wallpapers, photoStatus);
      expect(resolved.wallpaper).toBeUndefined();
      expect(resolved.photo).toBe(photo);
    }
    // B — throwing monitorId: PHOTO half lost, wallpaper half lands.
    {
      const monitor: Record<string, unknown> = { activeWallpaperId: 'w-good49', activeSource: { kind: 'photo_api' } };
      Object.defineProperty(monitor, 'monitorId', { configurable: true, get() { throw new Error('monitorId exploded49'); } });
      const resolved = currentWallpaperForMonitor(monitor as never, wallpapers, photoStatus);
      expect(resolved.wallpaper).toBe(goodWallpaper);
      expect(resolved.photo).toBeUndefined();
    }
    // C — throwing activeSource getter: photo half lost, wallpaper lands.
    {
      const monitor: Record<string, unknown> = { monitorId: 'M1', activeWallpaperId: 'w-good49' };
      Object.defineProperty(monitor, 'activeSource', { configurable: true, get() { throw new Error('activeSource exploded49'); } });
      const resolved = currentWallpaperForMonitor(monitor as never, wallpapers, photoStatus);
      expect(resolved.wallpaper).toBe(goodWallpaper);
      expect(resolved.photo).toBeUndefined();
    }
    // D — throwing wallpaperId entry AHEAD of the good entry: the find
    // skips it per-entry and still resolves the good wallpaper.
    {
      const throwingEntry: Record<string, unknown> = { title: 'Boom49' };
      Object.defineProperty(throwingEntry, 'wallpaperId', { configurable: true, get() { throw new Error('entry wallpaperId exploded49'); } });
      const resolved = currentWallpaperForMonitor(
        { monitorId: 'M1', activeWallpaperId: 'w-good49', activeSource: { kind: 'workshop', wallpaperId: 'w-good49' } } as never,
        [throwingEntry, goodWallpaper] as never, photoStatus,
      );
      expect(resolved.wallpaper).toBe(goodWallpaper);
    }
    // E — throwing currentPhotoByMonitor read: photo lost, wallpaper lands.
    {
      const hostileStatus: Record<string, unknown> = { ...status };
      Object.defineProperty(hostileStatus, 'currentPhotoByMonitor', { configurable: true, get() { throw new Error('photo map exploded49'); } });
      const resolved = currentWallpaperForMonitor(
        { monitorId: 'M1', activeWallpaperId: null, activeSource: { kind: 'photo_api' } } as never,
        wallpapers, hostileStatus as never,
      );
      expect(resolved.photo).toBeUndefined();
      const withWallpaper = currentWallpaperForMonitor(
        { monitorId: 'M1', activeWallpaperId: 'w-good49', activeSource: { kind: 'workshop', wallpaperId: 'w-good49' } } as never,
        wallpapers, hostileStatus as never,
      );
      expect(withWallpaper.wallpaper).toBe(goodWallpaper);
    }
    // F — undefined monitor / null photoStatus: both halves undefined, no throw.
    expect(currentWallpaperForMonitor(undefined, wallpapers, photoStatus)).toEqual({ wallpaper: undefined, photo: undefined });
    expect(currentWallpaperForMonitor(
      { monitorId: 'M1', activeWallpaperId: null, activeSource: { kind: 'photo_api' } } as never,
      wallpapers, null,
    ).photo).toBeUndefined();
    // G — workshop/'none' sources suppress the photo half even with an entry.
    for (const kind of ['workshop', 'none'] as const) {
      const resolved = currentWallpaperForMonitor(
        { monitorId: 'M1', activeWallpaperId: null, activeSource: { kind } } as never,
        wallpapers, photoStatus,
      );
      expect(resolved.photo, kind).toBeUndefined();
    }
  });

  it('steam_account RESOLVED-malformed (42/{}/true) at all 3 landings: prior account kept (refreshAll slice, QR login resolution, credentials resolution), sign-in surface still settles, valid string control lands', async () => {
    const landedShow = { ...status, cachedBytes: 494949 };
    // Landing 1 — refreshAll's steam_account slice.
    for (const garbage of [42, {}, true] as const) {
      useAppStore.setState({ steamAccount: 'prior-user49', loaded: false, loadFailed: false });
      responses.steam_account = garbage as never;
      responses.photo_get_status = landedShow;
      await expect(useAppStore.getState().refreshAll()).resolves.toBeUndefined();
      const s = useAppStore.getState();
      expect(s.steamAccount, String(garbage)).toBe('prior-user49'); // never the malformed value
      expect(s.loaded).toBe(true);
      expect(s.photoStatus?.cachedBytes).toBe(494949); // other slices still land
      delete responses.steam_account;
      delete responses.photo_get_status;
    }
    // Control: a string resolution DOES land at landing 1.
    useAppStore.setState({ steamAccount: 'prior-user49' });
    responses.steam_account = 'landed-user49';
    await useAppStore.getState().refreshAll();
    expect(useAppStore.getState().steamAccount).toBe('landed-user49');
    delete responses.steam_account;
    // Landing 2 — QR login resolution.
    for (const garbage of [42, {}, true] as const) {
      useAppStore.setState({ steamAccount: 'prior-user49', steamSigningIn: false, authModalOpen: false, steamAuthError: 'stale-error49' });
      invokeMock.mockImplementation(async (cmd: string) => {
        if (cmd === 'steam_login_qr') return garbage;
        return responses[cmd] ?? null;
      });
      await useAppStore.getState().startSteamQrLogin();
      const s = useAppStore.getState();
      expect(s.steamAccount, `qr ${String(garbage)}`).toBe('prior-user49');
      expect(s.steamSigningIn, `qr ${String(garbage)}`).toBe(false);
      expect(s.authModalOpen, `qr ${String(garbage)}`).toBe(false);
      expect(s.steamAuthError, `qr ${String(garbage)}`).toBeNull();
    }
    // Landing 3 — credentials resolution.
    for (const garbage of [42, {}, true] as const) {
      useAppStore.setState({ steamAccount: 'prior-user49', steamSigningIn: false, authModalOpen: false, steamAuthError: 'stale-error49' });
      invokeMock.mockImplementation(async (cmd: string) => {
        if (cmd === 'steam_login_credentials') return garbage;
        return responses[cmd] ?? null;
      });
      await useAppStore.getState().submitSteamCredentials('ian49', 'pw49');
      const s = useAppStore.getState();
      expect(s.steamAccount, `creds ${String(garbage)}`).toBe('prior-user49');
      expect(s.steamSigningIn, `creds ${String(garbage)}`).toBe(false);
      expect(s.authModalOpen, `creds ${String(garbage)}`).toBe(false);
      expect(s.steamAuthError, `creds ${String(garbage)}`).toBeNull();
    }
    // Controls: string resolutions land at landings 2+3.
    useAppStore.setState({ steamAccount: 'prior-user49' });
    invokeMock.mockImplementation(async (cmd: string) => {
      if (cmd === 'steam_login_qr') return 'qr-user49';
      return responses[cmd] ?? null;
    });
    await useAppStore.getState().startSteamQrLogin();
    expect(useAppStore.getState().steamAccount).toBe('qr-user49');
    useAppStore.setState({ steamAccount: 'prior-user49' });
    invokeMock.mockImplementation(async (cmd: string) => {
      if (cmd === 'steam_login_credentials') return 'creds-user49';
      return responses[cmd] ?? null;
    });
    await useAppStore.getState().submitSteamCredentials('ian49', 'pw49');
    expect(useAppStore.getState().steamAccount).toBe('creds-user49');
  });

  it('migration shape-throw retry legs: slug validation passes but the snapshot capture throws (displayName / isEnabled) — MIGRATED_KEY unset, legacy keys kept, no add calls; after heal the retry migrates and writes the flag', async () => {
    const LEGACY_ALBUMS = 'truongpaper.savedAlbums';
    const LEGACY_PRESETS = 'truongpaper.presets';
    const MIGRATED = 'truongpaper.backendListsMigrated';
    const legacy = { albumSlug: 'shape-throw-legacy49', displayName: 'Shape Legacy49', albumUrl: '', isEnabled: true, addedAt: 1 };
    const runShapeThrowPhase = async (field: 'displayName' | 'isEnabled') => {
      localStorage.clear();
      localStorage.setItem(LEGACY_ALBUMS, JSON.stringify([legacy]));
      localStorage.setItem(LEGACY_PRESETS, JSON.stringify([{ presetId: 'p-stale49' }]));
      expect(localStorage.getItem(MIGRATED)).toBeNull();
      const hostileBackendAlbum: Record<string, unknown> = {
        albumSlug: 'backend-hostile49', albumUrl: '', addedAt: 2,
      };
      Object.defineProperty(hostileBackendAlbum, field, {
        configurable: true, enumerable: true,
        get() { throw new Error(`${field} snapshot getter exploded49`); },
      });
      // Slug readable => isValidAlbumList passes (validation reads only
      // the slug); the migration snapshot reads displayName+isEnabled
      // and throws => distinguished shape-throw (retryable).
      responses.photo_list_albums = [hostileBackendAlbum as never];
      invokeMock.mockClear();
      await useAppStore.getState().refreshAll();
      // Let the fire-and-forget migration settle.
      await new Promise((r) => setTimeout(r, 0));
      await new Promise((r) => setTimeout(r, 0));
      expect(localStorage.getItem(MIGRATED), field).toBeNull();
      expect(localStorage.getItem(LEGACY_ALBUMS), field).not.toBeNull();
      expect(localStorage.getItem(LEGACY_PRESETS), field).not.toBeNull();
      expect(calls().some(([cmd]) => cmd === 'photo_add_album'), field).toBe(false);
      // Heal the hostile field and relaunch: migration runs, flag written,
      // legacy keys removed.
      Object.defineProperty(hostileBackendAlbum, field, {
        configurable: true, enumerable: true, writable: true,
        value: field === 'displayName' ? 'Hostile49' : true,
      });
      if (field === 'displayName') hostileBackendAlbum.isEnabled = true;
      else hostileBackendAlbum.displayName = 'Hostile49';
      responses.photo_list_albums = [hostileBackendAlbum as never];
      invokeMock.mockClear();
      await useAppStore.getState().refreshAll();
      await vi.waitFor(() => expect(localStorage.getItem(MIGRATED)).toBe('true'));
      expect(localStorage.getItem(LEGACY_ALBUMS)).toBeNull();
      expect(localStorage.getItem(LEGACY_PRESETS)).toBeNull();
      expect(calls()).toContainEqual(['photo_add_album', { urlOrSlug: 'shape-throw-legacy49', displayName: 'Shape Legacy49' }]);
      delete responses.photo_list_albums;
    };
    await runShapeThrowPhase('displayName');
    await runShapeThrowPhase('isEnabled');
  });

  it('snapshotValidWallpaperList throwing-sibling semantics: a throwing NON-id/title field is DROPPED from the sanitized copy (list valid, lands); a throwing title/id fails the WHOLE list (prior kept) — full + light loads', async () => {
    const prior = [{ wallpaperId: 'w-prior49', title: 'Prior49', userProperties: {}, adjustments: {} } as never];
    const makeThrowingFieldEntry = (field: string) => {
      const entry: Record<string, unknown> = { wallpaperId: 'w-sib49', title: 'Sibling49', userProperties: { rain: 1 }, adjustments: {} };
      Object.defineProperty(entry, field, {
        configurable: true, enumerable: true,
        get() { throw new Error(`${field} sibling getter exploded49`); },
      });
      return entry;
    };
    // Full load — throwing `type` sibling: dropped, list lands sanitized.
    {
      useAppStore.setState({ wallpapers: prior, loaded: false, loadFailed: false });
      responses.library_list_wallpapers = [makeThrowingFieldEntry('type')];
      await useAppStore.getState().refreshAll();
      const landed = useAppStore.getState().wallpapers.find((w) => w.wallpaperId === 'w-sib49') as unknown as Record<string, unknown>;
      expect(landed, 'full sibling lands').toBeTruthy();
      expect(landed.title).toBe('Sibling49');
      expect('type' in landed).toBe(false); // unreadable field dropped from the copy
      expect(landed.userProperties).toEqual({ rain: 1 });
      delete responses.library_list_wallpapers;
    }
    // Full load — throwing TITLE: whole-payload fail, prior kept by identity.
    {
      useAppStore.setState({ wallpapers: prior, loaded: false, loadFailed: false });
      responses.library_list_wallpapers = [makeThrowingFieldEntry('title')];
      await useAppStore.getState().refreshAll();
      expect(useAppStore.getState().wallpapers).toBe(prior);
      expect(useAppStore.getState().loaded).toBe(true);
      delete responses.library_list_wallpapers;
    }
    // Light load — throwing sibling `bytes` field: dropped, list lands.
    {
      useAppStore.setState({ wallpapers: prior });
      responses.library_list_wallpapers = [makeThrowingFieldEntry('bytes')];
      await useAppStore.getState().refreshAll({ light: true });
      const landed = useAppStore.getState().wallpapers.find((w) => w.wallpaperId === 'w-sib49') as unknown as Record<string, unknown>;
      expect(landed, 'light sibling lands').toBeTruthy();
      expect('bytes' in landed).toBe(false);
      delete responses.library_list_wallpapers;
    }
    // Light load — throwing wallpaperId on the SECOND entry: whole list
    // fails (whole-payload rule), prior kept, good first entry never lands.
    {
      useAppStore.setState({ wallpapers: prior });
      const badId: Record<string, unknown> = { title: 'Bad49' };
      Object.defineProperty(badId, 'wallpaperId', {
        configurable: true, enumerable: true,
        get() { throw new Error('wallpaperId sibling exploded49'); },
      });
      responses.library_list_wallpapers = [{ wallpaperId: 'w-first49', title: 'First49' }, badId];
      await useAppStore.getState().refreshAll({ light: true });
      expect(useAppStore.getState().wallpapers).toBe(prior);
      delete responses.library_list_wallpapers;
    }
  });

  it('wallpaper://changed deferred-flush snapshot identity/throw-at-flush: the flush lands the CAPTURE-TIME snapshot copy (id/title/fields), never re-reading the mutated/throwing source object', async () => {
    await useAppStore.getState().initAppListeners();
    const target = 'workshop:changed-snap49';
    useAppStore.setState({
      wallpapers: [
        { wallpaperId: target, title: 'Original49', type: 'scene', userProperties: {}, adjustments: {} } as never,
        { wallpaperId: 'workshop:other49', title: 'Other49', userProperties: {}, adjustments: {} } as never,
      ],
      monitors: [{ monitorId: 'M1', userPaused: false, activeSource: { kind: 'workshop', wallpaperId: target }, activeWallpaperId: target } as never],
      playlists: [],
    });
    let rejectDelete!: (error: Error) => void;
    const deleteGate = new Promise<never>((_resolve, reject) => { rejectDelete = reject; });
    invokeMock.mockImplementation(async (cmd: string) => {
      if (cmd === 'library_delete_wallpaper') return deleteGate;
      if (cmd === 'library_list_wallpapers') {
        return [{ wallpaperId: 'workshop:other49', title: 'Other49' }, null];
      }
      return responses[cmd] ?? null;
    });
    invokeMock.mockClear();
    const deleting = useAppStore.getState().deleteWallpaper(target);
    await vi.waitFor(() => expect(invokeMock.mock.calls.some(([cmd]) => cmd === 'library_delete_wallpaper')).toBe(true));
    const sourceItem: Record<string, unknown> = {
      wallpaperId: target, title: 'DeferredSnap49', type: 'video', extra49: 'at-capture',
    };
    listeners.get('wallpaper://changed')!({
      payload: {
        monitorId: 'M1',
        source: { kind: 'workshop', wallpaperId: target },
        currentItem: sourceItem,
        transitionUsed: 'crossfade',
      } as never,
    });
    // Mutate + poison the source AFTER capture: a flush re-reading it
    // would see the new field value or throw on id/title.
    sourceItem.extra49 = 'after-capture';
    sourceItem.type = 'scene';
    for (const field of ['wallpaperId', 'title'] as const) {
      Object.defineProperty(sourceItem, field, {
        configurable: true, enumerable: true,
        get() { throw new Error(`${field} flush-time getter exploded49`); },
      });
    }
    expect(useAppStore.getState().wallpapers.find((w) => w.wallpaperId === target)?.title).toBe('Original49'); // deferred, not yet flushed
    rejectDelete(new Error('delete exploded49'));
    await expect(deleting).rejects.toThrow('delete exploded49');
    const landed = useAppStore.getState().wallpapers.find((w) => w.wallpaperId === target) as unknown as Record<string, unknown>;
    // The CAPTURE-TIME snapshot landed: id/title/fields from capture,
    // and the stored row is the snapshot COPY, never the source object.
    expect(landed).toBeTruthy();
    expect(landed.title).toBe('DeferredSnap49');
    expect(landed.type).toBe('video');
    expect(landed.extra49).toBe('at-capture');
    expect(Object.is(landed, sourceItem)).toBe(false);
  });

  it('dismiss-replace re-seeded token NOT settled: the replace fallback drops the ask entry unreadably, a subscriber re-seeds the SAME entry during the replace notification — the dropped-settle pass must protect it (ask stays pending, answerable afterwards)', async () => {
    useFeedback.setState({ toasts: [], confirm: null, confirmQueue: [] });
    const asked = useFeedback.getState().ask({ title: 'Replace49?', confirmLabel: 'Yes49' });
    let settledWith: boolean | null = null;
    void asked.then((v) => { settledWith = v; });
    const droppedEntry = useFeedback.getState().confirm!;
    expect(droppedEntry).toBeTruthy();
    const targetId = useFeedback.getState().push({ tone: 'success', message: 'target49' });
    const keepId = useFeedback.getState().push({ tone: 'success', message: 'keep49' });
    // Poisoned live state: a fresh copy installed replace-mode, then its
    // `confirm` field made an enumerable THROWING getter directly on the
    // live object (no notification for the mutation itself). Every merge
    // dismiss attempts then throws during Object.assign, exhausting the
    // guarded + force attempts into the replace fallback, whose field
    // read of `confirm` defaults to null and DROPS the live ask entry.
    const poisoned = { ...useFeedback.getState() };
    useFeedback.setState(poisoned, true);
    Object.defineProperty(useFeedback.getState(), 'confirm', {
      configurable: true, enumerable: true,
      get() { throw new Error('confirm getter exploded49'); },
    });
    let reseeded = false;
    const unsubscribe = useFeedback.subscribe((state) => {
      if (reseeded) return;
      let toasts: unknown;
      try { toasts = state.toasts; } catch { return; }
      if (!Array.isArray(toasts)) return;
      const ids = (toasts as Array<{ id?: unknown }>).map((t) => t?.id);
      if (!ids.includes(targetId) && ids.includes(keepId)) {
        reseeded = true;
        useFeedback.setState({ confirm: droppedEntry });
      }
    });
    try {
      useFeedback.getState().dismiss(targetId);
      expect(reseeded).toBe(true);
      expect(useFeedback.getState().toasts.map((t) => t.id)).toEqual([keepId]);
      await Promise.resolve();
      await Promise.resolve();
      // Re-seeded token protected: still pending, entry present.
      expect(settledWith).toBeNull();
      expect(useFeedback.getState().confirm).toBe(droppedEntry);
      // And still answerable through the real action.
      useFeedback.getState().answer(false, droppedEntry.id);
      await expect(asked).resolves.toBe(false);
    } finally {
      unsubscribe();
    }
  });
});

describe('round-50 #91 store legs', () => {
  it('deferred re-add flush: a property/adjustments write SCHEDULED after the changed capture and SETTLED during the delete flight (no longer pending) still wins — the flush must skip the raw upsert (schedule-generation, not pending-only)', async () => {
    await useAppStore.getState().initAppListeners();
    const target = 'workshop:flush-settled50';
    useAppStore.setState({
      wallpapers: [
        { wallpaperId: target, title: 'Original50', type: 'scene', userProperties: { rain_speed: 0.1 }, adjustments: { volume: 0.9 } } as never,
        { wallpaperId: 'workshop:other50', title: 'Other50', userProperties: {}, adjustments: {} } as never,
      ],
      monitors: [{ monitorId: 'M1', userPaused: false, activeSource: { kind: 'workshop', wallpaperId: target }, activeWallpaperId: target } as never],
      playlists: [],
    });
    let rejectDelete!: (error: Error) => void;
    const deleteGate = new Promise<never>((_resolve, reject) => { rejectDelete = reject; });
    invokeMock.mockImplementation(async (cmd: string) => {
      if (cmd === 'library_delete_wallpaper') return deleteGate;
      if (cmd === 'library_list_wallpapers') {
        return [{ wallpaperId: 'workshop:other50', title: 'Other50' }, null];
      }
      return responses[cmd] ?? null;
    });
    invokeMock.mockClear();
    const deleting = useAppStore.getState().deleteWallpaper(target);
    await vi.waitFor(() => expect(invokeMock.mock.calls.some(([cmd]) => cmd === 'library_delete_wallpaper')).toBe(true));
    // Deferred changed capture: pending sets + schedule generation are
    // captured NOW, before any mock write exists.
    listeners.get('wallpaper://changed')!({
      payload: {
        monitorId: 'M1',
        source: { kind: 'workshop', wallpaperId: target },
        currentItem: {
          wallpaperId: target, title: 'Deferred50', type: 'video',
          userProperties: { rain_speed: 0 }, adjustments: { volume: 0.1 },
        },
        transitionUsed: 'crossfade',
      } as never,
    });
    expect(useAppStore.getState().wallpapers.find((w) => w.wallpaperId === target)?.title).toBe('Original50'); // deferred, not flushed
    // Schedule BOTH writes after the capture and let them fully SETTLE
    // (debounce fired, backend writes landed, nothing pending) while the
    // delete invoke is still gated. A flush keying only on
    // `hasPendingWrites` would miss them and upsert the stale payload.
    const localAdjustments = {
      volume: 0.42, muted: true, audioSensitivity: 1, playbackSpeed: 1, fitMode: 'fill',
      zoom: 1, offsetX: 0, offsetY: 0, brightness: 0, contrast: 1, saturation: 1, hueShift: 0,
    };
    await Promise.all([
      useAppStore.getState().updateWallpaperProperty(target, 'rain_speed', 9.9),
      useAppStore.getState().updateWallpaperAdjustments(target, localAdjustments as never),
    ]);
    expect(invokeMock.mock.calls.some(([cmd]) => cmd === 'monitor_update_property')).toBe(true);
    expect(invokeMock.mock.calls.some(([cmd]) => cmd === 'monitor_update_adjustments')).toBe(true);
    const settledLocal = useAppStore.getState().wallpapers.find((w) => w.wallpaperId === target)!;
    expect(settledLocal.title).toBe('Original50');
    expect(settledLocal.userProperties).toEqual({ rain_speed: 9.9 });
    // Delete fails; the malformed re-list flushes the deferred re-add in
    // the finally. The settled-during-flight writes must make the flush
    // skip the raw upsert entirely (title stays local, NOT 'Deferred50').
    rejectDelete(new Error('delete exploded50'));
    await expect(deleting).rejects.toThrow('delete exploded50');
    const landed = useAppStore.getState().wallpapers.find((w) => w.wallpaperId === target)!;
    expect(landed.title).toBe('Original50');
    expect(landed.type).toBe('scene');
    expect(landed.userProperties).toEqual({ rain_speed: 9.9 });
    expect(landed.adjustments).toEqual(localAdjustments);
  });

  it('snapshotValidMonitors (full + light): throwing volume/userPaused/policyState each soft-fail ONLY the monitors slice (prior kept BY IDENTITY, policy/selection prior, load resolves, wallpapers land); a throwing SIBLING field is dropped and the sanitized copy lands; per-read-varying critical getters are captured ONCE (first reads land + seed, read counts exactly 1)', async () => {
    const priorMonitors = [
      { monitorId: 'M-prior50', volume: 0.5, userPaused: true, policyState: 'prior-policy50', activeSource: { kind: 'photo_api' } },
    ] as never[];
    const priorPolicy = { 'M-prior50': 'prior-policy50' };
    const seedPrior = () => {
      useAppStore.setState({
        monitors: priorMonitors as never,
        policyStateByMonitor: priorPolicy as never,
        selectedMonitorId: 'M-prior50',
        wallpapers: [],
        loaded: false,
        loadFailed: false,
      });
    };
    const throwingEntry = (field: string) => {
      const entry: Record<string, unknown> = {
        monitorId: 'M-host50', volume: 0.4, userPaused: false, policyState: 'live50',
        activeSource: { kind: 'workshop', wallpaperId: 'workshop:1' },
      };
      Object.defineProperty(entry, field, {
        configurable: true, enumerable: true,
        get() { throw new Error(`${field} monitor getter exploded50`); },
      });
      return entry;
    };
    for (const light of [false, true] as const) {
      for (const field of ['volume', 'userPaused', 'policyState']) {
        seedPrior();
        responses.monitors_list = [throwingEntry(field)];
        responses.library_list_wallpapers = [{ wallpaperId: 'workshop:land50', title: 'Land50', userProperties: {}, adjustments: {} }];
        await useAppStore.getState().refreshAll(light ? { light: true } : {});
        const mode = light ? 'light' : 'full';
        expect(useAppStore.getState().monitors, `${mode} throwing ${field}: prior monitors kept by identity`).toBe(priorMonitors);
        expect(useAppStore.getState().policyStateByMonitor, `${mode} throwing ${field}: prior policy kept`).toBe(priorPolicy);
        expect(useAppStore.getState().selectedMonitorId).toBe('M-prior50');
        expect(useAppStore.getState().loaded).toBe(true);
        expect(useAppStore.getState().wallpapers.some((w) => w.wallpaperId === 'workshop:land50'), `${mode} throwing ${field}: wallpaper slice still lands`).toBe(true);
        delete responses.monitors_list;
        delete responses.library_list_wallpapers;
      }
      // Throwing NON-critical sibling: dropped from the sanitized copy,
      // the rest of the entry (incl. policy seed) lands.
      seedPrior();
      responses.monitors_list = [throwingEntry('displayName')];
      await useAppStore.getState().refreshAll(light ? { light: true } : {});
      const sibMode = light ? 'light' : 'full';
      const sibLanded = useAppStore.getState().monitors.find((m) => m.monitorId === 'M-host50') as unknown as Record<string, unknown> | undefined;
      expect(sibLanded, `${sibMode} throwing sibling: entry lands sanitized`).toBeTruthy();
      expect(sibLanded!.volume).toBe(0.4);
      expect('displayName' in sibLanded!).toBe(false);
      expect(useAppStore.getState().policyStateByMonitor['M-host50']).toBe('live50');
      delete responses.monitors_list;
      // Per-read-varying critical fields: ONE captured read each, and
      // the captures (not later reads) drive monitors + policy seed.
      seedPrior();
      const reads: Record<string, number> = { volume: 0, userPaused: 0, policyState: 0 };
      const varying: Record<string, unknown> = { monitorId: 'M-var50', activeSource: { kind: 'photo_api' } };
      const varyingValues: Record<string, unknown[]> = {
        volume: [0.25, 0.99], userPaused: [false, true], policyState: ['first50', 'second50'],
      };
      for (const field of ['volume', 'userPaused', 'policyState']) {
        Object.defineProperty(varying, field, {
          configurable: true, enumerable: true,
          get() {
            const values = varyingValues[field];
            const value = values[Math.min(reads[field], values.length - 1)];
            reads[field] += 1;
            return value;
          },
        });
      }
      responses.monitors_list = [varying];
      await useAppStore.getState().refreshAll(light ? { light: true } : {});
      const varLanded = useAppStore.getState().monitors.find((m) => m.monitorId === 'M-var50') as unknown as Record<string, unknown> | undefined;
      const varMode = light ? 'light' : 'full';
      expect(varLanded, `${varMode} varying: entry lands`).toBeTruthy();
      expect(varLanded!.volume).toBe(0.25);
      expect(varLanded!.userPaused).toBe(false);
      expect(useAppStore.getState().policyStateByMonitor['M-var50'], `${varMode} varying: policy seed is the CAPTURED read`).toBe('first50');
      expect(reads, `${varMode} varying: each critical getter read exactly once`).toEqual({ volume: 1, userPaused: 1, policyState: 1 });
      delete responses.monitors_list;
    }
  });

  it('snapshotValidMonitors RAW SITE refreshLive: a throwing volume soft-fails the WHOLE monitors landing (prior monitors/policy/selection kept BY IDENTITY, photo slice still lands) — the raw site must snapshot like loadAll, never land the hostile raw entry', async () => {
    const priorMonitors = [
      { monitorId: 'M1', volume: 0.5, userPaused: true, policyState: 'prior50', activeSource: { kind: 'photo_api' } },
    ] as never[];
    const priorPolicy = { M1: 'prior50' };
    useAppStore.setState({
      monitors: priorMonitors as never,
      policyStateByMonitor: priorPolicy as never,
      selectedMonitorId: 'M1',
    });
    const hostile: Record<string, unknown> = {
      monitorId: 'M1', userPaused: false, policyState: 'new50', activeSource: { kind: 'photo_api' },
    };
    Object.defineProperty(hostile, 'volume', {
      configurable: true, enumerable: true,
      get() { throw new Error('refreshLive volume exploded50'); },
    });
    responses.monitors_list = [hostile];
    responses.photo_get_status = { ...status, cachedBytes: 777 };
    await useAppStore.getState().refreshLive();
    expect(Object.is(useAppStore.getState().monitors, priorMonitors), 'prior monitors kept by identity').toBe(true);
    expect(useAppStore.getState().policyStateByMonitor).toBe(priorPolicy);
    expect(useAppStore.getState().selectedMonitorId).toBe('M1');
    expect(useAppStore.getState().photoStatus!.cachedBytes).toBe(777);
    delete responses.monitors_list;
    delete responses.photo_get_status;
  });

  it('snapshotValidMonitors RAW SITE refreshLive varying: per-read-varying volume/userPaused/policyState are captured ONCE (first reads land + seed, read count 1 each) — never a second read in merge/spread/seed', async () => {
    useAppStore.setState({
      monitors: [{ monitorId: 'M1', volume: 0.5, userPaused: true, activeSource: { kind: 'photo_api' } }] as never,
      policyStateByMonitor: { M1: 'prior50' } as never,
      selectedMonitorId: 'M1',
    });
    const reads: Record<string, number> = { volume: 0, userPaused: 0, policyState: 0 };
    const varyingValues: Record<string, unknown[]> = {
      volume: [0.25, 0.99], userPaused: [false, true], policyState: ['first50', 'second50'],
    };
    const varying: Record<string, unknown> = { monitorId: 'M-var50r', activeSource: { kind: 'photo_api' } };
    for (const field of ['volume', 'userPaused', 'policyState']) {
      Object.defineProperty(varying, field, {
        configurable: true, enumerable: true,
        get() {
          const values = varyingValues[field];
          const value = values[Math.min(reads[field], values.length - 1)];
          reads[field] += 1;
          return value;
        },
      });
    }
    responses.monitors_list = [varying];
    await useAppStore.getState().refreshLive();
    const landed = useAppStore.getState().monitors.find((m) => m.monitorId === 'M-var50r') as unknown as Record<string, unknown> | undefined;
    expect(landed, 'varying entry lands').toBeTruthy();
    // Capture read counts + raw identity BEFORE this test reads any
    // landed field (reading the raw hostile object would itself be
    // the first getter call and could masquerade as a captured-once
    // landing).
    const readsAfterLanding = { ...reads };
    const landedIsRaw = Object.is(landed, varying);
    const seededPolicy = useAppStore.getState().policyStateByMonitor['M-var50r'];
    expect(landedIsRaw).toBe(false);
    expect(readsAfterLanding).toEqual({ volume: 1, userPaused: 1, policyState: 1 });
    expect(seededPolicy).toBe('first50');
    expect(landed!.volume).toBe(0.25);
    expect(landed!.userPaused).toBe(false);
    delete responses.monitors_list;
  });

  it('snapshotValidMonitors RAW SITE delete-reload (deletePlaylist): a throwing volume in the reload list soft-fails the reload landing — playlist deletion + local repair stand, prior volume/policy survive, no hostile raw entry lands', async () => {
    useAppStore.setState({
      playlists: [{ playlistId: 'pl-del50', name: 'P50', mode: 'mixed', intervalSeconds: 60, items: [{ kind: 'photo_api_draw' }] }] as never,
      selectedPlaylistId: 'pl-del50',
      monitors: [{
        monitorId: 'M1', volume: 0.6, userPaused: true,
        activeSource: { kind: 'playlist', playlistId: 'pl-del50' }, activeWallpaperId: 'w-del50', policyState: 'prior50',
      }] as never,
      policyStateByMonitor: { M1: 'prior50' } as never,
      selectedMonitorId: 'M1',
    });
    const hostile: Record<string, unknown> = {
      monitorId: 'M1', userPaused: false, policyState: 'new50',
      activeSource: { kind: 'playlist', playlistId: 'pl-del50' }, activeWallpaperId: 'w-del50',
    };
    Object.defineProperty(hostile, 'volume', {
      configurable: true, enumerable: true,
      get() { throw new Error('delete-reload volume exploded50'); },
    });
    invokeMock.mockImplementation(async (cmd: string) => {
      if (cmd === 'playlist_delete') return null;
      if (cmd === 'monitors_list') return [hostile];
      return responses[cmd] ?? null;
    });
    await useAppStore.getState().deletePlaylist('pl-del50');
    expect(useAppStore.getState().playlists.some((p) => p.playlistId === 'pl-del50')).toBe(false);
    expect(useAppStore.getState().selectedPlaylistId).toBeNull();
    const landed = useAppStore.getState().monitors.find((m) => m.monitorId === 'M1') as unknown as Record<string, unknown>;
    expect(landed, 'repaired monitor survives').toBeTruthy();
    expect(landed.activeSource).toEqual({ kind: 'photo_api' });
    expect(() => landed.volume).not.toThrow();
    expect(landed.volume).toBe(0.6);
    expect(useAppStore.getState().policyStateByMonitor.M1).toBe('prior50');
  });

  it('snapshotValidMonitors RAW SITE apply (showList): a throwing volume in the applied display entry does not land the hostile raw entry — prior entry preserved, apply still resolves', async () => {
    const priorEntry = {
      monitorId: 'M1', volume: 0.6, userPaused: true,
      activeSource: { kind: 'photo_api' }, activeWallpaperId: null, policyState: 'prior50',
    };
    useAppStore.setState({
      wallpapers: [{ wallpaperId: 'workshop:applyhost50', title: 'ApplyHost50', type: 'scene', userProperties: {}, adjustments: {} }] as never,
      monitors: [priorEntry] as never,
      policyStateByMonitor: { M1: 'prior50' } as never,
      selectedMonitorId: 'M1',
    });
    const hostile: Record<string, unknown> = {
      monitorId: 'M1', userPaused: false, policyState: 'new50',
      activeSource: { kind: 'workshop', wallpaperId: 'workshop:applyhost50' }, activeWallpaperId: 'workshop:applyhost50',
    };
    Object.defineProperty(hostile, 'volume', {
      configurable: true, enumerable: true,
      get() { throw new Error('apply volume exploded50'); },
    });
    invokeMock.mockImplementation(async (cmd: string) => {
      if (cmd === 'monitor_apply_wallpaper') return null;
      if (cmd === 'monitors_list') return [hostile];
      return responses[cmd] ?? null;
    });
    await expect(useAppStore.getState().applyMonitorSource('M1', { kind: 'workshop', wallpaperId: 'workshop:applyhost50' } as never)).resolves.toBeUndefined();
    const landed = useAppStore.getState().monitors.find((m) => m.monitorId === 'M1');
    // Object.is form: a failed identity diff would serialize the hostile
    // raw entry and re-throw its volume getter instead of the assertion.
    expect(Object.is(landed, priorEntry), 'prior entry preserved by identity').toBe(true);
    expect((landed as unknown as Record<string, unknown>).volume).toBe(0.6);
    expect(useAppStore.getState().policyStateByMonitor.M1).toBe('prior50');
  });

  it('snapshotValidMonitors RAW SITE apply (showList): a throwing policyState in the applied entry keeps the prior entry + policy (the policy seed read must not escape the landing or replace the entry)', async () => {
    const priorEntry = {
      monitorId: 'M1', volume: 0.6, userPaused: true,
      activeSource: { kind: 'photo_api' }, activeWallpaperId: null, policyState: 'prior50',
    };
    useAppStore.setState({
      wallpapers: [{ wallpaperId: 'workshop:applyhost51', title: 'ApplyHost51', type: 'scene', userProperties: {}, adjustments: {} }] as never,
      monitors: [priorEntry] as never,
      policyStateByMonitor: { M1: 'prior50' } as never,
      selectedMonitorId: 'M1',
    });
    const hostile: Record<string, unknown> = {
      monitorId: 'M1', volume: 0.3, userPaused: false,
      activeSource: { kind: 'workshop', wallpaperId: 'workshop:applyhost51' }, activeWallpaperId: 'workshop:applyhost51',
    };
    Object.defineProperty(hostile, 'policyState', {
      configurable: true, enumerable: true,
      get() { throw new Error('apply policyState exploded50'); },
    });
    invokeMock.mockImplementation(async (cmd: string) => {
      if (cmd === 'monitor_apply_wallpaper') return null;
      if (cmd === 'monitors_list') return [hostile];
      return responses[cmd] ?? null;
    });
    await expect(useAppStore.getState().applyMonitorSource('M1', { kind: 'workshop', wallpaperId: 'workshop:applyhost51' } as never)).resolves.toBeUndefined();
    const landed = useAppStore.getState().monitors.find((m) => m.monitorId === 'M1');
    expect(Object.is(landed, priorEntry), 'prior entry preserved by identity').toBe(true);
    expect(useAppStore.getState().policyStateByMonitor.M1).toBe('prior50');
  });

  it('guardedSettingsSpread synthesis hostile CONFIRMED base: the confirmed object gains a throwing transitionType getter AFTER the write seeds it (before synthesis); the landed write (both verify reads reject) must RESOLVE via synthesis — unreadable base field dropped from the plain copy, patch applied, confirmed rollback target is the safe copy (poison-check write proves it)', async () => {
    const baseSettings: Record<string, unknown> = { fpsCap: 30, qualityPreset: 'low', transitionType: 'crossfade' };
    useAppStore.setState({ settings: baseSettings as never });
    let releaseUpdate!: () => void;
    const updateGate = new Promise<void>((resolve) => { releaseUpdate = resolve; });
    let updateCount = 0;
    invokeMock.mockImplementation(async (cmd: string) => {
      if (cmd === 'settings_update') {
        updateCount += 1;
        if (updateCount === 1) await updateGate;
        if (updateCount === 2) throw new Error('poison-check write refused50');
        return null;
      }
      if (cmd === 'settings_get') throw new Error('verify reads down50');
      return responses[cmd] ?? null;
    });
    const writing = useAppStore.getState().updateSettings({ fpsCap: 60 } as never);
    await vi.waitFor(() => expect(invokeMock.mock.calls.some(([cmd]) => cmd === 'settings_update')).toBe(true));
    // The write entry seeded `confirmedSettings` with THIS object
    // reference; poison it now (the optimistic copy in state is a
    // separate spread and stays readable). A synthesis doing a plain
    // `{...base}` would throw out of the rollback catch and reject
    // this landed write with the getter error instead of resolving.
    Object.defineProperty(baseSettings, 'transitionType', {
      configurable: true, enumerable: true,
      get() { throw new Error('confirmed transitionType exploded50'); },
    });
    releaseUpdate();
    await expect(writing).resolves.toBeUndefined();
    const synthesized = useAppStore.getState().settings as unknown as Record<string, unknown>;
    expect(synthesized.fpsCap).toBe(60);
    expect(synthesized.qualityPreset).toBe('low');
    expect('transitionType' in synthesized).toBe(false);
    expect(() => synthesized.transitionType).not.toThrow();
    // Poison check: a later REFUSED write with failing reads publishes
    // the CONFIRMED rollback target — it must be the safe synthesized
    // copy (fpsCap 60, no throwing field), never the hostile base.
    await expect(useAppStore.getState().updateSettings({ fpsCap: 99 } as never)).rejects.toThrow('poison-check write refused50');
    const rolledBack = useAppStore.getState().settings as unknown as Record<string, unknown>;
    expect(rolledBack.fpsCap).toBe(60);
    expect('transitionType' in rolledBack).toBe(false);
  });

  it('feedback answer() stale-snapshot RETRY: the visible entry id getter reentrantly bumps the confirm version and returns a WRONG id on the first read; answer must retry from current state and still settle the real prompt with the caller outcome (not drop it on the stale mismatch)', async () => {
    useFeedback.setState({ toasts: [], confirm: null, confirmQueue: [] });
    const asked = useFeedback.getState().ask({ title: 'Retry50?', confirmLabel: 'Yes50' });
    let settledWith: boolean | null = null;
    void asked.then((v) => { settledWith = v; });
    const entry = useFeedback.getState().confirm!;
    const realId = entry.id;
    let reads = 0;
    let busy = false;
    Object.defineProperty(entry, 'id', {
      configurable: true, enumerable: true,
      get() {
        reads += 1;
        if (reads === 1 && !busy) {
          busy = true;
          try { useFeedback.setState({ confirm: entry }); } finally { busy = false; }
          return 999999;
        }
        return realId;
      },
    });
    try {
      useFeedback.getState().answer(true, realId);
      await expect(asked).resolves.toBe(true);
      expect(settledWith).toBe(true);
      expect(useFeedback.getState().confirm).toBeNull();
    } finally {
      Object.defineProperty(entry, 'id', { configurable: true, enumerable: true, writable: true, value: realId });
    }
  });

  it('feedback answer() EXHAUSTION recheck: the visible entry id getter reentrantly bumps the confirm version on EVERY snapshot read (busy-guarded), exhausting all retry attempts; exhaustion must force-settle with the CALLER outcome (true) by captured token identity — never hang, never a hardcoded false', async () => {
    useFeedback.setState({ toasts: [], confirm: null, confirmQueue: [] });
    const asked = useFeedback.getState().ask({ title: 'Exhaust50?', confirmLabel: 'Yes50' });
    let settledWith: boolean | null = null;
    void asked.then((v) => { settledWith = v; });
    const entry = useFeedback.getState().confirm!;
    const realId = entry.id;
    let busy = false;
    let bumps = 0;
    Object.defineProperty(entry, 'id', {
      configurable: true, enumerable: true,
      get() {
        if (!busy) {
          busy = true;
          bumps += 1;
          try { useFeedback.setState({ confirm: entry }); } finally { busy = false; }
        }
        return realId;
      },
    });
    try {
      useFeedback.getState().answer(true, realId);
      await expect(asked).resolves.toBe(true);
      expect(settledWith).toBe(true);
      expect(bumps).toBeGreaterThanOrEqual(10);
      // The perpetual version motion also defeats every publish recheck,
      // so the settled entry may still be sitting visible (fail-closed:
      // no stale publish). Once the getter heals, the NEXT ask's publish
      // must evict the settled phantom and promote the new prompt, and
      // the healed prompt answers normally.
      Object.defineProperty(entry, 'id', { configurable: true, enumerable: true, writable: true, value: realId });
      const askedNext = useFeedback.getState().ask({ title: 'AfterExhaust50?', confirmLabel: 'Yes50' });
      // The new ask queues behind the settled phantom; clearing the
      // settled visible slot (external reset) is the healed
      // notification that must promote it (cleared-settled promotion).
      useFeedback.setState({ confirm: null });
      const nextEntry = useFeedback.getState().confirm!;
      expect(nextEntry).toBeTruthy();
      expect(Object.is(nextEntry, entry)).toBe(false);
      useFeedback.getState().answer(true, nextEntry.id);
      await expect(askedNext).resolves.toBe(true);
    } finally {
      Object.defineProperty(entry, 'id', { configurable: true, enumerable: true, writable: true, value: realId });
    }
  });

  it('feedback incomplete-queue PROMOTION: installing a queue whose iterator yields head B then THROWS settles the now-unreachable suffix C false (never hangs) while prefix head B stays pending; answering A then promotes the prefix head B (answer-path promotion from the partial snapshot), and B settles with its caller outcome', async () => {
    useFeedback.setState({ toasts: [], confirm: null, confirmQueue: [] });
    const askedA = useFeedback.getState().ask({ title: 'A50?', confirmLabel: 'Yes50' });
    const askedB = useFeedback.getState().ask({ title: 'B50?', confirmLabel: 'Yes50' });
    const askedC = useFeedback.getState().ask({ title: 'C50?', confirmLabel: 'Yes50' });
    let settledB: boolean | null = null;
    void askedB.then((v) => { settledB = v; });
    const entryA = useFeedback.getState().confirm!;
    const [entryB, entryC] = useFeedback.getState().confirmQueue;
    expect(entryB).toBeTruthy();
    expect(entryC).toBeTruthy();
    const hostileQueue: unknown = {
      [Symbol.iterator]: function* () {
        yield entryB;
        throw new Error('queue iterator exploded50');
      },
    };
    useFeedback.setState({ confirmQueue: hostileQueue as never });
    // The notification that made C unreachable settles it `false` via
    // the incomplete-snapshot rescue (fresh recheck proves it absent
    // from the partial prefix); A stays visible, B stays pending.
    await expect(askedC).resolves.toBe(false);
    await Promise.resolve();
    expect(settledB).toBeNull();
    expect(useFeedback.getState().confirm).toBe(entryA);
    // Answer A: the answer-path promotion publishes from the partial
    // snapshot — prefix head B promotes into the visible slot.
    useFeedback.getState().answer(true, entryA.id);
    await expect(askedA).resolves.toBe(true);
    await Promise.resolve();
    expect(useFeedback.getState().confirm).toBe(entryB);
    expect(settledB).toBeNull();
    // B is a live prompt again and settles with the caller outcome.
    useFeedback.getState().answer(false, entryB.id);
    await expect(askedB).resolves.toBe(false);
    expect(useFeedback.getState().confirm).toBeNull();
  });
});

describe('round-51 #91 store legs', () => {
  it('immediate changed landing settled-write: a changed event QUEUED behind the initial load, with property+adjustments writes scheduled after its arrival and SETTLED during the wait, does not overwrite the settled local values at the immediate landing (library title/values stand, monitor half still lands); a write PENDING at arrival likewise preserves (hasPendingWrites)', async () => {
    const target = 'workshop:imm51';
    useAppStore.setState({
      wallpapers: [
        { wallpaperId: target, title: 'Seed51', type: 'scene', userProperties: { rain_speed: 0.1 }, adjustments: { volume: 0.9 } } as never,
        { wallpaperId: 'workshop:other51', title: 'Other51', userProperties: {}, adjustments: {} } as never,
      ],
      monitors: [{ monitorId: 'M1', userPaused: false, activeSource: { kind: 'photo_api' }, activeWallpaperId: null } as never],
      playlists: [],
    });
    let releaseLibrary!: (rows: unknown) => void;
    const libraryGate = new Promise<unknown>((resolve) => { releaseLibrary = resolve; });
    invokeMock.mockImplementation(async (cmd: string) => {
      if (cmd === 'library_list_wallpapers') return libraryGate;
      return responses[cmd] ?? null;
    });
    const initing = useAppStore.getState().initAppListeners();
    await vi.waitFor(() => expect(listeners.get('wallpaper://changed')).toBeTypeOf('function'));
    // Changed event arrives while the initial load is gated: its landing
    // queues behind the load (updateDisplay), capturing write state NOW.
    listeners.get('wallpaper://changed')!({
      payload: {
        monitorId: 'M1',
        source: { kind: 'workshop', wallpaperId: target },
        currentItem: {
          wallpaperId: target, title: 'Deferred51', type: 'video',
          userProperties: { rain_speed: 0 }, adjustments: { volume: 0.1 },
        },
        transitionUsed: 'crossfade',
      } as never,
    });
    // Queued, not landed: seed still stands.
    expect(useAppStore.getState().wallpapers.find((w) => w.wallpaperId === target)?.title).toBe('Seed51');
    // Schedule BOTH writes after the arrival and let them SETTLE fully
    // (debounce fired, nothing pending) while the load is still gated.
    const localAdjustments = {
      volume: 0.42, muted: true, audioSensitivity: 1, playbackSpeed: 1, fitMode: 'fill',
      zoom: 1, offsetX: 0, offsetY: 0, brightness: 0, contrast: 1, saturation: 1, hueShift: 0,
    };
    await Promise.all([
      useAppStore.getState().updateWallpaperProperty(target, 'rain_speed', 9.9),
      useAppStore.getState().updateWallpaperAdjustments(target, localAdjustments as never),
    ]);
    const settledLocal = useAppStore.getState().wallpapers.find((w) => w.wallpaperId === target)!;
    expect(settledLocal.title).toBe('Seed51');
    expect(settledLocal.userProperties).toEqual({ rain_speed: 9.9 });
    // Release the load: library lands (Loaded51 + its values), then the
    // queued changed landing flushes. The settled writes are fresher than
    // the payload, so the landing must keep library title + settled
    // prop/adjustments — NOT Deferred51/video/0/0.1.
    releaseLibrary([
      { wallpaperId: target, title: 'Loaded51', type: 'scene', userProperties: { rain_speed: 0.1 }, adjustments: { volume: 0.9 } },
      { wallpaperId: 'workshop:other51', title: 'Other51', userProperties: {}, adjustments: {} },
    ]);
    await initing;
    const landed = useAppStore.getState().wallpapers.find((w) => w.wallpaperId === target)!;
    expect(landed.title).toBe('Loaded51');
    expect(landed.type).toBe('scene');
    expect(landed.userProperties).toEqual({ rain_speed: 9.9 });
    expect(landed.adjustments).toEqual(localAdjustments);
    // The monitor half of the queued event still lands.
    expect(useAppStore.getState().monitors.find((m) => m.monitorId === 'M1')?.activeSource).toEqual({ kind: 'workshop', wallpaperId: target });
    // Twin — write PENDING at arrival (immediate landing, no queue): the
    // pending write's optimistic value survives the landing too.
    const writing = useAppStore.getState().updateWallpaperProperty(target, 'rain_speed', 7.7);
    listeners.get('wallpaper://changed')!({
      payload: {
        monitorId: 'M1',
        source: { kind: 'workshop', wallpaperId: target },
        currentItem: {
          wallpaperId: target, title: 'DeferredB51', type: 'video',
          userProperties: { rain_speed: 0 }, adjustments: { volume: 0.1 },
        },
        transitionUsed: 'crossfade',
      } as never,
    });
    expect(useAppStore.getState().wallpapers.find((w) => w.wallpaperId === target)?.title).toBe('Loaded51');
    await writing;
    const afterPending = useAppStore.getState().wallpapers.find((w) => w.wallpaperId === target)!;
    expect(afterPending.title).toBe('Loaded51');
    expect(afterPending.type).toBe('scene');
    expect(afterPending.userProperties).toEqual({ rain_speed: 7.7 });
  });

  it('showList snap-null trust promotion: a hostile (throwing-volume) post-apply list snapshot skips the monitors landing ENTIRELY (prior entry/array by identity) yet still evicts the seq-stale occupant and promotes the queued prompt (seeded occupant A + queued B, superseded by a photo_api apply whose showList snapshot is null)', async () => {
    const appA = 'workshop:trust-snapnull51-a';
    const appB = 'workshop:trust-snapnull51-b';
    const monA = 'MSN1-51';
    const monB = 'MSN2-51';
    const priorMonA = { monitorId: monA, volume: 0.6, userPaused: true, policyState: 'prior51', activeSource: { kind: 'workshop', wallpaperId: appA }, activeWallpaperId: appA };
    const priorMonB = { monitorId: monB, volume: 0.5, userPaused: false, activeSource: { kind: 'photo_api' }, activeWallpaperId: null };
    useAppStore.setState({
      monitors: [priorMonA, priorMonB] as never,
      policyStateByMonitor: { [monA]: 'prior51' } as never,
      selectedMonitorId: monA,
      wallpapers: [
        { wallpaperId: appA, title: 'SnapNull App A51', type: 'application', userProperties: {}, adjustments: {} } as never,
        { wallpaperId: appB, title: 'SnapNull App B51', type: 'application', userProperties: {}, adjustments: {} } as never,
      ],
      pendingUntrustedApplication: null,
    });
    let liveList: unknown[] = [priorMonA, priorMonB];
    invokeMock.mockImplementation(async (cmd: string, args?: never) => {
      const a = (args ?? {}) as { wallpaperId?: string };
      if (cmd === 'application_is_trusted') return false;
      if (cmd === 'application_fingerprint') return `fp-${a.wallpaperId}`;
      if (cmd === 'monitors_list') return liveList;
      return responses[cmd] ?? null;
    });
    // Park A (occupant), queue B behind it.
    await expect(useAppStore.getState().applyMonitorSource(monA, { kind: 'workshop', wallpaperId: appA }))
      .rejects.toMatchObject({ name: 'CancelledError' });
    await expect(useAppStore.getState().applyMonitorSource(monB, { kind: 'workshop', wallpaperId: appB }))
      .rejects.toMatchObject({ name: 'CancelledError' });
    expect(useAppStore.getState().pendingUntrustedApplication).toMatchObject({ wallpaperId: appA, monitorId: monA });
    // Supersede monA (its applySeq moves, so occupant A is seq-stale). The
    // superseding apply's showList snapshot is hostile: throwing volume.
    const hostile: Record<string, unknown> = {
      monitorId: monA, userPaused: false, policyState: 'new51',
      activeSource: { kind: 'photo_api' }, activeWallpaperId: null,
    };
    Object.defineProperty(hostile, 'volume', {
      configurable: true, enumerable: true,
      get() { throw new Error('showList snap-null volume exploded51'); },
    });
    liveList = [hostile, priorMonB];
    const priorMonitorsRef = useAppStore.getState().monitors;
    invokeMock.mockClear();
    await useAppStore.getState().applyMonitorSource(monA, { kind: 'photo_api' });
    expect(invokeMock.mock.calls.filter(([cmd]) => cmd === 'monitor_apply_wallpaper')).toEqual([
      ['monitor_apply_wallpaper', { monitorId: monA, source: { kind: 'photo_api' } }],
    ]);
    // Snap-null: NO monitors landing at all (identity preserved).
    expect(Object.is(useAppStore.getState().monitors, priorMonitorsRef)).toBe(true);
    expect(useAppStore.getState().monitors.find((m) => m.monitorId === monA)).toBe(priorMonA);
    expect(useAppStore.getState().policyStateByMonitor[monA]).toBe('prior51');
    // …yet promotion still ran: seq-stale A evicted, queued B promoted.
    expect(useAppStore.getState().pendingUntrustedApplication).toMatchObject({
      wallpaperId: appB, monitorId: monB,
      fingerprint: `fp-${appB}`, expectedFingerprint: `fp-${appB}`,
    });
    expect(useAppStore.getState().pendingUntrustedApplication?.source).toEqual({ kind: 'workshop', wallpaperId: appB });
    expect(useAppStore.getState().pendingUntrustedApplication?.applySeq).toBe(1); // monB's first apply
    useAppStore.getState().dismissUntrustedApplication();
    expect(useAppStore.getState().pendingUntrustedApplication).toBeNull();
  });

  it('showList stale-seq dropped landing trust promotion: a fresher changed landing during the gated post-apply fetch drops the stale snapshot (fresher source stands) yet promotion still evicts the superseded occupant and promotes the queue (seeded occupant A + queued B)', async () => {
    await useAppStore.getState().initAppListeners();
    const appA = 'workshop:trust-staleseq51-a';
    const appB = 'workshop:trust-staleseq51-b';
    const monA = 'MSS1-51';
    const monB = 'MSS2-51';
    useAppStore.setState({
      monitors: [
        { monitorId: monA, userPaused: false, activeSource: { kind: 'photo_api' }, activeWallpaperId: null },
        { monitorId: monB, userPaused: false, activeSource: { kind: 'photo_api' }, activeWallpaperId: null },
      ] as never,
      wallpapers: [
        { wallpaperId: appA, title: 'StaleSeq App A51', type: 'application', userProperties: {}, adjustments: {} } as never,
        { wallpaperId: appB, title: 'StaleSeq App B51', type: 'application', userProperties: {}, adjustments: {} } as never,
      ] as never,
      pendingUntrustedApplication: null,
    });
    let releaseShowList!: (monitors: unknown) => void;
    const showListGate = new Promise<unknown>((resolve) => { releaseShowList = resolve; });
    let gateArmed = false;
    invokeMock.mockImplementation(async (cmd: string, args?: never) => {
      const a = (args ?? {}) as { wallpaperId?: string };
      if (cmd === 'application_is_trusted') return false;
      if (cmd === 'application_fingerprint') return `fp-${a.wallpaperId}`;
      if (cmd === 'monitors_list') return gateArmed ? showListGate : [
        { monitorId: monA, userPaused: false, activeSource: { kind: 'photo_api' }, activeWallpaperId: null },
        { monitorId: monB, userPaused: false, activeSource: { kind: 'photo_api' }, activeWallpaperId: null },
      ];
      return responses[cmd] ?? null;
    });
    // Park A (occupant), queue B behind it.
    await expect(useAppStore.getState().applyMonitorSource(monA, { kind: 'workshop', wallpaperId: appA }))
      .rejects.toMatchObject({ name: 'CancelledError' });
    await expect(useAppStore.getState().applyMonitorSource(monB, { kind: 'workshop', wallpaperId: appB }))
      .rejects.toMatchObject({ name: 'CancelledError' });
    expect(useAppStore.getState().pendingUntrustedApplication).toMatchObject({ wallpaperId: appA, monitorId: monA });
    // Superseding apply on monA: backend apply lands, showList fetch gated.
    gateArmed = true;
    invokeMock.mockClear();
    const applying = useAppStore.getState().applyMonitorSource(monA, { kind: 'photo_api' });
    await vi.waitFor(() => expect(invokeMock.mock.calls.some(([cmd]) => cmd === 'monitors_list')).toBe(true));
    // Fresher landing for monA during the fetch (changed event).
    listeners.get('wallpaper://changed')!({
      payload: {
        monitorId: monA,
        source: { kind: 'workshop', wallpaperId: 'workshop:9-51' },
        currentItem: { wallpaperId: 'workshop:9-51', title: 'Fresh51', type: 'video' },
        transitionUsed: 'crossfade',
      } as never,
    });
    expect(useAppStore.getState().monitors.find((m) => m.monitorId === monA)?.activeSource)
      .toEqual({ kind: 'workshop', wallpaperId: 'workshop:9-51' });
    // The changed landing itself does not promote: occupant A still visible.
    expect(useAppStore.getState().pendingUntrustedApplication).toMatchObject({ wallpaperId: appA, monitorId: monA });
    // Release the stale snapshot: dropped (fresher source stands), but the
    // dropped-landing promotion evicts seq-stale A and promotes B.
    releaseShowList([
      { monitorId: monA, userPaused: false, activeSource: { kind: 'photo_api' }, activeWallpaperId: null, name: 'stale51' },
      { monitorId: monB, userPaused: false, activeSource: { kind: 'photo_api' }, activeWallpaperId: null },
    ]);
    await applying;
    const landedMonA = useAppStore.getState().monitors.find((m) => m.monitorId === monA) as unknown as Record<string, unknown>;
    expect(landedMonA.activeSource).toEqual({ kind: 'workshop', wallpaperId: 'workshop:9-51' });
    expect(landedMonA.name).toBeUndefined();
    expect(useAppStore.getState().pendingUntrustedApplication).toMatchObject({
      wallpaperId: appB, monitorId: monB,
      fingerprint: `fp-${appB}`, expectedFingerprint: `fp-${appB}`,
    });
    expect(useAppStore.getState().pendingUntrustedApplication?.source).toEqual({ kind: 'workshop', wallpaperId: appB });
    expect(useAppStore.getState().pendingUntrustedApplication?.applySeq).toBe(1);
    useAppStore.getState().dismissUntrustedApplication();
    expect(useAppStore.getState().pendingUntrustedApplication).toBeNull();
  });

  it('feedback present-shape-invalid occupant promotion: a PRESENT but shape-invalid occupant (numeric title, then throwing title getter) is not a live prompt — a new ask promotes the queued head over it instead of queueing behind the phantom', async () => {
    useFeedback.setState({ toasts: [], confirm: null, confirmQueue: [] });
    // Data-invalid occupant (title is a number) + a valid queued head.
    const head = { id: 990051, title: 'QueuedHead51', confirmLabel: 'Yes51', resolve: vi.fn() };
    const invalid = { id: 990050, title: 42, confirmLabel: 'OK51', resolve: () => {} };
    useFeedback.setState({ confirm: invalid as never, confirmQueue: [head] as never });
    let settled: boolean | null = null;
    const asked = useFeedback.getState().ask({ title: 'NewAsk51', confirmLabel: 'Go51' });
    void asked.then((v) => { settled = v; });
    // The queued head promoted into the visible slot (by identity); the
    // new ask queues behind it; the invalid occupant is gone.
    expect(useFeedback.getState().confirm).toBe(head);
    expect(useFeedback.getState().confirmQueue.map((q) => q.title)).toEqual(['NewAsk51']);
    await Promise.resolve();
    expect(settled).toBeNull();
    // Settle in visible order: answering the (foreign) promoted head
    // promotes the new ask into the slot; answering it settles the ask.
    useFeedback.getState().answer(true, useFeedback.getState().confirm!.id);
    expect(useFeedback.getState().confirm?.title).toBe('NewAsk51');
    useFeedback.getState().answer(true, useFeedback.getState().confirm!.id);
    await expect(asked).resolves.toBe(true);
    // Throwing-getter occupant: same promotion, no escape.
    const head2 = { id: 990053, title: 'QueuedHead51b', confirmLabel: 'Yes51', resolve: vi.fn() };
    const throwingOccupant: Record<string, unknown> = { id: 990052, confirmLabel: 'OK51', resolve: () => {} };
    Object.defineProperty(throwingOccupant, 'title', {
      configurable: true, enumerable: true,
      get() { throw new Error('occupant title exploded51'); },
    });
    useFeedback.setState({ confirm: throwingOccupant as never, confirmQueue: [head2] as never });
    const asked2 = useFeedback.getState().ask({ title: 'NewAsk51b', confirmLabel: 'Go51' });
    expect(useFeedback.getState().confirm).toBe(head2);
    expect(useFeedback.getState().confirmQueue.map((q) => q.title)).toEqual(['NewAsk51b']);
    useFeedback.getState().answer(false, useFeedback.getState().confirm!.id);
    expect(useFeedback.getState().confirm?.title).toBe('NewAsk51b');
    useFeedback.getState().answer(false, useFeedback.getState().confirm!.id);
    await expect(asked2).resolves.toBe(false);
  });

  it('round-51 #94 feedback shape-invalid occupant promotion (empty queue): an invalid present occupant with NO queue is evicted by a fresh ask (the ask itself becomes visible), and a NaN-id occupant (no readable snapshot at all) likewise never blocks the queued head', async () => {
    useFeedback.setState({ toasts: [], confirm: null, confirmQueue: [] });
    const invalid = { id: 990060, title: 42, confirmLabel: 'OK94', resolve: () => {} };
    useFeedback.setState({ confirm: invalid as never, confirmQueue: [] });
    const asked = useFeedback.getState().ask({ title: 'SoloAsk94', confirmLabel: 'Go94' });
    expect(useFeedback.getState().confirm?.title).toBe('SoloAsk94');
    expect(useFeedback.getState().confirm).not.toBe(invalid);
    expect(useFeedback.getState().confirmQueue).toEqual([]);
    useFeedback.getState().answer(true, useFeedback.getState().confirm!.id);
    await expect(asked).resolves.toBe(true);
    // NaN-id occupant: no snapshot forms; the queued head still promotes
    // on the next ask instead of stranding behind the unreadable slot.
    const head = { id: 990062, title: 'QueuedHead94', confirmLabel: 'Yes94', resolve: vi.fn() };
    const ghost = { id: Number.NaN, title: 'Ghost94', confirmLabel: 'OK94', resolve: () => {} };
    useFeedback.setState({ confirm: ghost as never, confirmQueue: [head] as never });
    const asked2 = useFeedback.getState().ask({ title: 'NewAsk94', confirmLabel: 'Go94' });
    expect(useFeedback.getState().confirm).toBe(head);
    expect(useFeedback.getState().confirmQueue.map((q) => q.title)).toEqual(['NewAsk94']);
    useFeedback.getState().answer(false, useFeedback.getState().confirm!.id);
    expect(useFeedback.getState().confirm?.title).toBe('NewAsk94');
    useFeedback.getState().answer(false, useFeedback.getState().confirm!.id);
    await expect(asked2).resolves.toBe(false);
  });
});

describe('round-52 #91 store legs', () => {
  const dlCalls = () => invokeMock.mock.calls.filter(([c]) => c === 'steam_download_workshop_item');
  const resetInvokeCapture = () => { invokeMock.mockClear(); };

  it('downloadWorkshopItem SOURCE-MEMORY: an explicit source is remembered per id (bare→bare and ?id=URL→bare alias); a source-less first call sends NO source key', async () => {
    // Source-less first call: invoke carries exactly { urlOrId }.
    useAppStore.setState({ inspectedWorkshop: null });
    resetInvokeCapture();
    await useAppStore.getState().downloadWorkshopItem('7770001001');
    expect(dlCalls()).toEqual([['steam_download_workshop_item', { urlOrId: '7770001001' }]]);
    // Explicit source remembered for later source-less calls (same id).
    resetInvokeCapture();
    await useAppStore.getState().downloadWorkshopItem('7770001002', 'ggnetwork');
    expect(dlCalls()).toEqual([['steam_download_workshop_item', { urlOrId: '7770001002', source: 'ggnetwork' }]]);
    resetInvokeCapture();
    await useAppStore.getState().downloadWorkshopItem('7770001002');
    expect(dlCalls()).toEqual([['steam_download_workshop_item', { urlOrId: '7770001002', source: 'ggnetwork' }]]);
    // URL form with the inspected preview: the chosen source mirrors to
    // the canonical id, so a later BARE source-less call replays it.
    useAppStore.setState({ inspectedWorkshop: { workshopId: '7770001003', title: 'Alias52', previewUrl: 'p52.png' } as never });
    resetInvokeCapture();
    await useAppStore.getState().downloadWorkshopItem('https://steamcommunity.com/sharedfiles/filedetails/?id=7770001003&searchtext=x', 'ggnetwork');
    expect(dlCalls()).toEqual([['steam_download_workshop_item', { urlOrId: 'https://steamcommunity.com/sharedfiles/filedetails/?id=7770001003&searchtext=x', source: 'ggnetwork' }]]);
    resetInvokeCapture();
    await useAppStore.getState().downloadWorkshopItem('7770001003');
    expect(dlCalls()).toEqual([['steam_download_workshop_item', { urlOrId: '7770001003', source: 'ggnetwork' }]]);
    useAppStore.setState({ inspectedWorkshop: null });
  });

  it('downloadWorkshopItem EXACT ?id= alias: a prefix id (?id=…1112) does NOT alias onto the inspected …1111 (no source/preview mirror); the exact id with extra params DOES', async () => {
    useAppStore.setState({ inspectedWorkshop: { workshopId: '7770001111', title: 'Exact52', previewUrl: 'pe52.png' } as never });
    // Prefix lookalike: explicit source on the 1112 call must NOT be
    // mirrored onto inspected 1111 — the bare 1111 retry sends none.
    resetInvokeCapture();
    await useAppStore.getState().downloadWorkshopItem('https://steamcommunity.com/sharedfiles/filedetails/?id=77700011112', 'ggnetwork');
    expect(dlCalls()).toEqual([['steam_download_workshop_item', { urlOrId: 'https://steamcommunity.com/sharedfiles/filedetails/?id=77700011112', source: 'ggnetwork' }]]);
    resetInvokeCapture();
    await useAppStore.getState().downloadWorkshopItem('7770001111');
    expect(dlCalls()).toEqual([['steam_download_workshop_item', { urlOrId: '7770001111' }]]);
    // Exact id (extra params after it): mirrors source to the bare id.
    resetInvokeCapture();
    await useAppStore.getState().downloadWorkshopItem('https://steamcommunity.com/sharedfiles/filedetails/?id=7770001111&x=1', 'steam');
    resetInvokeCapture();
    await useAppStore.getState().downloadWorkshopItem('7770001111');
    expect(dlCalls()).toEqual([['steam_download_workshop_item', { urlOrId: '7770001111', source: 'steam' }]]);
    useAppStore.setState({ inspectedWorkshop: null });
  });

  it('downloadWorkshopItem bare→URL alias (correct behavior): a source remembered under the BARE id replays on an exact ?id= URL call for the inspected item', async () => {
    useAppStore.setState({ inspectedWorkshop: { workshopId: '7770001004', title: 'Sym52', previewUrl: 'ps52.png' } as never });
    resetInvokeCapture();
    await useAppStore.getState().downloadWorkshopItem('7770001004', 'ggnetwork');
    expect(dlCalls()).toEqual([['steam_download_workshop_item', { urlOrId: '7770001004', source: 'ggnetwork' }]]);
    resetInvokeCapture();
    await useAppStore.getState().downloadWorkshopItem('https://steamcommunity.com/sharedfiles/filedetails/?id=7770001004');
    expect(dlCalls()).toEqual([['steam_download_workshop_item', { urlOrId: 'https://steamcommunity.com/sharedfiles/filedetails/?id=7770001004', source: 'ggnetwork' }]]);
    useAppStore.setState({ inspectedWorkshop: null });
  });

  it('initAppListeners LISTEN-REJECT cleanup: one rejected subscription unlistens every fulfilled listener EXACTLY once and rethrows the ORIGINAL error object', async () => {
    const listenMock = listenMockImport as unknown as ReturnType<typeof vi.fn>;
    const sentinel = new Error('listen exploded52');
    const baseImpl = async (event: string, cb: (e: { payload: unknown }) => void) => {
      listeners.set(event, cb);
      const un = vi.fn();
      unlistenSpies.push(un);
      return un;
    };
    listenMock.mockImplementation(async (event: string, cb: (e: { payload: unknown }) => void) => {
      if (event === 'wallpaper://error') throw sentinel;
      return baseImpl(event, cb);
    });
    try {
      await expect(useAppStore.getState().initAppListeners()).rejects.toBe(sentinel);
    } finally {
      listenMock.mockImplementation(baseImpl);
    }
    // Every fulfilled subscription was created (one spy each) and the
    // cleanup called each exactly once — no leak, no double-release.
    expect(unlistenSpies.length).toBeGreaterThan(3);
    for (const un of unlistenSpies) expect(un).toHaveBeenCalledTimes(1);
    // Recovery: a fresh init after the rejection registers cleanly.
    const unlisten = await useAppStore.getState().initAppListeners();
    unlisten();
  });

  it('initAppListeners REFRESHALL-REJECT cleanup: a rejecting initial load unlistens every subscription EXACTLY once and rethrows the ORIGINAL error', async () => {
    const realRefreshAll = useAppStore.getState().refreshAll;
    const sentinel = new Error('refreshAll exploded52');
    useAppStore.setState({ refreshAll: (async () => { throw sentinel; }) as never });
    try {
      await expect(useAppStore.getState().initAppListeners()).rejects.toBe(sentinel);
    } finally {
      useAppStore.setState({ refreshAll: realRefreshAll });
    }
    expect(unlistenSpies.length).toBeGreaterThan(3);
    for (const un of unlistenSpies) expect(un).toHaveBeenCalledTimes(1);
    // A non-Error sentinel also propagates by identity.
    const sentinelObj = { boom: 'refresh52' };
    useAppStore.setState({ refreshAll: (async () => { throw sentinelObj; }) as never });
    unlistenSpies.length = 0;
    try {
      await expect(useAppStore.getState().initAppListeners()).rejects.toBe(sentinelObj);
    } finally {
      useAppStore.setState({ refreshAll: realRefreshAll });
    }
    for (const un of unlistenSpies) expect(un).toHaveBeenCalledTimes(1);
  });

  it('loadGuestAvailability: dedupe + known filter (available AND unavailable) + slice(0,30) + merge + zero-invoke-when-known + reject-swallow', async () => {
    const guestCalls = () => invokeMock.mock.calls.filter(([c]) => c === 'steam_guest_availability');
    const idsOf = (i: number) => (guestCalls()[i][1] as { workshopIds: string[] }).workshopIds;
    let result: Record<string, string> = { '111111': 'available', '222222': 'unavailable' };
    let rejectGuest = false;
    invokeMock.mockImplementation(async (cmd: string, args?: unknown) => {
      if (cmd === 'steam_guest_availability') {
        if (rejectGuest) throw new Error('guest probe exploded52');
        // Echo only the requested ids, like the real backend.
        const wanted = (args as { workshopIds: string[] }).workshopIds;
        return Object.fromEntries(wanted.filter((id) => id in result).map((id) => [id, result[id]]));
      }
      return responses[cmd] ?? null;
    });
    try {
      // Dedupe preserves first-seen order.
      useAppStore.setState({ guestAvailability: {} });
      invokeMock.mockClear();
      await useAppStore.getState().loadGuestAvailability(['111111', '111111', '222222', '111111']);
      expect(guestCalls()).toHaveLength(1);
      expect(idsOf(0)).toEqual(['111111', '222222']);
      expect(useAppStore.getState().guestAvailability).toEqual({ '111111': 'available', '222222': 'unavailable' });
      // Zero-invoke: everything already known (available + unavailable).
      invokeMock.mockClear();
      await useAppStore.getState().loadGuestAvailability(['111111', '222222']);
      expect(guestCalls()).toHaveLength(0);
      // 'unknown' is NOT a known verdict: it is re-probed.
      useAppStore.setState({ guestAvailability: { '333333': 'unknown' } });
      invokeMock.mockClear();
      result = { '333333': 'available' };
      await useAppStore.getState().loadGuestAvailability(['333333']);
      expect(idsOf(0)).toEqual(['333333']);
      // Merge: prior verdicts outside this batch survive.
      expect(useAppStore.getState().guestAvailability['333333']).toBe('available');
      // Slice 30: 35 fresh ids → exactly the first 30 requested/merged.
      const many = Array.from({ length: 35 }, (_, i) => String(400000 + i));
      useAppStore.setState({ guestAvailability: { '333333': 'available' } });
      invokeMock.mockClear();
      result = Object.fromEntries(many.map((id) => [id, 'available']));
      await useAppStore.getState().loadGuestAvailability(many);
      expect(idsOf(0)).toEqual(many.slice(0, 30));
      expect(useAppStore.getState().guestAvailability['333333']).toBe('available');
      expect(useAppStore.getState().guestAvailability[many[29]]).toBe('available');
      expect(useAppStore.getState().guestAvailability[many[30]]).toBeUndefined();
      // Reject: resolves silently, state untouched, next call retries.
      useAppStore.setState({ guestAvailability: { '444444': 'available' } });
      rejectGuest = true;
      invokeMock.mockClear();
      await expect(useAppStore.getState().loadGuestAvailability(['555555'])).resolves.toBeUndefined();
      expect(guestCalls()).toHaveLength(1);
      expect(useAppStore.getState().guestAvailability).toEqual({ '444444': 'available' });
      rejectGuest = false;
      result = { '555555': 'unavailable' };
      await useAppStore.getState().loadGuestAvailability(['555555']);
      expect(useAppStore.getState().guestAvailability['555555']).toBe('unavailable');
    } finally {
      rejectGuest = false;
    }
  });

  it('round-53 #91 downloadWorkshopItem SOURCE-MEMORY-ON-REJECT: an explicit source whose invoke REJECTS is still remembered (the retry source-less call replays it); explicit override then replaces the memory for bare and URL forms', async () => {
    const sentinel = new Error('download exploded53');
    let failNext = true;
    invokeMock.mockImplementation(async (cmd: string) => {
      if (cmd === 'steam_download_workshop_item' && failNext) { failNext = false; throw sentinel; }
      return responses[cmd] ?? null;
    });
    try {
      await expect(useAppStore.getState().downloadWorkshopItem('7770003001', 'ggnetwork')).rejects.toBe(sentinel);
    } finally {
      failNext = false;
    }
    expect(dlCalls()).toEqual([['steam_download_workshop_item', { urlOrId: '7770003001', source: 'ggnetwork' }]]);
    // Retry without a source: the rejected attempt's choice replays.
    resetInvokeCapture();
    await useAppStore.getState().downloadWorkshopItem('7770003001');
    expect(dlCalls()).toEqual([['steam_download_workshop_item', { urlOrId: '7770003001', source: 'ggnetwork' }]]);
    // Explicit override replaces the memory.
    resetInvokeCapture();
    await useAppStore.getState().downloadWorkshopItem('7770003001', 'steam');
    expect(dlCalls()).toEqual([['steam_download_workshop_item', { urlOrId: '7770003001', source: 'steam' }]]);
    resetInvokeCapture();
    await useAppStore.getState().downloadWorkshopItem('7770003001');
    expect(dlCalls()).toEqual([['steam_download_workshop_item', { urlOrId: '7770003001', source: 'steam' }]]);
    // Override via the ?id= URL form mirrors onto the bare id too.
    resetInvokeCapture();
    await useAppStore.getState().downloadWorkshopItem('https://steamcommunity.com/sharedfiles/filedetails/?id=7770003001', 'ggnetwork');
    resetInvokeCapture();
    await useAppStore.getState().downloadWorkshopItem('7770003001');
    expect(dlCalls()).toEqual([['steam_download_workshop_item', { urlOrId: '7770003001', source: 'ggnetwork' }]]);
  });

  it('round-53 #91 downloadWorkshopItem INSPECTED-GATED preview seeding via progress events: only an EXACT inspected match (bare id or exact ?id= URL) seeds the preview a preview-less progress event lands with; a prefix ?id= lookalike and a different bare id seed nothing (previewUrl null)', async () => {
    const cleanup = await useAppStore.getState().initAppListeners();
    const progress = listeners.get('steam-download://progress')!;
    const fireProgress = (workshopId: string, progressPercent = 10) => {
      progress({ payload: { workshopId, title: 'Seeded53', progressPercent, state: 'downloading' } });
    };
    try {
      // Exact bare-id inspected match seeds downloadPreviews under the bare id.
      useAppStore.setState({ inspectedWorkshop: { workshopId: '7770002001', title: 'Seed53', previewUrl: 'seeded53.png' } as never });
      await useAppStore.getState().downloadWorkshopItem('7770002001');
      fireProgress('7770002001');
      expect(useAppStore.getState().downloadsById['7770002001']?.previewUrl).toBe('seeded53.png');
      // The seeded preview survives a later preview-less progress step too.
      fireProgress('7770002001', 33);
      expect(useAppStore.getState().downloadsById['7770002001']?.previewUrl).toBe('seeded53.png');
      // Exact ?id= URL match seeds under the INSPECTED bare id (progress events carry the bare id).
      useAppStore.setState({ inspectedWorkshop: { workshopId: '7770002021', title: 'Seed53b', previewUrl: 'exact53.png' } as never });
      await useAppStore.getState().downloadWorkshopItem('https://steamcommunity.com/sharedfiles/filedetails/?id=7770002021');
      fireProgress('7770002021');
      expect(useAppStore.getState().downloadsById['7770002021']?.previewUrl).toBe('exact53.png');
      // Prefix lookalike (?id=…20211 vs inspected …2021): NO seeding.
      useAppStore.setState({ inspectedWorkshop: { workshopId: '7770002041', title: 'Seed53c', previewUrl: 'prefix53.png' } as never });
      await useAppStore.getState().downloadWorkshopItem('https://steamcommunity.com/sharedfiles/filedetails/?id=77700020411');
      fireProgress('77700020411');
      expect(useAppStore.getState().downloadsById['77700020411']?.previewUrl).toBeNull();
      // A different bare id while another item is inspected: NO seeding.
      useAppStore.setState({ inspectedWorkshop: { workshopId: '7770002051', title: 'Seed53d', previewUrl: 'other53.png' } as never });
      await useAppStore.getState().downloadWorkshopItem('7770002099');
      fireProgress('7770002099');
      expect(useAppStore.getState().downloadsById['7770002099']?.previewUrl).toBeNull();
    } finally {
      useAppStore.setState({ inspectedWorkshop: null });
      try { cleanup(); } catch { /* harness cleanup */ }
    }
  });

  it('round-53 #91 loadGuestAvailability SLICE COMPOSITION: known verdicts are filtered BEFORE the 30-slice (a known id inside the first 30 does not consume a probe slot; the 31st unknown is the one sliced out)', async () => {
    const guestCalls: string[][] = [];
    invokeMock.mockImplementation(async (cmd: string, args?: unknown) => {
      if (cmd === 'steam_guest_availability') {
        const wanted = (args as { workshopIds: string[] }).workshopIds;
        guestCalls.push([...wanted]);
        return Object.fromEntries(wanted.map((id) => [id, 'available']));
      }
      return responses[cmd] ?? null;
    });
    // Known id FIRST, then 31 fresh: the probe is exactly the first 30 FRESH ids.
    const freshA = Array.from({ length: 31 }, (_, i) => String(9100000 + i));
    useAppStore.setState({ guestAvailability: { '9000011': 'available' } });
    await useAppStore.getState().loadGuestAvailability(['9000011', ...freshA]);
    expect(guestCalls).toEqual([freshA.slice(0, 30)]);
    expect(useAppStore.getState().guestAvailability[freshA[29]]).toBe('available');
    expect(useAppStore.getState().guestAvailability[freshA[30]]).toBeUndefined();
    // Known id at position 30 (after 30 fresh): still filtered pre-slice, so a
    // trailing 31st fresh id is sliced out and the known id is never probed.
    const freshB = Array.from({ length: 31 }, (_, i) => String(9200000 + i));
    useAppStore.setState({ guestAvailability: { '9000012': 'unavailable' } });
    guestCalls.length = 0;
    await useAppStore.getState().loadGuestAvailability([...freshB.slice(0, 30), '9000012', freshB[30]]);
    expect(guestCalls).toEqual([freshB.slice(0, 30)]);
    expect(useAppStore.getState().guestAvailability[freshB[30]]).toBeUndefined();
  });

  it('round-53 #91 initAppListeners THROWING-UNLISTEN cleanup (listen-reject path): one fulfilled unlisten THROWS — every other fulfilled listener is still unlistened exactly once and the ORIGINAL listen rejection propagates by identity', async () => {
    const listenMock = listenMockImport as unknown as ReturnType<typeof vi.fn>;
    const listenSentinel = new Error('listen exploded53');
    const unlistenSentinel = new Error('unlisten exploded53');
    const baseImpl = async (event: string, cb: (e: { payload: unknown }) => void) => {
      listeners.set(event, cb);
      const un = vi.fn();
      unlistenSpies.push(un);
      return un;
    };
    let registered = 0;
    listenMock.mockImplementation(async (event: string, cb: (e: { payload: unknown }) => void) => {
      if (event === 'wallpaper://error') throw listenSentinel;
      listeners.set(event, cb);
      registered += 1;
      const un = registered === 2 ? vi.fn(() => { throw unlistenSentinel; }) : vi.fn();
      unlistenSpies.push(un);
      return un;
    });
    try {
      await expect(useAppStore.getState().initAppListeners()).rejects.toBe(listenSentinel);
    } finally {
      listenMock.mockImplementation(baseImpl);
    }
    expect(unlistenSpies.length).toBeGreaterThan(3);
    for (const un of unlistenSpies) expect(un).toHaveBeenCalledTimes(1);
  });

  it('round-53 #91 initAppListeners THROWING-UNLISTEN cleanup (refreshAll-reject path): one unlisten THROWS during the failure cleanup — all others still run exactly once and the ORIGINAL refreshAll rejection propagates by identity', async () => {
    const listenMock = listenMockImport as unknown as ReturnType<typeof vi.fn>;
    const refreshSentinel = { boom: 'refresh53' };
    const unlistenSentinel = new Error('unlisten exploded53b');
    const baseImpl = async (event: string, cb: (e: { payload: unknown }) => void) => {
      listeners.set(event, cb);
      const un = vi.fn();
      unlistenSpies.push(un);
      return un;
    };
    let registered = 0;
    listenMock.mockImplementation(async (event: string, cb: (e: { payload: unknown }) => void) => {
      listeners.set(event, cb);
      registered += 1;
      const un = registered === 2 ? vi.fn(() => { throw unlistenSentinel; }) : vi.fn();
      unlistenSpies.push(un);
      return un;
    });
    const realRefreshAll = useAppStore.getState().refreshAll;
    useAppStore.setState({ refreshAll: (async () => { throw refreshSentinel; }) as never });
    try {
      await expect(useAppStore.getState().initAppListeners()).rejects.toBe(refreshSentinel);
    } finally {
      listenMock.mockImplementation(baseImpl);
      useAppStore.setState({ refreshAll: realRefreshAll });
    }
    expect(unlistenSpies.length).toBeGreaterThan(3);
    for (const un of unlistenSpies) expect(un).toHaveBeenCalledTimes(1);
  });

  it('round-53 #91 initAppListeners THROWING-UNLISTEN cleanup (success-path returned cleanup): the cleanup invokes EVERY unlisten exactly once even when one throws, and does not itself throw', async () => {
    const listenMock = listenMockImport as unknown as ReturnType<typeof vi.fn>;
    const unlistenSentinel = new Error('unlisten exploded53c');
    const baseImpl = async (event: string, cb: (e: { payload: unknown }) => void) => {
      listeners.set(event, cb);
      const un = vi.fn();
      unlistenSpies.push(un);
      return un;
    };
    let registered = 0;
    listenMock.mockImplementation(async (event: string, cb: (e: { payload: unknown }) => void) => {
      listeners.set(event, cb);
      registered += 1;
      const un = registered === 2 ? vi.fn(() => { throw unlistenSentinel; }) : vi.fn();
      unlistenSpies.push(un);
      return un;
    });
    let cleanup: (() => void) | undefined;
    try {
      cleanup = await useAppStore.getState().initAppListeners();
    } finally {
      listenMock.mockImplementation(baseImpl);
    }
    expect(unlistenSpies.length).toBeGreaterThan(3);
    expect(() => cleanup!()).not.toThrow();
    for (const un of unlistenSpies) expect(un).toHaveBeenCalledTimes(1);
  });
});

describe('round-54 #91 store legs', () => {
  it('round-54 #91 importBackup SUPERSEDED-RERUN + BOUNDED: a refresh flight superseded by a newer load re-runs the refresh until one flight lands; a flight superseded on EVERY attempt resolves after exactly 3 attempts (bounded, summary still returned)', async () => {
    const summary = { settings: true, playlists: 1, favorites: 2, wallpapers: 3, missingWorkshopIds: ['9'] };
    invokeMock.mockImplementation(async (cmd: string) => (cmd === 'backup_import' ? summary : responses[cmd] ?? null));
    const realRefreshAll = useAppStore.getState().refreshAll;
    try {
      // Leg 1 — superseded once, then landed: flight 1 is gated; a real
      // newer load supersedes it (bumps loadAllSeq); releasing flight 1
      // must RE-RUN the refresh (stub call 2), which lands unstale.
      let stubCalls = 0;
      let releaseFirst!: () => void;
      const firstGate = new Promise<void>((resolve) => { releaseFirst = resolve; });
      useAppStore.setState({
        refreshAll: (async () => {
          stubCalls += 1;
          if (stubCalls === 1) await firstGate;
        }) as never,
      });
      const importing = useAppStore.getState().importBackup('/tmp/r54-import.json');
      await vi.waitFor(() => expect(stubCalls).toBe(1));
      await realRefreshAll(); // the superseding newer load lands
      releaseFirst();
      await expect(importing).resolves.toEqual(summary);
      expect(stubCalls).toBe(2); // exactly one rerun, then landed → break

      // Leg 2 — superseded on EVERY attempt: bounded to 3 flights, then
      // resolve anyway with the summary (never stranded, no 4th flight).
      stubCalls = 0;
      const gates: Array<() => void> = [];
      useAppStore.setState({
        refreshAll: (async () => {
          stubCalls += 1;
          await new Promise<void>((resolve) => { gates.push(resolve); });
        }) as never,
      });
      const importingBounded = useAppStore.getState().importBackup('/tmp/r54-import-bounded.json');
      for (let attempt = 0; attempt < 3; attempt += 1) {
        await vi.waitFor(() => expect(stubCalls).toBe(attempt + 1));
        await realRefreshAll(); // supersede this attempt's flight
        gates[attempt]!();
      }
      await expect(importingBounded).resolves.toEqual(summary);
      expect(stubCalls).toBe(3); // bounded: no 4th attempt fired
    } finally {
      useAppStore.setState({ refreshAll: realRefreshAll });
    }
    expect(useAppStore.getState().refreshAll).toBe(realRefreshAll);
  });

  it('round-54 #91 settings://changed CAPTURE-SNAPSHOT mutation: mutating the raw event payload after arrival (before the deferred flush) never leaks into the landed settings (arrival-time snapshot copy)', async () => {
    let releaseRead!: () => void;
    const readGate = new Promise<void>((resolve) => { releaseRead = resolve; });
    invokeMock.mockImplementation(async (cmd: string) => {
      if (cmd === 'settings_get') {
        await readGate;
        return { fpsCap: 30, transitionType: 'crossfade' };
      }
      return responses[cmd] ?? null;
    });
    const init = useAppStore.getState().initAppListeners();
    await vi.waitFor(() => expect(listeners.has('settings://changed')).toBe(true));
    const payload: Record<string, unknown> = { fpsCap: 111, transitionType: 'crossfade' };
    listeners.get('settings://changed')!({ payload });
    // Hostile sender mutates the SAME object after the handler captured it:
    payload.fpsCap = 999;
    payload.maxPhotoCacheBytes = 123456789;
    payload.transitionType = 'mutated-after-arrival';
    releaseRead();
    await init;
    const landed = useAppStore.getState().settings!;
    expect(landed).toMatchObject({ fpsCap: 111, transitionType: 'crossfade' });
    expect(landed.fpsCap).not.toBe(999);
    expect((landed as unknown as Record<string, unknown>).maxPhotoCacheBytes).toBeUndefined();
    expect(landed).not.toBe(payload);
  });

  it('round-54 #91 full refreshAll SETTINGS IDENTITY: the landed settings are a guarded snapshot copy, never the backend resolution object (full + light twins; post-land mutation of the resolution cannot leak)', async () => {
    const backendSettings: Record<string, unknown> = { fpsCap: 61, transitionType: 'crossfade' };
    invokeMock.mockImplementation(async (cmd: string) => (cmd === 'settings_get' ? backendSettings : responses[cmd] ?? null));
    await useAppStore.getState().refreshAll();
    const landed = useAppStore.getState().settings!;
    expect(landed).toEqual(backendSettings);
    expect(landed).not.toBe(backendSettings);
    backendSettings.fpsCap = 999;
    expect(useAppStore.getState().settings?.fpsCap).toBe(61);
    // Light twin: same snapshot-copy identity rule.
    const backendLight: Record<string, unknown> = { fpsCap: 62, transitionType: 'crossfade' };
    invokeMock.mockImplementation(async (cmd: string) => (cmd === 'settings_get' ? backendLight : responses[cmd] ?? null));
    await useAppStore.getState().refreshAll({ light: true });
    expect(useAppStore.getState().settings).toEqual(backendLight);
    expect(useAppStore.getState().settings).not.toBe(backendLight);
    backendLight.fpsCap = 888;
    expect(useAppStore.getState().settings?.fpsCap).toBe(62);
  });

  const throwingIdEntry = (message: string): Record<string, unknown> => {
    const entry: Record<string, unknown> = {};
    Object.defineProperty(entry, 'wallpaperId', {
      configurable: true,
      get() { throw new Error(message); },
    });
    return entry;
  };

  it('round-54 #91 HOSTILE capturePendingWrites: hostile current wallpaper entries (throwing wallpaperId getter, null, non-string id) are SKIPPED by the fetch-start capture — the load still resolves and the listed wallpaper lands', async () => {
    useAppStore.setState({
      wallpapers: [
        throwingIdEntry('hostile capture54'),
        null,
        { wallpaperId: 42 },
        { wallpaperId: 'workshop:1', userProperties: {}, adjustments: {} },
      ] as never,
    });
    await expect(useAppStore.getState().refreshAll()).resolves.toBeUndefined();
    expect(useAppStore.getState().loaded).toBe(true);
    expect(useAppStore.getState().wallpapers.map((w) => w.wallpaperId)).toEqual(['workshop:1']);
  });

  it('round-54 #91 HOSTILE presentAtStart (syncLocalSteamFolders): a throwing wallpaperId entry in the current list cannot abort the scan — hostile entries are skipped, the authoritative scan lands', async () => {
    const hostile = throwingIdEntry('hostile present54');
    useAppStore.setState({
      wallpapers: [
        hostile,
        { wallpaperId: 'workshop:2', userProperties: {}, adjustments: {} },
      ] as never,
    });
    responses.steam_sync_local_folders = [];
    try {
      await expect(useAppStore.getState().syncLocalSteamFolders()).resolves.toBeUndefined();
      // Local-only preservation: hostile (unreadable id) and workshop:2
      // (absent from the scan) both survive by identity/readable id.
      const landed = useAppStore.getState().wallpapers;
      expect(landed).toHaveLength(2);
      expect(landed.indexOf(hostile as never)).toBeGreaterThanOrEqual(0);
      expect(landed.map((w) => { try { return w.wallpaperId; } catch { return 'hostile'; } }).sort())
        .toEqual(['hostile', 'workshop:2']);
    } finally {
      responses.steam_sync_local_folders = [];
    }
  });

  it('round-54 #91 HOSTILE scrub: a throwing wallpaperId entry and a throwing-items playlist are skipped/kept by identity while the delete scrub still lands for every readable entry (target removed, emptied playlist dropped + selection repaired, display falls back)', async () => {
    const hostileWallpaper = throwingIdEntry('hostile scrub54');
    const hostilePlaylist: Record<string, unknown> = { playlistId: 'pl-hostile54', name: 'Hostile', mode: 'mixed', intervalSeconds: 60 };
    Object.defineProperty(hostilePlaylist, 'items', {
      configurable: true,
      get() { throw new Error('hostile playlist items54'); },
    });
    useAppStore.setState({
      wallpapers: [
        { wallpaperId: 'workshop:del54', userProperties: {}, adjustments: {} },
        hostileWallpaper,
        { wallpaperId: 'workshop:keep54', userProperties: {}, adjustments: {} },
      ] as never,
      playlists: [
        { playlistId: 'pl-keep54', name: 'Keep', mode: 'mixed', intervalSeconds: 60, items: [{ kind: 'workshop', wallpaperId: 'workshop:del54' }, { kind: 'workshop', wallpaperId: 'workshop:keep54' }] },
        hostilePlaylist,
        { playlistId: 'pl-emptied54', name: 'Emptied', mode: 'mixed', intervalSeconds: 60, items: [{ kind: 'workshop', wallpaperId: 'workshop:del54' }] },
      ] as never,
      selectedPlaylistId: 'pl-emptied54',
      monitors: [
        { monitorId: 'M1', userPaused: false, activeSource: { kind: 'workshop', wallpaperId: 'workshop:del54' }, activeWallpaperId: 'workshop:del54' },
      ] as never,
    });
    await expect(useAppStore.getState().deleteWallpaper('workshop:del54')).resolves.toBeUndefined();
    const s = useAppStore.getState();
    // Target gone; the unreadable entry is KEPT by identity (unprovable ≠
    // the deleted id), the readable survivor kept.
    expect(s.wallpapers.indexOf(hostileWallpaper as never)).toBeGreaterThanOrEqual(0);
    expect(s.wallpapers.map((w) => { try { return w.wallpaperId; } catch { return 'hostile'; } })).toEqual(['hostile', 'workshop:keep54']);
    // Playlists: keeper scrubbed to the survivor, hostile kept by identity,
    // emptied playlist dropped.
    expect(s.playlists.indexOf(hostilePlaylist as never)).toBeGreaterThanOrEqual(0);
    expect(s.playlists.map((p) => p.playlistId)).toEqual(['pl-keep54', 'pl-hostile54']);
    expect(s.playlists[0].items).toEqual([{ kind: 'workshop', wallpaperId: 'workshop:keep54' }]);
    expect(s.selectedPlaylistId).toBeNull();
    expect(s.monitors[0]).toMatchObject({ activeSource: { kind: 'photo_api' }, activeWallpaperId: null });
  });
});

describe('round-54 #94 store legs', () => {
  it('round-54 #94 updateSettings PUBLISH identity: the published settings are a guarded snapshot copy — never the settings_get resolution object and never the caller patch object; post-land mutation of either cannot leak into state', async () => {
    const backendRead: Record<string, unknown> = { fpsCap: 99, transitionType: 'crossfade' };
    invokeMock.mockImplementation(async (cmd: string) => {
      if (cmd === 'settings_update') return null;
      if (cmd === 'settings_get') return backendRead;
      return responses[cmd] ?? null;
    });
    useAppStore.setState({ settings: { fpsCap: 30, transitionType: 'crossfade' } as never });
    const patch: Record<string, unknown> = { fpsCap: 99 };
    await useAppStore.getState().updateSettings(patch as never);
    const landed = useAppStore.getState().settings!;
    expect(landed).toMatchObject({ fpsCap: 99, transitionType: 'crossfade' });
    expect(landed).not.toBe(backendRead);
    expect(landed).not.toBe(patch);
    backendRead.fpsCap = 555;
    patch.fpsCap = 444;
    expect(useAppStore.getState().settings?.fpsCap).toBe(99); // neither mutation leaks
  });
});

describe('round-55 #91 store legs', () => {
  const throwingIdEntry = (message: string): Record<string, unknown> => {
    const entry: Record<string, unknown> = {};
    Object.defineProperty(entry, 'wallpaperId', {
      configurable: true,
      get() { throw new Error(message); },
    });
    return entry;
  };
  const safeIds = (list: unknown[]) => list.map((w) => {
    try { return (w as { wallpaperId?: unknown } | null)?.wallpaperId ?? null; } catch { return 'hostile'; }
  });

  it('round-55 #91 importBackup COMMIT-EPOCH witness: a gated load started BEFORE the restore commit keeps its pre-restore settings snapshot OUT (stale by the commit bump) while the identical gated load with no intervening commit lands it — the epoch bump alone decides', async () => {
    const summary = { settings: true, playlists: 0, favorites: 0, wallpapers: 1, missingWorkshopIds: [] };
    let settingsCalls = 0;
    let gateAt = -1;
    let releaseGate!: () => void;
    const gate = new Promise<void>((resolve) => { releaseGate = resolve; });
    invokeMock.mockImplementation(async (cmd: string) => {
      if (cmd === 'settings_get') {
        settingsCalls += 1;
        if (settingsCalls === gateAt) await gate;
        return { fpsCap: 111, transitionType: 'crossfade' };
      }
      if (cmd === 'backup_import') return summary;
      return responses[cmd] ?? null;
    });
    const realRefreshAll = useAppStore.getState().refreshAll;
    try {
      // Control leg: gated light load, NO commit during the flight → lands 111.
      useAppStore.setState({ settings: { fpsCap: 30, transitionType: 'crossfade' } as never });
      gateAt = settingsCalls + 1;
      const control = useAppStore.getState().refreshAll({ light: true });
      await vi.waitFor(() => expect(settingsCalls).toBe(gateAt));
      expect(useAppStore.getState().settings?.fpsCap).toBe(30); // nothing landed early
      releaseGate();
      await control;
      expect(useAppStore.getState().settings?.fpsCap).toBe(111); // control lands

      // Witness leg: same gated load, but importBackup COMMITS (backup_import
      // resolves) during the flight — its commit-epoch bump stale-checks the
      // in-flight snapshot even though no newer load supersedes it (the
      // import's own refresh is stubbed to a no-op so loadAllSeq never moves).
      useAppStore.setState({ settings: { fpsCap: 30, transitionType: 'crossfade' } as never });
      gateAt = settingsCalls + 1;
      const gated = useAppStore.getState().refreshAll({ light: true });
      await vi.waitFor(() => expect(settingsCalls).toBe(gateAt));
      useAppStore.setState({ refreshAll: (async () => {}) as never });
      await expect(useAppStore.getState().importBackup('/tmp/r55-epoch.json')).resolves.toEqual(summary);
      useAppStore.setState({ refreshAll: realRefreshAll });
      releaseGate();
      await gated;
      expect(useAppStore.getState().loaded).toBe(true);
      expect(useAppStore.getState().settings?.fpsCap).toBe(30); // epoch-staled: 111 never landed
    } finally {
      try { releaseGate(); } catch { /* keep restoring */ }
      useAppStore.setState({ refreshAll: realRefreshAll });
    }
    expect(useAppStore.getState().refreshAll).toBe(realRefreshAll);
  });

  it('round-55 #91 tombstone-blocked NO-BUMP witness: a gated load in flight while a tombstone-blocked wallpaper://changed arrives still lands its monitors/photo slices (the blocked event bumped no landed seq) and the deleted wallpaper is neither resurrected nor re-sourced onto the monitor', async () => {
    const cleanup = await useAppStore.getState().initAppListeners();
    const DEL = 'workshop:del55x';
    useAppStore.setState({
      wallpapers: [{ wallpaperId: DEL, title: 'Del55x', userProperties: {}, adjustments: {} }] as never,
      monitors: [{ monitorId: 'M1', userPaused: false, activeSource: { kind: 'workshop', wallpaperId: DEL }, activeWallpaperId: DEL }] as never,
      playlists: [],
    });
    try {
      await useAppStore.getState().deleteWallpaper(DEL); // settles: tombstone stands, monitor scrubbed to Photos
      expect(useAppStore.getState().wallpapers.map((w) => w.wallpaperId)).not.toContain(DEL);
      expect(useAppStore.getState().monitors[0].activeSource).toEqual({ kind: 'photo_api' });
      // Gated light load: monitors_list held at a gate.
      let releaseMonitors!: () => void;
      const monitorsGate = new Promise<void>((resolve) => { releaseMonitors = resolve; });
      let monitorsEntered = false;
      invokeMock.mockImplementation(async (cmd: string) => {
        if (cmd === 'monitors_list') {
          monitorsEntered = true;
          await monitorsGate;
          return [{ monitorId: 'M1', userPaused: true, volume: 0.42, activeSource: { kind: 'photo_api' }, activeWallpaperId: null }];
        }
        if (cmd === 'photo_get_status') return { ...status, cachedBytes: 424242 };
        if (cmd === 'library_list_wallpapers') return [];
        return responses[cmd] ?? null;
      });
      const loading = useAppStore.getState().refreshAll({ light: true });
      await vi.waitFor(() => expect(monitorsEntered).toBe(true));
      // Tombstone-blocked stale event DURING the gated flight.
      listeners.get('wallpaper://changed')!({
        payload: {
          monitorId: 'M1',
          source: { kind: 'workshop', wallpaperId: DEL },
          currentItem: { wallpaperId: DEL, title: 'Zombie55x', type: 'video' },
          transitionUsed: 'crossfade',
        } as never,
      });
      // Blocked: no resurrection, no monitor revert (immediate witnesses).
      expect(useAppStore.getState().wallpapers.map((w) => w.wallpaperId)).not.toContain(DEL);
      expect(useAppStore.getState().monitors[0].activeSource).toEqual({ kind: 'photo_api' });
      releaseMonitors();
      await loading;
      // No-bump witness: the gated snapshot LANDS (a bump would have stale-dropped it).
      expect(useAppStore.getState().loaded).toBe(true);
      expect(useAppStore.getState().monitors[0].userPaused).toBe(true);
      expect(useAppStore.getState().monitors[0].volume).toBe(0.42);
      expect(useAppStore.getState().photoStatus?.cachedBytes).toBe(424242);
      expect(useAppStore.getState().wallpapers.map((w) => w.wallpaperId)).not.toContain(DEL);
      expect(useAppStore.getState().monitors[0].activeSource).toEqual({ kind: 'photo_api' });
    } finally {
      try { cleanup(); } catch { /* harness cleanup */ }
    }
  });

  it('round-55 #91 sync-throw refreshAll legs: importBackup retries a SYNCHRONOUSLY throwing refreshAll within its bound (summary still resolves, loadFailed flagged, exactly 3 calls); a sync-throw-then-real twin lands clean; initAppListeners propagates a sync-throw refreshAll by identity with every unlisten run', async () => {
    const summary = { settings: true, playlists: 1, favorites: 0, wallpapers: 0, missingWorkshopIds: [] };
    invokeMock.mockImplementation(async (cmd: string) => (cmd === 'backup_import' ? summary : responses[cmd] ?? null));
    const realRefreshAll = useAppStore.getState().refreshAll;
    const sentinel = new Error('sync refresh exploded55');
    try {
      // Always sync-throws: bounded to 3 attempts, summary returned, loadFailed set.
      let calls = 0;
      useAppStore.setState({ refreshAll: (() => { calls += 1; throw sentinel; }) as never });
      await expect(useAppStore.getState().importBackup('/tmp/r55-sync.json')).resolves.toEqual(summary);
      expect(calls).toBe(3);
      expect(useAppStore.getState().loadFailed).toBe(true);
      // Sync-throw once, then the real refresh lands: 2 calls, failure cleared.
      calls = 0;
      useAppStore.setState({
        refreshAll: ((options?: never) => {
          calls += 1;
          if (calls === 1) throw sentinel;
          return realRefreshAll(options);
        }) as never,
      });
      await expect(useAppStore.getState().importBackup('/tmp/r55-sync2.json')).resolves.toEqual(summary);
      expect(calls).toBe(2);
      expect(useAppStore.getState().loadFailed).toBe(false);
    } finally {
      useAppStore.setState({ refreshAll: realRefreshAll });
    }
    expect(useAppStore.getState().refreshAll).toBe(realRefreshAll);
    // initAppListeners sync-throw twin: original propagates by identity, all unlistens run once.
    const sentinelObj = { boom: 'sync-init55' };
    useAppStore.setState({ refreshAll: (() => { throw sentinelObj; }) as never });
    try {
      await expect(useAppStore.getState().initAppListeners()).rejects.toBe(sentinelObj);
    } finally {
      useAppStore.setState({ refreshAll: realRefreshAll });
    }
    expect(unlistenSpies.length).toBeGreaterThan(3);
    for (const un of unlistenSpies) expect(un).toHaveBeenCalledTimes(1);
  });

  it('round-55 #91 HOSTILE capturePendingWrites with a PENDING write: hostile current entries are skipped by the fetch-start capture while the pending debounced prop edit on the readable entry survives the gated landing (other listed fields still win)', async () => {
    const target = 'workshop:cap55';
    useAppStore.setState({
      wallpapers: [
        { wallpaperId: target, userProperties: { rain_speed: 1, other: 'local' }, adjustments: {} },
      ] as never,
    });
    let releaseProp!: () => void;
    const propGate = new Promise<void>((resolve) => { releaseProp = resolve; });
    let releaseList!: (listed: unknown) => void;
    const listGate = new Promise<unknown>((resolve) => { releaseList = resolve; });
    invokeMock.mockImplementation(async (cmd: string) => {
      if (cmd === 'monitor_update_property') { await propGate; return null; }
      if (cmd === 'library_list_wallpapers') return listGate;
      return responses[cmd] ?? null;
    });
    try {
      const writing = useAppStore.getState().updateWallpaperProperty(target, 'rain_speed', 9.9);
      const optimistic = useAppStore.getState().wallpapers.find((w) => w.wallpaperId === target)!;
      expect(optimistic.userProperties.rain_speed).toBe(9.9);
      await vi.waitFor(() => expect(invokeMock.mock.calls.some(([cmd]) => cmd === 'monitor_update_property')).toBe(true));
      // Hostile entries join the CURRENT list only now (after the pending
      // write exists): the fetch-start capture must skip them without
      // losing the readable entry's pending-write snapshot.
      useAppStore.setState({
        wallpapers: [
          throwingIdEntry('hostile cap55'),
          optimistic,
          null,
          { wallpaperId: 42 },
        ] as never,
      });
      const loading = useAppStore.getState().refreshAll({ light: true });
      await vi.waitFor(() => expect(invokeMock.mock.calls.some(([cmd]) => cmd === 'library_list_wallpapers')).toBe(true));
      releaseList([{ wallpaperId: target, userProperties: { rain_speed: 1, other: 'listed' }, adjustments: {} }]);
      await expect(loading).resolves.toBeUndefined();
      expect(useAppStore.getState().loaded).toBe(true);
      const landed = useAppStore.getState().wallpapers.find((w) => { try { return w.wallpaperId === target; } catch { return false; } })!;
      expect(landed.userProperties.rain_speed).toBe(9.9); // pending write preserved through the capture
      expect(landed.userProperties.other).toBe('listed'); // non-pending field takes the snapshot
      releaseProp();
      await writing; // settles clean: nothing leaks pending into later tests
    } finally {
      try { releaseProp(); } catch { /* keep restoring */ }
      try { releaseList([]); } catch { /* keep restoring */ }
    }
  });

  it('round-55 #91 HOSTILE optimistic prop write: updateWallpaperProperty with a throwing-id sibling in the current list must still apply optimistically and resolve (the sibling reads as no-match, never an abort) — KEPT prod-owned failure: setLocalWallpaperProperty maps the list with an UNGUARDED wallpaperId read, so the hostile sibling aborts the optimistic set and the write rejects before it ever debounces', async () => {
    const target = 'workshop:cap55b';
    useAppStore.setState({
      wallpapers: [
        throwingIdEntry('hostile cap55b'),
        { wallpaperId: target, userProperties: { rain_speed: 1 }, adjustments: {} },
      ] as never,
    });
    invokeMock.mockImplementation(async (cmd: string) => responses[cmd] ?? null);
    const writing = useAppStore.getState().updateWallpaperProperty(target, 'rain_speed', 9.9);
    const guarded = writing.catch(() => undefined); // swallow only for cleanup swallowing below
    try {
      expect(useAppStore.getState().wallpapers.find((w) => { try { return w.wallpaperId === target; } catch { return false; } })?.userProperties.rain_speed).toBe(9.9);
      await expect(writing).resolves.toBeUndefined();
    } finally {
      await guarded;
    }
  });

  it('round-55 #91 HOSTILE mergeNewWallpapers/upsertWallpaper: throwing-id/title entries, null/primitive entries and duplicate ids never abort the merge — hostile listed entries dedupe by their captured undefined id, existing hostile entries are kept by upsert, and a non-array listed reads as no-op', () => {
    const hostileA = throwingIdEntry('hostile merge55a');
    const hostileB = throwingIdEntry('hostile merge55b');
    const hostileC = throwingIdEntry('hostile merge55c');
    const titleThrower: Record<string, unknown> = { wallpaperId: 'workshop:ctitle55' };
    Object.defineProperty(titleThrower, 'title', {
      configurable: true,
      get() { throw new Error('hostile title55'); },
    });
    const current = [
      hostileA,
      { wallpaperId: 'workshop:a55', title: 'Alpha55', userProperties: {}, adjustments: {} },
    ] as never[];
    const listed = [
      hostileB,
      { wallpaperId: 'workshop:b55', title: 'Beta55', userProperties: {}, adjustments: {} },
      null,
      'primitive55',
      { wallpaperId: 'workshop:b55', title: 'BetaDup55', userProperties: {}, adjustments: {} },
      hostileC,
      titleThrower,
    ] as never[];
    let merged: ReturnType<typeof mergeNewWallpapers>;
    expect(() => { merged = mergeNewWallpapers(current, listed); }).not.toThrow();
    // current(2) + b(1) + title-thrower(1); EVERY undefined-id listed entry
    // (hostileB/C, null, primitive) dedupes against the current hostile
    // entry's captured undefined id.
    expect(merged!).toHaveLength(4);
    expect(safeIds(merged! as unknown[]).sort()).toEqual(['hostile', 'workshop:a55', 'workshop:b55', 'workshop:ctitle55']);
    expect(merged!.find((w) => { try { return w.wallpaperId === 'workshop:b55'; } catch { return false; } })?.title).toBe('Beta55'); // first wins
    expect(merged!.indexOf(hostileA as never)).toBeGreaterThanOrEqual(0); // existing hostile kept by identity
    expect(merged!.indexOf(hostileB as never)).toBe(-1); // listed hostile deduped by captured undefined id
    // Non-array listed: current returned unchanged (identity).
    expect(mergeNewWallpapers(current, null as never)).toBe(current);
    expect(mergeNewWallpapers(current, undefined as never)).toBe(current);
    // Non-array current: no throw escapes the merge helper.
    expect(() => mergeNewWallpapers(null as never, listed)).not.toThrow();

    // upsertWallpaper hostile twins.
    const base = [
      hostileA,
      { wallpaperId: 'workshop:a55', title: 'Alpha55', userProperties: {}, adjustments: {} },
    ] as never[];
    const replaced = upsertWallpaper(base, { wallpaperId: 'workshop:a55', title: 'Alpha2-55', userProperties: {}, adjustments: {} } as never);
    expect(replaced).toHaveLength(2);
    expect(replaced.indexOf(hostileA as never)).toBeGreaterThanOrEqual(0); // hostile existing kept (non-match)
    expect(replaced.find((w) => { try { return w.wallpaperId === 'workshop:a55'; } catch { return false; } })?.title).toBe('Alpha2-55');
    const withHostileItem = upsertWallpaper(base, hostileB as never);
    expect(withHostileItem.indexOf(hostileB as never)).toBeGreaterThanOrEqual(0); // hostile item inserted
    expect(withHostileItem.indexOf(hostileA as never)).toBe(-1); // undefined-id existing dropped as the same captured id
    expect(() => upsertWallpaper(base, null as never)).not.toThrow();
    expect(upsertWallpaper(null as never, { wallpaperId: 'workshop:x55', title: 'X55' } as never))
      .toEqual([{ wallpaperId: 'workshop:x55', title: 'X55' }]);
  });

  it('round-55 #91 HOSTILE presentAtStart (recoverFromWriteError): a throwing-id entry in the current list cannot abort the recovery capture — the re-list still lands (failed item rolled back, new item added)', async () => {
    const hostile = throwingIdEntry('hostile recover55');
    useAppStore.setState({
      wallpapers: [
        hostile,
        { wallpaperId: 'workshop:rec55', userProperties: { rain_speed: 5 }, adjustments: {} },
      ] as never,
    });
    responses.library_list_wallpapers = [
      { wallpaperId: 'workshop:rec55', userProperties: { rain_speed: 1 }, adjustments: {} },
      { wallpaperId: 'workshop:recnew55', userProperties: {}, adjustments: {} },
    ];
    try {
      await expect(useAppStore.getState().recoverFromWriteError(new Error('write exploded55'), 'workshop:rec55')).resolves.toBeUndefined();
      expect(useAppStore.getState().writeError).toContain('write exploded55');
      const ids = safeIds(useAppStore.getState().wallpapers as unknown[]);
      expect(ids).toContain('workshop:rec55');
      expect(ids).toContain('workshop:recnew55');
      expect(useAppStore.getState().wallpapers.find((w) => w.wallpaperId === 'workshop:rec55')?.userProperties.rain_speed).toBe(1);
    } finally {
      responses.library_list_wallpapers = [{ wallpaperId: 'workshop:1', userProperties: {}, adjustments: {} }];
    }
  });

  it('round-55 #91 HOSTILE presentAtStart (delete recovery re-list): a throwing-id entry at delete start is skipped by the recovery capture — the row-gone scrub still lands (target gone, hostile + survivor kept) and the original delete error surfaces', async () => {
    const hostile = throwingIdEntry('hostile delrec55');
    const DEL = 'workshop:delrec55';
    useAppStore.setState({
      wallpapers: [
        hostile,
        { wallpaperId: DEL, userProperties: {}, adjustments: {} },
        { wallpaperId: 'workshop:keeprec55', userProperties: {}, adjustments: {} },
      ] as never,
      playlists: [],
      monitors: [{ monitorId: 'M1', userPaused: false, activeSource: { kind: 'photo_api' }, activeWallpaperId: null }] as never,
    });
    invokeMock.mockImplementation(async (cmd: string) => {
      if (cmd === 'library_delete_wallpaper') throw new Error('delete exploded55');
      if (cmd === 'library_list_wallpapers') return [{ wallpaperId: 'workshop:keeprec55', userProperties: {}, adjustments: {} }];
      return responses[cmd] ?? null;
    });
    await expect(useAppStore.getState().deleteWallpaper(DEL)).rejects.toThrow('delete exploded55');
    const wallpapers = useAppStore.getState().wallpapers;
    // Non-stale recovery: the authoritative re-list owns the landed list —
    // the survivor lands, the target is gone, and the unreadable hostile
    // entry (never carried by the re-list) drops with the merge. The
    // witness is that the capture never aborted the recovery: the
    // ORIGINAL delete error surfaces by message and the scrub lands.
    expect(safeIds(wallpapers as unknown[])).toEqual(['workshop:keeprec55']);
    expect(safeIds(wallpapers as unknown[])).not.toContain(DEL);
  });

  it('round-55 #91 HOSTILE presentAtStart (download-completion landing): a throwing-id entry in the current list cannot abort the completion landing — the downloaded wallpaper lands and the hostile entry is preserved', async () => {
    const cleanup = await useAppStore.getState().initAppListeners();
    const hostile = throwingIdEntry('hostile download55');
    responses.library_list_wallpapers = [
      { wallpaperId: 'workshop:5550001', workshopId: '5550001', title: 'Downloaded55', userProperties: {}, adjustments: {} },
    ];
    useAppStore.setState({
      wallpapers: [
        hostile,
        { wallpaperId: 'workshop:keepdl55', userProperties: {}, adjustments: {} },
      ] as never,
    });
    try {
      await useAppStore.getState().downloadWorkshopItem('5550001');
      listeners.get('steam-download://progress')!({
        payload: { workshopId: '5550001', title: 'Downloaded55', progressPercent: 100, state: 'completed' },
      } as never);
      await vi.waitFor(() => expect(useAppStore.getState().wallpapers.some((w) => { try { return w.wallpaperId === 'workshop:5550001'; } catch { return false; } })).toBe(true));
      expect(useAppStore.getState().wallpapers.indexOf(hostile as never)).toBeGreaterThanOrEqual(0);
      expect(safeIds(useAppStore.getState().wallpapers as unknown[])).toContain('workshop:keepdl55');
    } finally {
      try { cleanup(); } catch { /* harness cleanup */ }
      responses.library_list_wallpapers = [{ wallpaperId: 'workshop:1', userProperties: {}, adjustments: {} }];
    }
  });
});

describe('round-56 #91 store legs', () => {
  it('malformed settings_get loadFailed asserts (full + light): a resolved-malformed settings slice (array/null/string/number) soft-fails loadFailed=true with the prior settings kept BY IDENTITY and the load resolving; a healed re-load clears loadFailed and lands the valid settings', async () => {
    for (const light of [false, true] as const) {
      for (const garbage of [[], null, 'not-settings56', 42] as const) {
        const prior = { fpsCap: 30, transitionType: 'prior56' } as never;
        useAppStore.setState({ settings: prior, loadFailed: false, loaded: false });
        responses.settings_get = garbage;
        await expect(useAppStore.getState().refreshAll(light ? { light: true } : {})).resolves.toBeUndefined();
        const failed = useAppStore.getState();
        expect(failed.loadFailed, `${light ? 'light' : 'full'} ${JSON.stringify(garbage)}`).toBe(true);
        expect(failed.settings, `${light ? 'light' : 'full'} ${JSON.stringify(garbage)}`).toBe(prior); // identity kept
        expect(failed.loaded).toBe(true);
        // Recovery: a valid settings_get on the next load clears the flag
        // and lands the new settings (seeded loadFailed=true above proves
        // the clear is a real transition, not a vacuous false).
        responses.settings_get = { fpsCap: 66, transitionType: 'recovered56' };
        await expect(useAppStore.getState().refreshAll(light ? { light: true } : {})).resolves.toBeUndefined();
        const healed = useAppStore.getState();
        expect(healed.loadFailed, `${light ? 'light' : 'full'} recovery`).toBe(false);
        expect(healed.settings).toMatchObject({ fpsCap: 66, transitionType: 'recovered56' });
      }
    }
    delete responses.settings_get;
  });

  it('updateSettings landed-epoch twin: a fresher NON-WRITE landing (backup-import commit bumps settingsLandedSeq) during the GATED verify read suppresses the publish in all three arms — success read, rollback re-read, and both-reads-fail synthesis resolve without overwriting the fresher local settings with the stale snapshot', async () => {
    const summary = {
      settings: true, hotkeysSkipped: false, autostartSkipped: false, refreshFailures: [],
      playlists: 0, favorites: 0, wallpapers: 0, missingWorkshopIds: [],
    };
    // Phase A — SUCCESS read gated; import commit lands during it; the
    // gated read resolves a STALE snapshot: write resolves, no publish.
    {
      useAppStore.setState({ settings: { fpsCap: 30, transitionType: 'keep-trans56' } as never, loaded: true, loadFailed: false });
      let gets = 0;
      let releaseVerify!: (v: unknown) => void;
      const verifyGate = new Promise<unknown>((resolve) => { releaseVerify = resolve; });
      invokeMock.mockImplementation(async (cmd: string) => {
        if (cmd === 'settings_update') return null;
        if (cmd === 'backup_import') return summary;
        if (cmd === 'settings_get') {
          gets += 1;
          if (gets === 1) return verifyGate; // the write's verify read
          return { fpsCap: 120, transitionType: 'restored-trans56' }; // import refresh read
        }
        return responses[cmd] ?? null;
      });
      const write = useAppStore.getState().updateSettings({ fpsCap: 60 } as never);
      await vi.waitFor(() => expect(gets).toBe(1));
      await useAppStore.getState().importBackup('/tmp/restore56.json'); // NON-WRITE landing (landedSeq bump at commit)
      releaseVerify({ fpsCap: 60, transitionType: 'stale-trans56' });
      await expect(write).resolves.toBeUndefined();
      // The stale verify snapshot must NOT publish over the fresher local
      // settings: transitionType stays the pre-write 'keep-trans56' (the
      // optimistic spread), never 'stale-trans56' from the gated read.
      expect(useAppStore.getState().settings).toMatchObject({ fpsCap: 60, transitionType: 'keep-trans56' });
    }
    // Phase B — ROLLBACK re-read gated (verify rejects first); import
    // commit lands during the rollback read; the stale intended re-read
    // resolves the write but publishes nothing.
    {
      useAppStore.setState({ settings: { fpsCap: 30, transitionType: 'keep-trans56' } as never, loaded: true, loadFailed: false });
      let gets = 0;
      let releaseRollback!: (v: unknown) => void;
      const rollbackGate = new Promise<unknown>((resolve) => { releaseRollback = resolve; });
      invokeMock.mockImplementation(async (cmd: string) => {
        if (cmd === 'settings_update') return null;
        if (cmd === 'backup_import') return summary;
        if (cmd === 'settings_get') {
          gets += 1;
          if (gets === 1) throw new Error('verify down56-B');
          if (gets === 2) return rollbackGate; // the rollback re-read
          return { fpsCap: 120, transitionType: 'restored-trans56' };
        }
        return responses[cmd] ?? null;
      });
      const write = useAppStore.getState().updateSettings({ fpsCap: 60 } as never);
      await vi.waitFor(() => expect(gets).toBe(2));
      await useAppStore.getState().importBackup('/tmp/restore56.json');
      releaseRollback({ fpsCap: 60, transitionType: 'stale-trans56' });
      await expect(write).resolves.toBeUndefined();
      expect(useAppStore.getState().settings).toMatchObject({ fpsCap: 60, transitionType: 'keep-trans56' });
    }
    // Phase C — SYNTHESIS arm: both reads fail; the import commit lands
    // during the gated rollback read, so the synthesized intended value
    // must NOT publish over the fresher local settings either.
    {
      useAppStore.setState({ settings: { fpsCap: 30, transitionType: 'keep-trans56' } as never, loaded: true, loadFailed: false });
      let gets = 0;
      let rejectRollback!: (e: unknown) => void;
      const rollbackGate = new Promise<unknown>((_resolve, reject) => { rejectRollback = reject; });
      invokeMock.mockImplementation(async (cmd: string) => {
        if (cmd === 'settings_update') return null;
        if (cmd === 'backup_import') return summary;
        if (cmd === 'settings_get') {
          gets += 1;
          if (gets === 1) throw new Error('verify down56-C');
          if (gets === 2) return rollbackGate;
          return { fpsCap: 120, transitionType: 'restored-trans56' };
        }
        return responses[cmd] ?? null;
      });
      const write = useAppStore.getState().updateSettings({ fpsCap: 60 } as never);
      await vi.waitFor(() => expect(gets).toBe(2));
      await useAppStore.getState().importBackup('/tmp/restore56.json');
      rejectRollback(new Error('rollback down56-C'));
      await expect(write).resolves.toBeUndefined(); // landed write synthesizes + resolves
      expect(useAppStore.getState().settings).toMatchObject({ fpsCap: 60, transitionType: 'keep-trans56' });
    }
  });

  it('pendingDisplayUpdates two-update throwing-first flush leg: TWO wallpaper://changed queued during the gated initial load — the FIRST flush update throws (subscriber) and the SECOND still lands; init resolves (no unlisten teardown), and a post-init event lands immediately (queue flushed, not stranded)', async () => {
    let libCalls = 0;
    let releaseLoad!: () => void;
    const loadGate = new Promise<void>((resolve) => { releaseLoad = resolve; });
    invokeMock.mockImplementation(async (cmd: string) => {
      if (cmd === 'library_list_wallpapers') {
        libCalls += 1;
        if (libCalls === 1) await loadGate;
        return responses.library_list_wallpapers;
      }
      return responses[cmd] ?? null;
    });
    const initPromise = useAppStore.getState().initAppListeners();
    await vi.waitFor(() => expect(listeners.has('wallpaper://changed')).toBe(true));
    await vi.waitFor(() => expect(libCalls).toBe(1)); // initial load in flight, updates queue
    const changed = listeners.get('wallpaper://changed')!;
    changed({ payload: { monitorId: 'M1', source: { kind: 'workshop', wallpaperId: 'workshop:w56a' }, currentItem: { wallpaperId: 'workshop:w56a', title: 'A56' }, transitionUsed: 'crossfade' } as never });
    changed({ payload: { monitorId: 'M1', source: { kind: 'workshop', wallpaperId: 'workshop:w56b' }, currentItem: { wallpaperId: 'workshop:w56b', title: 'B56' }, transitionUsed: 'crossfade' } as never });
    // One-shot throwing subscriber: fires only on the FIRST update's landing.
    let thrown = false;
    const unsubscribe = useAppStore.subscribe((state) => {
      if (thrown) return;
      const src = (state.monitors?.[0] as { activeSource?: { wallpaperId?: unknown } } | undefined)?.activeSource;
      if (src?.wallpaperId === 'workshop:w56a') {
        thrown = true;
        throw new Error('flush subscriber exploded56');
      }
    });
    try {
      releaseLoad();
      await expect(initPromise).resolves.toBeTypeOf('function'); // cleanup fn, no teardown
      expect(thrown).toBe(true); // the first update really threw at flush
      // The SECOND queued update still landed after the throw.
      expect(useAppStore.getState().monitors[0].activeSource).toEqual({ kind: 'workshop', wallpaperId: 'workshop:w56b' });
      expect(unlistenSpies.some((un) => un.mock.calls.length > 0)).toBe(false);
      // Queue flushed (pendingDisplayUpdates = null): a later event lands NOW.
      changed({ payload: { monitorId: 'M1', source: { kind: 'workshop', wallpaperId: 'workshop:w56c' }, currentItem: { wallpaperId: 'workshop:w56c', title: 'C56' }, transitionUsed: 'crossfade' } as never });
      expect(useAppStore.getState().monitors[0].activeSource).toEqual({ kind: 'workshop', wallpaperId: 'workshop:w56c' });
    } finally {
      unsubscribe();
      releaseLoad();
    }
  });

  it('deferred-flush source-mutation leg: mutating the wallpaper://changed SOURCE object after arrival (kind + wallpaperId rewritten while the landing waits behind a delete flight) cannot rewrite the flush — it lands the arrival snapshot source/internal item verbatim', async () => {
    await useAppStore.getState().initAppListeners();
    const target = 'workshop:srcmut56';
    useAppStore.setState({
      wallpapers: [
        { wallpaperId: target, title: 'Original56', type: 'scene', userProperties: {}, adjustments: {} } as never,
        { wallpaperId: 'workshop:other56', title: 'Other56', userProperties: {}, adjustments: {} } as never,
      ],
      monitors: [{ monitorId: 'M1', userPaused: false, activeSource: { kind: 'workshop', wallpaperId: target }, activeWallpaperId: target } as never],
      playlists: [],
    });
    let rejectDelete!: (error: Error) => void;
    const deleteGate = new Promise<never>((_resolve, reject) => { rejectDelete = reject; });
    invokeMock.mockImplementation(async (cmd: string) => {
      if (cmd === 'library_delete_wallpaper') return deleteGate;
      if (cmd === 'library_list_wallpapers') {
        return [{ wallpaperId: 'workshop:other56', title: 'Other56' }, null];
      }
      return responses[cmd] ?? null;
    });
    invokeMock.mockClear();
    const deleting = useAppStore.getState().deleteWallpaper(target);
    await vi.waitFor(() => expect(invokeMock.mock.calls.some(([cmd]) => cmd === 'library_delete_wallpaper')).toBe(true));
    const source: Record<string, unknown> = { kind: 'workshop', wallpaperId: target };
    listeners.get('wallpaper://changed')!({
      payload: {
        monitorId: 'M1',
        source,
        currentItem: { wallpaperId: target, title: 'Deferred56', type: 'video' },
        transitionUsed: 'crossfade',
      } as never,
    });
    // Mutate the SOURCE object after capture: a flush re-reading it would
    // land kind 'none' / the mutated id instead of the arrival snapshot.
    source.kind = 'none';
    source.wallpaperId = 'workshop:mutated56';
    expect(useAppStore.getState().monitors[0].activeSource).toEqual({ kind: 'workshop', wallpaperId: target }); // still deferred
    rejectDelete(new Error('delete exploded56'));
    await expect(deleting).rejects.toThrow('delete exploded56');
    const landedMonitor = useAppStore.getState().monitors[0] as unknown as Record<string, unknown>;
    expect(landedMonitor.activeSource).toEqual({ kind: 'workshop', wallpaperId: target }); // arrival snapshot, not mutated
    expect(landedMonitor.activeWallpaperId).toBe(target);
    expect(useAppStore.getState().wallpapers.find((w) => w.wallpaperId === target)?.title).toBe('Deferred56');
  });

  it('adjustments hostile-sibling leg: a throwing-wallpaperId sibling entry (before AND after the target) cannot abort setLocalWallpaperAdjustments — the target entry updates, hostile/sibling entries keep identity', () => {
    const hostileBefore: Record<string, unknown> = { title: 'HostileBefore56' };
    Object.defineProperty(hostileBefore, 'wallpaperId', {
      configurable: true, enumerable: true,
      get() { throw new Error('hostile id getter exploded56'); },
    });
    const hostileAfter: Record<string, unknown> = { title: 'HostileAfter56' };
    Object.defineProperty(hostileAfter, 'wallpaperId', {
      configurable: true, enumerable: true,
      get() { throw new Error('hostile id getter exploded56'); },
    });
    const target = { wallpaperId: 'workshop:adj56', title: 'Target56', userProperties: {}, adjustments: { volume: 0.1 } };
    const sibling = { wallpaperId: 'workshop:sib56', title: 'Sibling56', userProperties: {}, adjustments: { volume: 0.2 } };
    useAppStore.setState({ wallpapers: [hostileBefore, target, sibling, hostileAfter] as never });
    const adj = { volume: 0.9, muted: true } as never;
    expect(() => useAppStore.getState().setLocalWallpaperAdjustments('workshop:adj56', adj)).not.toThrow();
    const landed = useAppStore.getState().wallpapers as unknown[];
    expect(landed[0]).toBe(hostileBefore);
    expect(landed[2]).toBe(sibling);
    expect(landed[3]).toBe(hostileAfter);
    const landedTarget = landed[1] as { adjustments: unknown };
    expect(landedTarget).not.toBe(target);
    expect(landedTarget.adjustments).toBe(adj);
  });

  it('round-56 #94 nameless playlist PAYLOAD legs (full + light): a playlist_list resolution carrying a nameless entry (missing / non-string name) is malformed as a WHOLE slice — prior playlists kept BY IDENTITY, playlistsLoaded stays false, the load still resolves and every other slice lands; the healed list then lands clean', async () => {
    const good = { playlistId: 'pl-good56', name: 'Good56', mode: 'mixed', intervalSeconds: 60, items: [] };
    for (const light of [false, true] as const) {
      for (const badEntry of [
        { playlistId: 'pl-noname56', mode: 'mixed', intervalSeconds: 60, items: [] },
        { playlistId: 'pl-noname56', name: 42, mode: 'mixed', intervalSeconds: 60, items: [] },
        { playlistId: 'pl-noname56', name: null, mode: 'mixed', intervalSeconds: 60, items: [] },
      ] as const) {
        const prior = [{ playlistId: 'pl-prior56', name: 'Prior56', mode: 'mixed', intervalSeconds: 60, items: [] }] as never;
        useAppStore.setState({ playlists: prior, playlistsLoaded: true, settings: { fpsCap: 30 } as never, loaded: false, loadFailed: false });
        responses.playlist_list = [good, badEntry];
        responses.settings_get = { fpsCap: 66, transitionType: 'landed56' };
        await expect(useAppStore.getState().refreshAll(light ? { light: true } : {})).resolves.toBeUndefined();
        const failed = useAppStore.getState();
        expect(failed.playlists, `${light ? 'light' : 'full'} nameless`).toBe(prior); // identity kept, good entry never lands either
        // Full: the malformed slice settles loaded=false. Light never
        // fetches playlists at all — the gate is simply untouched.
        expect(failed.playlistsLoaded, light ? 'light untouched' : 'full soft-fail').toBe(light ? true : false);
        expect(failed.loaded).toBe(true);
        // Other slices still land around the soft-failed playlists slice.
        expect(failed.settings).toMatchObject({ fpsCap: 66 });
        // Heal: the valid list lands (snapshot copies) and the gate sets.
        responses.playlist_list = [good];
        await expect(useAppStore.getState().refreshAll(light ? { light: true } : {})).resolves.toBeUndefined();
        const healed = useAppStore.getState();
        if (!light) {
          expect(healed.playlistsLoaded).toBe(true);
          expect(healed.playlists.map((p) => p.playlistId)).toEqual(['pl-good56']);
        } else {
          expect(healed.playlists).toBe(prior); // light heal never touches the slice
          expect(healed.settings).toMatchObject({ fpsCap: 66 });
        }
      }
    }
    delete responses.playlist_list;
    delete responses.settings_get;
  });
});
