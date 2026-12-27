// tests/mockTauri.test.ts — the browser-preview mock must implement every IPC command
// (`src/types/ipc.ts`; the Rust tests check that list against the registered commands).
import { describe, expect, it } from 'vitest';
import { createMockBackend } from '../src/dev/mockTauri';
import { IPC_COMMANDS } from '../src/types/ipc';

/** Representative, contract-shaped args for every command. */
const SAMPLE_ARGS: Record<string, Record<string, unknown>> = {
  photo_rotate_next: { monitorId: 'DISPLAY-1' },
  photo_add_album: { urlOrSlug: 'https://iantruongphotography.com/album/cape-horn-11-7' },
  photo_toggle_album: { albumSlug: 'bald-mountain-11-1', enabled: false },
  photo_remove_album: { albumSlug: 'bald-mountain-11-1' },
  photo_set_filter: { mode: 'albums', featuredOnly: true },
  photo_set_favorite: { photoId: 'demo-photo-0003', favorite: true },
  photo_apply_favorite: { monitorId: 'DISPLAY-1', photoId: 'demo-photo-0001' },
  photo_blacklist_and_skip: { photoId: 'demo-photo-0003' },
  photo_set_cache_limit: { maxBytes: 500 * 1024 * 1024 },
  photo_reset_history: { albumSlug: 'bald-mountain-11-1' },
  steam_browse_workshop: { query: { search: '', sort: 'trending', page: 1, days: 7, tags: [] } },
  steam_guest_availability: { workshopIds: ['3800000001', '3800000002'] },
  creator_save: {
    wallpaperId: 'local:creator-00000000000000000000000000000000',
    project: { title: 'Project', layers: [] },
  },
  creator_open: { wallpaperId: 'workshop:2841928371', copy: true },
  creator_report: { wallpaperId: 'workshop:2841928371' },
  creator_audio_sample: { stop: true },
  creator_add_asset: { path: 'example.png' },
  creator_release_media: {
    wallpaperId: 'local:creator-00000000000000000000000000000000',
    candidates: ['clip.webm'],
  },
  creator_export: { path: '/tmp' },
  library_import_local: { path: '/Users/me/Videos/clip.mp4' },
  steam_inspect_url: {
    urlOrId: 'https://steamcommunity.com/sharedfiles/filedetails/?id=2841928371',
  },
  steam_download_workshop_item: { urlOrId: '3000000001' },
  steam_login_credentials: { username: 'ian', password: 'secret' },
  steam_submit_2fa_code: { code: 'AB12C' },
  library_delete_wallpaper: { wallpaperId: 'workshop:1100550912' },
  library_set_favorite: { wallpaperId: 'workshop:2841928371', favorite: true },
  playlist_delete: { playlistId: 'demo-playlist-1' },
  backup_export: { path: '/tmp/truongpaper-backup.json' },
  backup_import: { path: '/tmp/truongpaper-backup.json' },
  monitor_apply_wallpaper: {
    monitorId: 'DISPLAY-1',
    source: { kind: 'workshop', wallpaperId: 'workshop:2841928371' },
  },
  wallpaper_set_lock_screen: { monitorId: 'DISPLAY-1' },
  monitor_update_property: {
    wallpaperId: 'workshop:2841928371',
    propKey: 'rain_speed',
    propValue: 1.7,
  },
  monitor_update_adjustments: {
    wallpaperId: 'workshop:2841928371',
    adjustments: {
      volume: 0.2,
      muted: false,
      audioSensitivity: 1,
      playbackSpeed: 1,
      fitMode: 'fill',
      zoom: 1,
      offsetX: 0,
      offsetY: 0,
      brightness: 0,
      contrast: 1,
      saturation: 1,
      hueShift: 0,
    },
  },
  wallpaper_save_preset: { wallpaperId: 'workshop:2841928371', presetName: 'Night' },
  wallpaper_apply_preset: { wallpaperId: 'workshop:2841928371', presetId: 'missing' },
  playback_set_paused: { paused: true },
  playback_next: { monitorId: 'DISPLAY-1' },
  monitor_set_volume: { monitorId: 'DISPLAY-1', volume: 0.5 },
  wallpaper_application_approved: { wallpaperId: 'workshop:2841928371' },
  wallpaper_approve_application: { wallpaperId: 'workshop:2841928371' },
  playlist_save: {
    playlist: {
      playlistId: 'x',
      name: 'X',
      mode: 'photos_only',
      intervalSeconds: 60,
      items: [{ kind: 'photo_api_draw' }],
    },
  },
  playlist_import: {
    bundle: {
      format: 'truongpaper-playlists',
      version: 1,
      playlists: [],
      albumSlugs: [],
      savedAlbums: [],
      presets: [],
    },
  },
  settings_update: { settings: { fpsCap: 120 } },
};

describe('createMockBackend (browser preview)', () => {
  it.each([...IPC_COMMANDS])('handles %s without throwing', (cmd) => {
    const backend = createMockBackend(
      () => {},
      () => {},
    );
    expect(() => backend.handle(cmd, SAMPLE_ARGS[cmd] ?? {})).not.toThrow();
  });

  it('rejects commands outside the contract', () => {
    const backend = createMockBackend();
    expect(() => backend.handle('photo_unknown_command')).toThrow(/Unhandled command/);
  });

  it('answers the plugin commands used by the UI', () => {
    const backend = createMockBackend();
    expect(backend.handle('plugin:app|version')).toBe('2.1.0');
    expect(backend.handle('check_update_feed', {})).toEqual({
      available: false,
      version: null,
      notes: null,
    });
    expect(backend.handle('plugin:window|get_all_windows')).toEqual(['main', 'tray-popover']);
    expect(backend.handle('plugin:window|hide')).toBeNull();
  });

  it('returns contract-shaped data for the read commands', () => {
    const backend = createMockBackend();
    const status = backend.handle('photo_get_status') as {
      unusedQueue: unknown[];
      maxCacheBytes: number;
    };
    expect(status.unusedQueue).toHaveLength(5);
    expect(status.maxCacheBytes).toBe(2 * 1024 * 1024 * 1024);
    expect((backend.handle('monitors_list') as unknown[]).length).toBeGreaterThanOrEqual(2);
    expect(
      (backend.handle('library_list_wallpapers') as Array<{ type: string }>)
        .map((w) => w.type)
        .sort(),
    ).toEqual(['application', 'scene', 'video', 'web']);
    expect(backend.handle('update_feed_status')).toBe('ok');
  });

  it('rotates from the local queue and emits wallpaper://changed + photo-queue://updated', () => {
    const events: string[] = [];
    const backend = createMockBackend(
      (e) => events.push(e),
      (fn) => fn(),
    );
    const before = (backend.handle('photo_get_status') as { unusedQueue: Array<{ id: string }> })
      .unusedQueue[0].id;
    const shown = backend.handle('photo_rotate_next', { monitorId: 'DISPLAY-1' }) as { id: string };
    expect(shown.id).toBe(before);
    expect(events).toContain('wallpaper://changed');
    expect(events).toContain('photo-queue://updated');
  });

  it('keeps an empty album selection, switches to the system wallpaper on hide and resets hidden photos', () => {
    const backend = createMockBackend();
    const status = () => backend.handle('photo_get_status');
    backend.handle('photo_set_filter', { mode: 'albums', featuredOnly: false });
    backend.handle('photo_remove_album', { albumSlug: 'bald-mountain-11-1' });
    expect(status()).toMatchObject({ noAlbumsSelected: true, unusedQueue: [] });
    expect(() => backend.handle('photo_rotate_next', { monitorId: 'DISPLAY-1' })).toThrow(
      /enable a saved album/,
    );
    expect(backend.handle('photo_blacklist_and_skip', { photoId: 'demo-photo-0001' })).toBe(true);
    expect(status()).toMatchObject({
      blacklistCount: 1,
      currentPhotoByMonitor: { 'DISPLAY-1': null },
    });
    backend.handle('photo_reset_history');
    expect(status()).toMatchObject({ blacklistCount: 0, historyCount: 0, noAlbumsSelected: true });
    backend.handle('photo_add_album', { urlOrSlug: 'bald-mountain-11-1' });
    expect(status()).toMatchObject({ noAlbumsSelected: false });
  });

  it('simulates download progress and adds the item to the library', () => {
    const progress: Array<{ progressPercent: number; state: string }> = [];
    const backend = createMockBackend(
      (e, p) => e === 'steam-download://progress' && progress.push(p as never),
      (fn) => fn(),
    );
    const id = backend.handle('steam_download_workshop_item', { urlOrId: '3000000001' });
    expect(id).toBe('workshop:3000000001');
    expect(progress.at(-1)).toMatchObject({ progressPercent: 100, state: 'completed' });
    expect(backend.state().wallpapers.some((w) => w.workshopId === '3000000001')).toBe(true);
  });

  it('emits a QR matrix and a 2FA prompt for the Steam sign-in flows', () => {
    const events: Array<[string, unknown]> = [];
    const backend = createMockBackend(
      (e, p) => events.push([e, p]),
      (fn) => fn(),
    );
    backend.handle('steam_login_qr');
    backend.handle('steam_login_credentials', { username: 'a', password: 'b' });
    const qr = events.find(([e]) => e === 'steam-auth://qr-matrix')![1] as { matrix: boolean[][] };
    expect(qr.matrix.length).toBe(29);
    expect(events.some(([e]) => e === 'steam-auth://need-2fa')).toBe(true);
    expect(() => backend.handle('steam_submit_2fa_code', { code: '1' })).toThrow(/Invalid/);
  });

  it('validates album slugs like the backend', () => {
    const backend = createMockBackend();
    expect(() => backend.handle('photo_add_album', { urlOrSlug: 'not a slug!' })).toThrow();
    const album = backend.handle('photo_add_album', { urlOrSlug: 'cape-horn-11-7' }) as {
      displayName: string;
    };
    expect(album.displayName).toBe('Cape Horn 11/7');
  });
});
