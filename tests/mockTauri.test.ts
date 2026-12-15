// tests/mockTauri.test.ts — the browser-preview mock must implement every IPC command
// (`src/types/ipc.ts`; the Rust tests check that list against the registered commands).
import { describe, expect, it, vi } from 'vitest';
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
  steam_browse_workshop: {query: {search:'',sort:'trending',page:1,days:7,tags:[]}},
  steam_guest_availability: { workshopIds: ['3800000001', '3800000002'] },
  library_import_local: { path: '/Users/me/Videos/clip.mp4' },
  steam_inspect_url: { urlOrId: 'https://steamcommunity.com/sharedfiles/filedetails/?id=2841928371' },
  steam_download_workshop_item: { urlOrId: '3000000001', source: 'ggnetwork' },
  steam_login_credentials: { username: 'ian', password: 'secret' },
  steam_submit_2fa_code: { code: 'AB12C' },
  library_delete_wallpaper: { wallpaperId: 'workshop:1100550912' },
  library_set_favorite: { wallpaperId: 'workshop:2841928371', favorite: true },
  playlist_delete: { playlistId: 'demo-playlist-1' },
  backup_export: { path: '/tmp/truongpaper-backup.json' },
  backup_import: { path: '/tmp/truongpaper-backup.json' },
  monitor_apply_wallpaper: { monitorId: 'DISPLAY-1', source: { kind: 'workshop', wallpaperId: 'workshop:2841928371' } },
  wallpaper_set_lock_screen: { monitorId: 'DISPLAY-1' },
  monitor_update_property: { wallpaperId: 'workshop:2841928371', propKey: 'rain_speed', propValue: 1.7 },
  monitor_update_adjustments: {
    wallpaperId: 'workshop:2841928371',
    adjustments: { volume: 0.2, muted: false, audioSensitivity: 1, playbackSpeed: 1, fitMode: 'fill', zoom: 1, offsetX: 0, offsetY: 0, brightness: 0, contrast: 1, saturation: 1, hueShift: 0 },
  },
  wallpaper_save_preset: { wallpaperId: 'workshop:2841928371', presetName: 'Night' },
  // No literal presetId belongs here: the generic sample test below creates a
  // preset through the real save flow first, then applies that preset's id.
  wallpaper_apply_preset: { wallpaperId: 'workshop:2841928371', presetId: 'preset-from-save-flow' },
  playlist_export: { path: '/tmp/playlists.json', contents: JSON.stringify({ format: 'truongpaper-playlists', version: 1, playlists: [] }) },
  steam_cancel_download: { urlOrId: '2841928371' },
  playback_set_paused: { paused: true },
  playback_next: { monitorId: 'DISPLAY-1' },
  monitor_set_volume: { monitorId: 'DISPLAY-1', volume: 0.5 },
  playlist_save: { playlist: { playlistId: 'x', name: 'X', mode: 'photos_only', intervalSeconds: 60, items: [{ kind: 'photo_api_draw' }] } },
  settings_update: { settings: { fpsCap: 120 } },
  application_is_trusted: { wallpaperId: 'workshop:2841928371' },
  application_fingerprint: { wallpaperId: 'workshop:1100550912' },
  application_set_trusted: { wallpaperId: 'workshop:1100550912' },
};

describe('createMockBackend (browser preview)', () => {
  it.each([...IPC_COMMANDS])('handles %s without throwing', (cmd) => {
    const backend = createMockBackend(() => {}, () => {});
    if (cmd === 'steam_submit_2fa_code') {
      // Rust validates the code, then requires a sign-in waiting for it: start
      // a credentials sign-in first so the valid sample code has one waiting.
      backend.handle('steam_login_credentials', { username: 'ian', password: 'secret' });
      expect(() => backend.handle(cmd, SAMPLE_ARGS[cmd] ?? {})).not.toThrow();
      return;
    }
    if (cmd === 'application_set_trusted') {
      // Correct contract: trust is recorded only bound to the reviewed
      // fingerprint, so take the fingerprint round-trip first.
      const wallpaperId = SAMPLE_ARGS[cmd].wallpaperId as string;
      const fingerprint = backend.handle('application_fingerprint', { wallpaperId });
      expect(() => backend.handle(cmd, { wallpaperId, expectedFingerprint: fingerprint })).not.toThrow();
      return;
    }
    if (cmd === 'wallpaper_apply_preset') {
      // Real preset flow: save a preset for the scene, then apply the id it returned.
      const saved = backend.handle('wallpaper_save_preset', { wallpaperId: 'workshop:2841928371', presetName: 'Night' }) as { presetId: string };
      expect(() => backend.handle(cmd, { wallpaperId: 'workshop:2841928371', presetId: saved.presetId })).not.toThrow();
      return;
    }
    expect(() => backend.handle(cmd, SAMPLE_ARGS[cmd] ?? {})).not.toThrow();
  });

  it('playback_next returns null and actually advances: photo rotation, playlist advance and wrap', () => {
    const backend = createMockBackend(() => {}, () => {});
    const monitor = (id: string) => (backend.handle('monitors_list') as Array<Record<string, unknown>>).find((m) => m.monitorId === id)!;
    const photoId = (id: string) => (backend.handle('photo_get_status') as { currentPhotoByMonitor: Record<string, { id: string } | null> }).currentPhotoByMonitor[id]?.id ?? null;

    // Photo display: advance returns unit (null), not the item, and the
    // current photo actually changes.
    const photoBefore = photoId('DISPLAY-1');
    expect(backend.handle('playback_next', { monitorId: 'DISPLAY-1' })).toBeNull();
    expect(photoId('DISPLAY-1')).not.toBe(photoBefore);
    expect(monitor('DISPLAY-1').activeSource).toEqual({ kind: 'photo_api' });

    // A workshop (single-wallpaper) display has nothing to advance.
    expect(() => backend.handle('playback_next', { monitorId: 'DISPLAY-2' })).toThrow(/single wallpaper/);

    // Playlist display: each advance returns null and moves to the next
    // item; stepping past the last item wraps to the first (photo) item.
    backend.handle('monitor_apply_wallpaper', { monitorId: 'DISPLAY-1', source: { kind: 'playlist', playlistId: 'demo-playlist-1' } });
    expect(monitor('DISPLAY-1').activeSource).toEqual({ kind: 'playlist', playlistId: 'demo-playlist-1' });
    const tuple = () => [monitor('DISPLAY-1').activeWallpaperId ?? null, photoId('DISPLAY-1')] as const;
    const atFirst = tuple();
    expect(backend.handle('playback_next', { monitorId: 'DISPLAY-1' })).toBeNull();
    const atSecond = tuple(); // the workshop item in Evening Mix
    expect(atSecond[0]).toBe('workshop:2841928371');
    expect(atSecond).not.toEqual(atFirst);
    expect(backend.handle('playback_next', { monitorId: 'DISPLAY-1' })).toBeNull();
    const atThird = tuple(); // a photo draw item again
    expect(atThird[0]).toBeNull();
    expect(atThird[1]).not.toBeNull();
    expect(atThird).not.toEqual(atSecond);
    expect(backend.handle('playback_next', { monitorId: 'DISPLAY-1' })).toBeNull();
    const wrapped = tuple(); // wrapped to the first (photo) item: a fresh photo draw
    expect(wrapped[0]).toBeNull();
    expect(wrapped[1]).not.toBeNull();
    expect(wrapped).not.toEqual(atThird);
    // The wrap is a real cycle, not a one-off reset: the FOURTH advance
    // leaves the wrapped first item and returns to the workshop item
    // (the second item). A non-wrapping advance that sticks on the first
    // item after wrapping would pass the assertions above but fail here.
    expect(backend.handle('playback_next', { monitorId: 'DISPLAY-1' })).toBeNull();
    const fourth = tuple();
    expect(fourth[0]).toBe('workshop:2841928371');
    expect(monitor('DISPLAY-1').activeSource).toEqual({ kind: 'playlist', playlistId: 'demo-playlist-1' });
  });

  it('monitor_set_volume stores the f32-rounded value on that display only', () => {
    const backend = createMockBackend(() => {}, () => {});
    const volume = (id: string) => (backend.handle('monitors_list') as Array<{ monitorId: string; volume?: number }>).find((m) => m.monitorId === id)!.volume;
    const before1 = volume('DISPLAY-1');
    const before2 = volume('DISPLAY-2');
    expect(backend.handle('monitor_set_volume', { monitorId: 'DISPLAY-1', volume: 0.123456789 })).toBeNull();
    // The backend stores an f32, so the double 0.123456789 lands as its fround.
    expect(volume('DISPLAY-1')).toBe(Math.fround(0.123456789));
    expect(volume('DISPLAY-1')).not.toBe(0.123456789);
    expect(volume('DISPLAY-2')).toBe(before2);
    expect(volume('DISPLAY-1')).not.toBe(before1);
  });

  it('monitor_apply_wallpaper / monitor_set_volume ORDERING pins (serde types → source → id → volume bounds → liveness)', () => {
    const backend = createMockBackend(() => {}, () => {});
    const blankIds = ['', '   ', '  '];
    // --- monitor_apply_wallpaper: source shape is judged BEFORE the id ---
    // Blank id + invalid source surfaces the SOURCE error, never the id one.
    for (const blank of blankIds) {
      expect(() => backend.handle('monitor_apply_wallpaper', { monitorId: blank, source: { kind: 'bogus' } }), JSON.stringify(blank))
        .toThrow(/Invalid wallpaper source/);
    }
    // Non-string id is the serde type rejection, before source parsing too.
    expect(() => backend.handle('monitor_apply_wallpaper', { monitorId: 42, source: { kind: 'bogus' } }))
      .toThrow(/monitorId must be a string/);
    // With a VALID source, blank/>256-BYTE ids are Invalid — never "not
    // connected" (the liveness lookup would miss them either way). Exactly
    // 256 bytes passes the length gate and fails only liveness.
    for (const blank of blankIds) {
      expect(() => backend.handle('monitor_apply_wallpaper', { monitorId: blank, source: { kind: 'none' } }), JSON.stringify(blank))
        .toThrow(/^Invalid monitor id$/);
    }
    expect(() => backend.handle('monitor_apply_wallpaper', { monitorId: 'x'.repeat(257), source: { kind: 'none' } }))
      .toThrow(/^Invalid monitor id$/);
    expect(() => backend.handle('monitor_apply_wallpaper', { monitorId: 'é'.repeat(129), source: { kind: 'none' } }))
      .toThrow(/^Invalid monitor id$/); // 258 bytes in 129 chars: byte-counted
    expect(() => backend.handle('monitor_apply_wallpaper', { monitorId: 'x'.repeat(256), source: { kind: 'none' } }))
      .toThrow(/is not connected/);
    expect(() => backend.handle('monitor_apply_wallpaper', { monitorId: 'DISPLAY-UNKNOWN', source: { kind: 'none' } }))
      .toThrow(/Monitor 'DISPLAY-UNKNOWN' is not connected/);
    // --- monitor_set_volume: serde FIRST, then (in the Rust body) id, then
    // volume bounds, then liveness ---
    // Rust truth (commands/monitor.rs `monitor_set_volume(monitor_id: String,
    // volume: f32)`): Tauri deserializes args BEFORE the body runs, so a
    // NON-NUMBER volume fails serde deserialization ahead of
    // `validate_monitor_id` — blank id + volume:'loud' surfaces the serde
    // volume TYPE error, never "Invalid monitor id". The mock is pinned to
    // the same serde-first ordering (R23, store/mock agent). A NUMBER
    // volume passes serde, so blank/>256-byte id + an out-of-bounds number
    // DOES surface Invalid monitor id (the body validates the id before
    // the bounds check).
    for (const blank of [...blankIds, 'x'.repeat(257), 'é'.repeat(129)]) {
      expect(() => backend.handle('monitor_set_volume', { monitorId: blank, volume: 'loud' }), JSON.stringify(blank).slice(0, 24))
        .toThrow(/volume must be a number/);
      expect(() => backend.handle('monitor_set_volume', { monitorId: blank, volume: 99 }), JSON.stringify(blank).slice(0, 24))
        .toThrow(/^Invalid monitor id$/);
    }
    // A well-shaped but UNKNOWN id with a bad volume surfaces the VOLUME
    // error, proving bounds are judged before the liveness lookup…
    expect(() => backend.handle('monitor_set_volume', { monitorId: 'DISPLAY-UNKNOWN', volume: 2 }))
      .toThrow(/Volume must be between 0 and 1/);
    expect(() => backend.handle('monitor_set_volume', { monitorId: 'DISPLAY-UNKNOWN', volume: 'loud' }))
      .toThrow(/volume must be a number/);
    // …and only once id + volume are both valid does liveness report.
    expect(() => backend.handle('monitor_set_volume', { monitorId: 'DISPLAY-UNKNOWN', volume: 0.5 }))
      .toThrow(/Monitor 'DISPLAY-UNKNOWN' is not connected/);
    // Non-string id is the serde type rejection, ahead of every other check.
    expect(() => backend.handle('monitor_set_volume', { monitorId: 42, volume: 'loud' }))
      .toThrow(/monitorId must be a string/);
  });

  it('wallpaper_set_lock_screen rejects blank, >256-BYTE and unconnected ids and a display with no still; accepts connected stills', () => {
    const backend = createMockBackend(() => {}, () => {});
    // Positive: DISPLAY-2 shows a workshop wallpaper with a preview still.
    expect(backend.handle('wallpaper_set_lock_screen', { monitorId: 'DISPLAY-2' })).toBeNull();
    // Blank ids (Rust-trim: ASCII space and NBSP U+00A0 both trim to empty).
    for (const blank of ['', '   ', '\u00a0\u00a0']) {
      expect(() => backend.handle('wallpaper_set_lock_screen', { monitorId: blank }), JSON.stringify(blank)).toThrow(/Invalid monitor id/);
    }
    // >256 BYTES rejects as Invalid even though the id is also unconnected:
    // 257 ASCII chars, and 129 two-byte chars (258 bytes, only 129 chars) —
    // a char-count check would pass the second and report "not connected".
    expect(() => backend.handle('wallpaper_set_lock_screen', { monitorId: 'x'.repeat(257) })).toThrow(/Invalid monitor id/);
    expect(() => backend.handle('wallpaper_set_lock_screen', { monitorId: 'é'.repeat(129) })).toThrow(/Invalid monitor id/);
    // Exactly 256 bytes passes the length gate and fails only the live check.
    expect(() => backend.handle('wallpaper_set_lock_screen', { monitorId: 'x'.repeat(256) })).toThrow(/is not connected/);
    // Unconnected (valid shape, unknown display).
    expect(() => backend.handle('wallpaper_set_lock_screen', { monitorId: 'DISPLAY-UNKNOWN' })).toThrow(/Monitor 'DISPLAY-UNKNOWN' is not connected/);
    // No still: a connected display with source none has neither an active
    // wallpaper preview nor a current photo filePath to publish.
    backend.handle('monitor_apply_wallpaper', { monitorId: 'DISPLAY-1', source: { kind: 'none' } });
    expect(() => backend.handle('wallpaper_set_lock_screen', { monitorId: 'DISPLAY-1' })).toThrow(/no preview image/);
    // Non-string id is a type rejection, not coerced.
    expect(() => backend.handle('wallpaper_set_lock_screen', { monitorId: 42 })).toThrow(/Invalid monitor id/);
  });

  it('library_import_local returns the stored wallpaper item (video + scene) and rejects a blank path', () => {
    const backend = createMockBackend(() => {}, () => {});
    const video = backend.handle('library_import_local', { path: '/Users/me/Videos/clip.mp4' }) as Record<string, unknown>;
    // The command returns the imported WallpaperItem itself (not null/unit):
    // a null return would pass the generic handles-without-throwing loop.
    expect(video).toMatchObject({
      wallpaperId: 'local:clip-590681c7a5cc2e4d3da9faa01a29c17f',
      title: 'clip',
      type: 'video',
      installDir: '/mock/TruongPaper/local/clip-590681c7a5cc2e4d3da9faa01a29c17f',
    });
    expect((video.projectJson as { file?: unknown }).file).toBe('clip.mp4');
    // And it is actually STORED: visible in the library list and backend state.
    const listed = backend.handle('library_list_wallpapers') as Array<{ wallpaperId: string }>;
    expect(listed.find((w) => w.wallpaperId === 'local:clip-590681c7a5cc2e4d3da9faa01a29c17f')).toBeTruthy();
    expect(backend.state().wallpapers.some((w) => w.wallpaperId === 'local:clip-590681c7a5cc2e4d3da9faa01a29c17f')).toBe(true);
    // A non-video path imports as a scene item.
    const scene = backend.handle('library_import_local', { path: '/media/My Scene' }) as Record<string, unknown>;
    expect(scene).toMatchObject({ wallpaperId: 'local:my-scene-3c753348e314675d9129ed0e42bab79e', title: 'My Scene', type: 'scene' });
    expect((scene.projectJson as { file?: unknown }).file).toBe('scene.json');
    expect(backend.state().wallpapers.some((w) => w.wallpaperId === 'local:my-scene-3c753348e314675d9129ed0e42bab79e')).toBe(true);
    // Blank path rejects (the dialog-cancelled case) — with the backend's
    // own message, distinct from the non-string type rejection.
    expect(() => backend.handle('library_import_local', { path: '' })).toThrow(/Choose a folder or a video file/);
    expect(() => backend.handle('library_import_local', { path: 42 })).toThrow(/path must be a string/);
    expect(() => backend.handle('library_import_local', {})).toThrow(/path must be a string/);
  });

  it('backup_export/import return the desktop summary (counts from live state) and reject blank paths', () => {
    const backend = createMockBackend(() => {}, () => {});
    const wallpapers = backend.state().wallpapers;
    const favWallpapers = wallpapers.filter((w) => w.isFavorite).length;
    const playlistCount = (backend.handle('playlist_list') as unknown[]).length;
    const exported = backend.handle('backup_export', { path: '/tmp/truongpaper-backup.json' }) as Record<string, unknown>;
    expect(exported).toEqual({
      settings: true,
      hotkeysSkipped: false,
      autostartSkipped: false,
      refreshFailures: [],
      playlists: playlistCount,
      favorites: favWallpapers,
      wallpapers: wallpapers.length,
      missingWorkshopIds: [],
    });
    // Import of a "complete" backup: no missing workshop ids. (Favorites
    // counts starred WALLPAPERS only — photo favorites are a separate
    // restore pass and never add to the summary count.)
    const importedComplete = backend.handle('backup_import', { path: '/tmp/complete-backup.json' }) as Record<string, unknown>;
    expect(importedComplete).toEqual({
      settings: true,
      hotkeysSkipped: false,
      autostartSkipped: false,
      refreshFailures: [],
      playlists: playlistCount,
      favorites: favWallpapers,
      wallpapers: wallpapers.length,
      missingWorkshopIds: [],
    });
    // Import of a partial backup reports the workshop ids it could not restore.
    const importedPartial = backend.handle('backup_import', { path: '/tmp/truongpaper-backup.json' }) as Record<string, unknown>;
    expect(importedPartial).toMatchObject({
      settings: true,
      hotkeysSkipped: false,
      autostartSkipped: false,
      missingWorkshopIds: ['3800000001', '3800000002'],
    });
    // Blank-path rejects carry the backend's own per-command messages
    // (Rust-trimmed: whitespace-only is blank), distinct from type rejects.
    // Backend parity (round-20 concurrent mock changes): export rejects
    // blank with 'Choose a file for the backup'; import has NO blank
    // check — opening a blank path fails as a read error naming the path.
    for (const blank of ['', '   ']) {
      expect(() => backend.handle('backup_export', { path: blank }), `export ${JSON.stringify(blank)}`).toThrow(/Choose a file for the backup/);
      expect(() => backend.handle('backup_import', { path: blank }), `import ${JSON.stringify(blank)}`)
        .toThrow(new RegExp(`Could not read ${blank === '' ? '' : '   '}: No such file or directory`));
    }
    expect(() => backend.handle('backup_export', { path: 42 })).toThrow(/path must be a string/);
    expect(() => backend.handle('backup_import', {})).toThrow(/path must be a string/);
  });

  it('playlist_save rejects mode/items mismatches (photos_only+workshop-only, workshop_only+photo-only) without storing', () => {
    const backend = createMockBackend(() => {}, () => {});
    const beforeIds = (backend.handle('playlist_list') as Array<{ playlistId: string }>).map((p) => p.playlistId);
    const save = (playlist: Record<string, unknown>) => () => backend.handle('playlist_save', { playlist });
    // photos_only whose items are ALL workshop items: the mode allows none.
    expect(save({
      playlistId: 'mismatch-photos', name: 'Mismatch Photos', mode: 'photos_only', intervalSeconds: 60,
      items: [{ kind: 'workshop', wallpaperId: 'workshop:2841928371' }],
    })).toThrow(/no items its mode allows/);
    // workshop_only whose items are ALL photo draws: likewise.
    expect(save({
      playlistId: 'mismatch-workshop', name: 'Mismatch Workshop', mode: 'workshop_only', intervalSeconds: 60,
      items: [{ kind: 'photo_api_draw' }],
    })).toThrow(/no items its mode allows/);
    // Neither mismatch was stored.
    const afterIds = (backend.handle('playlist_list') as Array<{ playlistId: string }>).map((p) => p.playlistId);
    expect(afterIds).toEqual(beforeIds);
    expect(afterIds).not.toContain('mismatch-photos');
    expect(afterIds).not.toContain('mismatch-workshop');
    // Positive controls: the same items under their matching (and mixed)
    // modes save fine, so the rejects above are the mode/items pairing,
    // not the item shapes themselves.
    expect(save({
      playlistId: 'ok-photos', name: 'OK Photos', mode: 'photos_only', intervalSeconds: 60,
      items: [{ kind: 'photo_api_draw' }],
    })).not.toThrow();
    expect(save({
      playlistId: 'ok-workshop', name: 'OK Workshop', mode: 'workshop_only', intervalSeconds: 60,
      items: [{ kind: 'workshop', wallpaperId: 'workshop:2841928371' }],
    })).not.toThrow();
    expect(save({
      playlistId: 'ok-mixed', name: 'OK Mixed', mode: 'mixed', intervalSeconds: 60,
      items: [{ kind: 'workshop', wallpaperId: 'workshop:2841928371' }, { kind: 'photo_api_draw' }],
    })).not.toThrow();
  });

  it('browse, public catalog, GPU adapters and memory usage return their pinned shapes/values', () => {
    const backend = createMockBackend(() => {}, () => {});

    const browse = backend.handle('steam_browse_workshop', { query: { search: '', sort: 'trending', page: 1, days: 7, tags: [] } }) as {
      items: Array<{ workshopId: string; title: string }>; page: number; totalPages: number; totalItems: number;
      tagGroups: Array<{ name: string; tags: Array<{ tag: string; label: string }> }>;
    };
    expect(browse.page).toBe(1);
    expect(browse.totalPages).toBe(3);
    expect(browse.totalItems).toBe(9);
    expect(browse.items.map((i) => [i.workshopId, i.title])).toEqual([
      ['3800000001', 'Quiet mountain lake'],
      ['3800000002', 'City after dark'],
      ['3800000003', 'Minimal orbit'],
    ]);
    expect(browse.tagGroups.map((g) => g.name)).toEqual(['Type', 'Genre', 'Resolution', 'Miscellaneous', 'Age Rating']);
    const page2 = backend.handle('steam_browse_workshop', { query: { search: '', sort: 'trending', page: 2, days: 7, tags: [] } }) as typeof browse;
    expect(page2.page).toBe(2);
    expect(page2.items.map((i) => i.workshopId)).toEqual(['3800000003', '3800000002', '3800000001']);
    const searched = backend.handle('steam_browse_workshop', { query: { search: 'mountain', sort: 'trending', page: 1, days: 7, tags: [] } }) as typeof browse;
    expect(searched.items.map((i) => i.title)).toEqual(['Quiet mountain lake']);

    const catalog = backend.handle('photo_fetch_public_catalog') as Array<Record<string, unknown>>;
    expect(catalog).toHaveLength(5);
    expect(catalog[0]).toMatchObject({
      albumId: 'demo-album-1', type: 'photo', slug: 'bald-mountain-11-1',
      title: 'Bald Mountain 11/1', category: 'Landscape', imageCount: 41,
    });
    expect(typeof catalog[0].coverImageUrl).toBe('string');
    expect(catalog.map((a) => a.slug)).toEqual([
      'bald-mountain-11-1', 'cape-horn-11-7', 'seattle-street-night', 'husky-stadium-sports', 'mt-rainier-astro',
    ]);

    expect(backend.handle('gpu_list_adapters')).toEqual([
      { name: 'AMD Radeon(TM) Graphics', kind: 'integrated', recommended: false, inUse: false },
      { name: 'NVIDIA GeForce RTX 4080', kind: 'dedicated', recommended: true, inUse: true },
    ]);

    expect(backend.handle('runtime_get_memory_usage')).toEqual({ residentBytes: 164 * 1024 * 1024 });
  });

  it('gpu ranking legs: integrated/dedicated preferences, case-insensitive trimmed adapter: names, unmatched name falls back to integrated', () => {
    // Mirrors backend rank_adapters (gpu_select.rs kind_order) over the two
    // mock adapters via settings.renderGpu → gpu_list_adapters inUse.
    const backend = createMockBackend(() => {}, () => {});
    const inUseName = () => (backend.handle('gpu_list_adapters') as Array<{ name: string; inUse: boolean }>)
      .find((a) => a.inUse)?.name;
    const setGpu = (renderGpu: string) => backend.handle('settings_update', { settings: { renderGpu } });
    // auto (default): the display GPU (NVIDIA, also `recommended`).
    expect(inUseName()).toBe('NVIDIA GeForce RTX 4080');
    setGpu('integrated');
    expect(inUseName()).toBe('AMD Radeon(TM) Graphics');
    setGpu('dedicated');
    expect(inUseName()).toBe('NVIDIA GeForce RTX 4080');
    // adapter:<name>: case-insensitive, trimmed name (padding after the
    // colon is trimmed before matching) — matches the named card.
    setGpu('adapter:  amd radeon(tm) graphics  ');
    expect(inUseName()).toBe('AMD Radeon(TM) Graphics');
    setGpu('adapter:NVIDIA GEFORCE RTX 4080');
    expect(inUseName()).toBe('NVIDIA GeForce RTX 4080');
    // Unmatched name: falls back to integrated-first — the AMD card is in
    // use, never the dedicated one just because the name failed to match.
    setGpu('adapter:No Such GPU');
    expect(inUseName()).toBe('AMD Radeon(TM) Graphics');
    // Back to auto: display GPU again.
    setGpu('auto');
    expect(inUseName()).toBe('NVIDIA GeForce RTX 4080');
  });

  it('reusing one backend after runtime_shutdown_for_update: gated commands reject, reads still answer', () => {
    // The shutdown latch is per-backend and never cleared: every gated
    // command (the ensureNotUpdaterShutdown set) must refuse on the SAME
    // reused backend instance, while ungated reads keep answering. A
    // fresh-backend-per-command harness (the generic loop above) cannot
    // see a latch that resets or a gate that only fires once.
    const backend = createMockBackend(() => {}, () => {});
    expect(backend.handle('runtime_shutdown_for_update')).toBeNull();
    const gated: Array<[string, Record<string, unknown>]> = [
      ['photo_trigger_refill', {}],
      ['photo_retry_now', {}],
      ['photo_rotate_next', { monitorId: 'DISPLAY-1' }],
      ['photo_apply_favorite', { monitorId: 'DISPLAY-1', photoId: 'demo-photo-0001' }],
      ['photo_blacklist_and_skip', { photoId: 'demo-photo-0001' }],
      ['monitor_apply_wallpaper', { monitorId: 'DISPLAY-1', source: { kind: 'photo_api' } }],
      ['playback_next', { monitorId: 'DISPLAY-1' }],
      ['steam_download_workshop_item', { urlOrId: '3000000001' }],
      // The complete ensureNotUpdaterShutdown set also covers both Steam
      // sign-in entry points: with VALID credentials a shut-down backend
      // must still refuse (validation precedes the gate, so the gate error
      // — not a validation error — is what must surface).
      ['steam_login_qr', {}],
      ['steam_login_credentials', { username: 'ian', password: 'secret' }],
      ['playlist_delete', { playlistId: 'demo-playlist-1' }],
    ];
    for (const [cmd, args] of gated) {
      // Steam sign-in admission refuses with the sidecar text; the
      // download command refuses PRE-track with the track_download
      // text (Rust parity, round-44); every other gated command
      // refuses with the updater-shutdown text.
      const pattern = cmd === 'steam_download_workshop_item'
        ? /Downloads are unavailable while TruongPaper is shutting down/
        : cmd.startsWith('steam_')
          ? /Steam session is shutting down/
          : /shutting down to install an update/;
      expect(() => backend.handle(cmd, args), cmd).toThrow(pattern);
    }
    // Ungated reads on the same instance still work (the latch gates
    // actions, it does not brick the backend):
    expect((backend.handle('monitors_list') as Array<{ monitorId: string }>).map((m) => m.monitorId)).toContain('DISPLAY-1');
    expect(backend.handle('photo_get_status')).toMatchObject({ filterMode: 'featured' });
    expect(backend.handle('settings_get')).toMatchObject({ nextHotkey: 'CmdOrCtrl+Alt+Right' });
    // A second shutdown call is a harmless no-op null, and the latch
    // still holds afterwards (never cleared by re-invoking shutdown).
    expect(backend.handle('runtime_shutdown_for_update')).toBeNull();
    expect(() => backend.handle('photo_rotate_next', { monitorId: 'DISPLAY-1' })).toThrow(/shutting down to install an update/);
    // restart_app_after_update sets the same latch on a fresh backend.
    const restarted = createMockBackend(() => {}, () => {});
    restarted.handle('restart_app_after_update');
    expect(() => restarted.handle('monitor_apply_wallpaper', { monitorId: 'DISPLAY-1', source: { kind: 'photo_api' } }))
      .toThrow(/shutting down to install an update/);
    expect((restarted.handle('monitors_list') as unknown[]).length).toBeGreaterThan(0);
  });

  it('a refill scheduled BEFORE shutdown is a silent no-op when flushed after shutdown (no draw, no emit)', () => {
    // Both scheduled entry points (trigger + retry) share the scheduled
    // path: the shutdown latch is re-checked at EXECUTION time, so work
    // queued before the latch lands must not refill/draw/emit after it.
    for (const cmd of ['photo_trigger_refill', 'photo_retry_now'] as const) {
      const queued: Array<() => void> = [];
      const events: Array<[string, unknown]> = [];
      const backend = createMockBackend((e, p) => events.push([e, p]), (fn) => { queued.push(fn); });
      const status = () => backend.handle('photo_get_status') as {
        downloadsToday: number; cachedBytes: number; rateLimitRemaining: number; isRefilling: boolean;
        unusedQueue: Array<{ id: string }>; currentPhotoByMonitor: Record<string, { id: string } | null>;
      };
      // An EMPTY Photo{None} display (a 'none' source, no current photo):
      // a flushed refill leg must not draw onto it after shutdown either —
      // drawOnEmptyPhotoDisplays is exactly the path that could fill it.
      backend.handle('monitor_apply_wallpaper', { monitorId: 'DISPLAY-2', source: { kind: 'none' } });
      expect(status().currentPhotoByMonitor['DISPLAY-2'], cmd).toBeNull();
      backend.handle(cmd);
      // Scheduled, not landed (and its schedule-time status emit already fired).
      expect(queued, cmd).toHaveLength(1);
      expect(status().isRefilling, cmd).toBe(true);
      const beforeFlush = status();
      const eventsBeforeFlush = events.length;
      backend.handle('runtime_shutdown_for_update');
      for (const step of queued.splice(0)) step();
      const afterFlush = status();
      // No refill landed: counters and the exact queued ids are untouched,
      // the refilling flag settles, and nothing emitted at flush time.
      expect(afterFlush.downloadsToday, cmd).toBe(beforeFlush.downloadsToday);
      expect(afterFlush.cachedBytes, cmd).toBe(beforeFlush.cachedBytes);
      expect(afterFlush.rateLimitRemaining, cmd).toBe(beforeFlush.rateLimitRemaining);
      expect(afterFlush.unusedQueue.map((p) => p.id), cmd).toEqual(beforeFlush.unusedQueue.map((p) => p.id));
      expect(afterFlush.isRefilling, cmd).toBe(false);
      expect(events.length, cmd).toBe(eventsBeforeFlush);
      // The empty display stayed empty through the flush (no draw).
      expect(afterFlush.currentPhotoByMonitor['DISPLAY-2'], cmd).toBeNull();
    }
  });

  it('a rotation BACKGROUND refill scheduled BEFORE shutdown is a silent no-op when flushed after shutdown (no draw beyond the rotation, no emit)', () => {
    // The rotation-triggered refill (queue dropping to <=2 after a rotate)
    // is a THIRD scheduled entry point beside trigger/retry above: it must
    // re-check the shutdown latch at execution time exactly like them.
    const queued: Array<() => void> = [];
    const events: Array<[string, unknown]> = [];
    const backend = createMockBackend((e, p) => events.push([e, p]), (fn) => { queued.push(fn); });
    const status = () => backend.handle('photo_get_status') as {
      downloadsToday: number; cachedBytes: number; rateLimitRemaining: number; isRefilling: boolean;
      unusedQueue: Array<{ id: string }>; currentPhotoByMonitor: Record<string, { id: string } | null>;
    };
    // An empty Photo{None} display first: the flushed background refill
    // must not draw onto it after shutdown (no draw on empty displays).
    backend.handle('monitor_apply_wallpaper', { monitorId: 'DISPLAY-2', source: { kind: 'none' } });
    expect(status().currentPhotoByMonitor['DISPLAY-2']).toBeNull();
    // One rotation drops the filtered (featured) queue to <=2 and schedules
    // the background refill — scheduled, not landed (still refilling).
    backend.handle('photo_rotate_next', { monitorId: 'DISPLAY-1' });
    expect(queued, 'rotation scheduled its background refill').toHaveLength(1);
    expect(status().isRefilling).toBe(true);
    const beforeFlush = status();
    const eventsBeforeFlush = events.length;
    backend.handle('runtime_shutdown_for_update');
    for (const step of queued.splice(0)) step();
    const afterFlush = status();
    // Silent: no refill draw (counters/queue exact), no photos drawn on
    // empty displays (current unchanged), no emit at flush time.
    expect(afterFlush.downloadsToday).toBe(beforeFlush.downloadsToday);
    expect(afterFlush.cachedBytes).toBe(beforeFlush.cachedBytes);
    expect(afterFlush.rateLimitRemaining).toBe(beforeFlush.rateLimitRemaining);
    expect(afterFlush.unusedQueue.map((p) => p.id)).toEqual(beforeFlush.unusedQueue.map((p) => p.id));
    expect(Object.fromEntries(Object.entries(afterFlush.currentPhotoByMonitor).map(([k, p]) => [k, p?.id ?? null])))
      .toEqual(Object.fromEntries(Object.entries(beforeFlush.currentPhotoByMonitor).map(([k, p]) => [k, p?.id ?? null])));
    expect(afterFlush.currentPhotoByMonitor['DISPLAY-2']).toBeNull();
    expect(afterFlush.isRefilling).toBe(false);
    expect(events.length).toBe(eventsBeforeFlush);
  });

  it('photo_reset_history after shutdown: history clears to on-screen only and shown photos requeue, refill suppressed', () => {
    // Dedicated reset-after-shutdown leg (the chained leg in the
    // toggle/set_filter test below pins only the suppressed refill): the
    // RESET itself must land in the window — historyCount drops to the
    // distinct on-screen count and the retired shown photo returns to the
    // queue — while the awaited refill still adds nothing.
    const events: Array<[string, unknown]> = [];
    const backend = createMockBackend((e, p) => events.push([e, p]), () => {});
    const status = () => backend.handle('photo_get_status') as {
      downloadsToday: number; cachedBytes: number; rateLimitRemaining: number;
      unusedQueue: Array<{ id: string }>; historyCount: number;
      currentPhotoByMonitor: Record<string, { id: string } | null>;
    };
    // Rotate DISPLAY-1 first: the previously-shown DISPLAY-1 photo retires
    // into the shown pool (the requeue candidate) and lands in history.
    const retiredId = status().currentPhotoByMonitor['DISPLAY-1']!.id;
    backend.handle('photo_rotate_next', { monitorId: 'DISPLAY-1' });
    expect(status().currentPhotoByMonitor['DISPLAY-1']!.id).not.toBe(retiredId);
    backend.handle('runtime_shutdown_for_update');
    const before = status();
    expect(before.historyCount).toBeGreaterThan(2);
    expect(before.unusedQueue.map((p) => p.id)).not.toContain(retiredId);
    const onScreenIds = new Set(Object.values(before.currentPhotoByMonitor).filter((p) => p).map((p) => p!.id));
    const eventCount = events.length;
    backend.handle('photo_reset_history', {});
    const after = status();
    // History CLEARED to the on-screen remainder (not untouched, not zeroed
    // past the on-screen rows the backend preserves).
    expect(after.historyCount).toBe(onScreenIds.size);
    // Requeue state: the retired shown photo is back at the END of the
    // unused queue, exact ids otherwise untouched.
    expect(after.unusedQueue.map((p) => p.id)).toEqual([...before.unusedQueue.map((p) => p.id), retiredId]);
    // …and ONLY the reset landed: the awaited refill stayed suppressed.
    expect(after.downloadsToday).toBe(before.downloadsToday);
    expect(after.cachedBytes).toBe(before.cachedBytes);
    expect(after.rateLimitRemaining).toBe(before.rateLimitRemaining);
    expect(events.length).toBe(eventCount);
  });

  it('toggle/set_filter/reset after shutdown: the state change lands but the awaited refill is suppressed (no downloads, no emit)', () => {
    const events: Array<[string, unknown]> = [];
    const backend = createMockBackend((e, p) => events.push([e, p]), () => {});
    const status = () => backend.handle('photo_get_status') as {
      filterMode: string; downloadsToday: number; cachedBytes: number; rateLimitRemaining: number;
    };
    backend.handle('runtime_shutdown_for_update');
    // photo_toggle_album is NOT shutdown-gated (the latch gates actions, not
    // this command): the flag flips, but its awaited refill is suppressed.
    let before = status();
    let eventCount = events.length;
    backend.handle('photo_toggle_album', { albumSlug: 'bald-mountain-11-1', enabled: false });
    expect(backend.state().savedAlbums.find((a) => a.albumSlug === 'bald-mountain-11-1')!.isEnabled).toBe(false);
    expect(status().downloadsToday).toBe(before.downloadsToday);
    expect(status().cachedBytes).toBe(before.cachedBytes);
    expect(events.length).toBe(eventCount);
    // photo_set_filter likewise: mode lands, refill suppressed, no emit.
    before = status();
    eventCount = events.length;
    backend.handle('photo_set_filter', { mode: 'albums', featuredOnly: false });
    expect(status().filterMode).toBe('albums');
    expect(status().downloadsToday).toBe(before.downloadsToday);
    expect(status().cachedBytes).toBe(before.cachedBytes);
    expect(events.length).toBe(eventCount);
    // photo_reset_history likewise: the reset lands (shown-pool photos
    // return to the queue WITHOUT downloading — cached bytes must not move)
    // but the awaited refill adds nothing and emits nothing.
    before = status();
    eventCount = events.length;
    backend.handle('photo_reset_history', {});
    expect(status().downloadsToday).toBe(before.downloadsToday);
    expect(status().cachedBytes).toBe(before.cachedBytes);
    expect(status().rateLimitRemaining).toBe(before.rateLimitRemaining);
    expect(events.length).toBe(eventCount);
    // settings_update is ungated too and PERSISTS sanitized through the
    // window (photoDownloadsPerDay 9999 clamps to the 50 cap)…
    backend.handle('settings_update', { settings: { fpsCap: 120, photoDownloadsPerDay: 9999 } });
    expect(backend.handle('settings_get')).toMatchObject({ fpsCap: 120, photoDownloadsPerDay: 50 });
    // …and hotkey registration is SKIPPED entirely in the window (the real
    // backend routes around apply_hotkeys while shutdown is requested), so
    // a duplicate or garbage accelerator that would normally reject the
    // whole update is tolerated and stored sanitized (trimmed/capped).
    expect(() => backend.handle('settings_update', { settings: { nextHotkey: 'CmdOrCtrl+Alt+P' } })).not.toThrow();
    expect((backend.handle('settings_get') as { nextHotkey: string }).nextHotkey).toBe('CmdOrCtrl+Alt+P');
    // Even pause == next (the exact stored shortcut) is tolerated in the
    // window: duplicate detection lives in registration, which is skipped.
    expect(() => backend.handle('settings_update', { settings: { pauseHotkey: 'CmdOrCtrl+Alt+P' } })).not.toThrow();
    expect((backend.handle('settings_get') as { nextHotkey: string; pauseHotkey: string })).toMatchObject({
      nextHotkey: 'CmdOrCtrl+Alt+P', pauseHotkey: 'CmdOrCtrl+Alt+P',
    });
    expect(() => backend.handle('settings_update', { settings: { pauseHotkey: 'bogus shortcut!!' } })).not.toThrow();
    expect((backend.handle('settings_get') as { pauseHotkey: string }).pauseHotkey).toBe('bogus shortcut!!');
    // The >64-code-point length rejection is UNCONDITIONAL (it precedes the
    // shutdown registration skip): an overlong hotkey still rejects the
    // whole update in the window, for either field, storing nothing.
    const beforeLong = structuredClone(backend.handle('settings_get') as { nextHotkey: string; pauseHotkey: string });
    expect(() => backend.handle('settings_update', { settings: { nextHotkey: 'x'.repeat(65) } })).toThrow(/too long/);
    expect(backend.handle('settings_get')).toMatchObject({ nextHotkey: beforeLong.nextHotkey, pauseHotkey: beforeLong.pauseHotkey });
    expect(() => backend.handle('settings_update', { settings: { pauseHotkey: '\u{1F600}'.repeat(65) } })).toThrow(/too long/);
    expect(backend.handle('settings_get')).toMatchObject({ nextHotkey: beforeLong.nextHotkey, pauseHotkey: beforeLong.pauseHotkey });
    // The 64 cap counts the RAW string: a hotkey that trims to well under
    // 64 but is >64 raw (padding included) still rejects, storing nothing.
    const beforeRawLong = structuredClone(backend.handle('settings_get') as { nextHotkey: string; pauseHotkey: string });
    expect(' '.repeat(60) + 'CmdOrCtrl+Alt+P').toHaveLength(75); // trimmed: 15
    expect(() => backend.handle('settings_update', { settings: { nextHotkey: `${' '.repeat(60)}CmdOrCtrl+Alt+P` } })).toThrow(/too long/);
    expect(backend.handle('settings_get')).toMatchObject({ nextHotkey: beforeRawLong.nextHotkey, pauseHotkey: beforeRawLong.pauseHotkey });
    // A PADDED hotkey that is in-bounds once trimmed stores TRIMMED in the
    // window (sanitized), even though registration/parse is skipped.
    expect(() => backend.handle('settings_update', { settings: { nextHotkey: '  CmdOrCtrl+Alt+P  ' } })).not.toThrow();
    expect((backend.handle('settings_get') as { nextHotkey: string }).nextHotkey).toBe('CmdOrCtrl+Alt+P');
    expect(() => backend.handle('settings_update', { settings: { pauseHotkey: '\tCmdOrCtrl+Alt+Down ' } })).not.toThrow();
    expect((backend.handle('settings_get') as { pauseHotkey: string }).pauseHotkey).toBe('CmdOrCtrl+Alt+Down');
    // Heavily padded but RAW-in-bounds (55 chars ≤ 64) stores the trimmed
    // form too — the trim, not the padding, is what lands.
    expect(`${' '.repeat(40)}CmdOrCtrl+Alt+P`).toHaveLength(55);
    expect(() => backend.handle('settings_update', { settings: { nextHotkey: `${' '.repeat(40)}CmdOrCtrl+Alt+P` } })).not.toThrow();
    expect((backend.handle('settings_get') as { nextHotkey: string }).nextHotkey).toBe('CmdOrCtrl+Alt+P');
  });

  it('steam_guest_availability: a syntactically VALID but unreachable id reports unknown, never a definitive verdict', () => {
    const backend = createMockBackend(() => {}, () => {});
    const availability = (workshopIds: string[]) => backend.handle('steam_guest_availability', { workshopIds });
    // '3800000008' is a canonical Workshop id (10 significant digits) whose
    // preview probe is unreachable: the answer is 'unknown' under the
    // caller's spelling — NOT 'available'/'unavailable', which would be a
    // definitive claim the probe never earned.
    expect(availability(['3800000008'])).toEqual({ '3800000008': 'unknown' });
    // Contrast (preview heuristic): reachable valid ids DO get definitive
    // verdicts, so 'unknown' above is the unreachable case, not a blanket
    // answer for valid ids.
    expect(availability(['3800000001', '3800000002'])).toEqual({
      '3800000001': 'available',
      '3800000002': 'unavailable',
    });
    // INVALID-id branch: non-digits, too few/many significant digits, and
    // the empty string are never probed — each is 'unknown' under the
    // CALLER'S OWN spelling (the exact key passed in, leading zeros and
    // all), never a definitive verdict and never a normalized key.
    expect(availability(['not-an-id', '12345', '', '1234567890123', '3800000001x'])).toEqual({
      'not-an-id': 'unknown',
      '12345': 'unknown',
      '': 'unknown',
      '1234567890123': 'unknown',
      '3800000001x': 'unknown',
    });
    // Leading zeros: significant-digit count strips them for VALIDITY, but
    // the result key keeps the caller's spelling.
    expect(availability(['0003800000001'])).toEqual({ '0003800000001': 'available' });
    expect(availability(['0000001'])).toEqual({ '0000001': 'unknown' });
    // >30 cap: 31 ids reject wholesale; exactly 30 are accepted.
    const thirty = Array.from({ length: 30 }, (_v, i) => `38000000${String(i).padStart(2, '0')}`);
    expect(Object.keys(availability(thirty) as Record<string, string>)).toHaveLength(30);
    expect(() => availability([...thirty, '3800000099'])).toThrow(/at most 30/);
    // Non-string entries reject deserialization (serde Vec<String> parity):
    // numbers, null, objects, a sparse HOLE (serializes as null — an
    // index-skipping .some would miss it), and non-array/missing shapes.
    for (const bad of [
      { workshopIds: [123] },
      { workshopIds: ['3800000001', null] },
      { workshopIds: [{}] },
      { workshopIds: [true] },
      { workshopIds: '3800000001' },
      { workshopIds: null },
      {},
    ]) {
      expect(() => backend.handle('steam_guest_availability', bad), JSON.stringify(bad)).toThrow(/array of strings/);
    }
    const sparse: string[] = new Array(2);
    sparse[1] = '3800000001';
    expect(() => backend.handle('steam_guest_availability', { workshopIds: sparse })).toThrow(/array of strings/);
  });

  it('applies a saved preset and rejects missing or foreign preset ids (Rust errors)', () => {
    const backend = createMockBackend(() => {}, () => {});
    const scene = 'workshop:2841928371';
    // Give the scene a distinctive adjustments blob BEFORE saving, so the
    // preset must snapshot/restore BOTH blobs (properties AND adjustments),
    // not only the property the old assertion happened to check.
    const savedAdjustmentsRaw = { volume: 0.11, muted: true, audioSensitivity: 0.5, playbackSpeed: 1.5, fitMode: 'fit_blur', zoom: 1.75, offsetX: 0.25, offsetY: -0.25, brightness: 0.3, contrast: 1.2, saturation: 0.7, hueShift: 1.5 };
    const savedAdjustments = { ...savedAdjustmentsRaw, volume: Math.fround(0.11), brightness: Math.fround(0.3), contrast: Math.fround(1.2), saturation: Math.fround(0.7) };
    backend.handle('monitor_update_adjustments', { wallpaperId: scene, adjustments: savedAdjustmentsRaw });
    const beforeSave = backend.state().wallpapers.find((w) => w.wallpaperId === scene)!;
    const saved = backend.handle('wallpaper_save_preset', { wallpaperId: scene, presetName: 'Night' }) as { presetId: string; properties: Record<string, unknown>; adjustments: Record<string, unknown> };
    expect(saved.properties).toEqual(beforeSave.userProperties);
    expect(saved.properties.rain_speed).toBe(1.2);
    expect(saved.adjustments).toEqual(savedAdjustments);
    expect(saved.adjustments).toEqual(beforeSave.adjustments);
    // Mutate BOTH blobs away from the snapshot, then apply: both must restore.
    backend.handle('monitor_update_property', { wallpaperId: scene, propKey: 'rain_speed', propValue: 0.1 });
    backend.handle('monitor_update_adjustments', { wallpaperId: scene, adjustments: { ...savedAdjustmentsRaw, volume: 0.99, zoom: 9 } });
    backend.handle('wallpaper_apply_preset', { wallpaperId: scene, presetId: saved.presetId });
    const restored = backend.state().wallpapers.find((w) => w.wallpaperId === scene)!;
    expect(restored.userProperties).toEqual(beforeSave.userProperties);
    expect(restored.adjustments).toEqual(savedAdjustments);
    // The Rust db::apply_preset errors on an unknown id (and on another wallpaper's preset).
    expect(() => backend.handle('wallpaper_apply_preset', { wallpaperId: scene, presetId: 'missing' })).toThrow(/preset/i);
    expect(() => backend.handle('wallpaper_apply_preset', { wallpaperId: 'workshop:1966389027', presetId: saved.presetId })).toThrow(/preset/i);
  });

  it('monitor_update_adjustments sanitizes like backend UniversalAdjustments::sanitized (clamps, non-number defaults, fitMode, muted)', () => {
    const backend = createMockBackend(() => {}, () => {});
    const scene = 'workshop:2841928371';
    const adjustments = () => backend.state().wallpapers.find((w) => w.wallpaperId === scene)!.adjustments as unknown as Record<string, unknown>;
    const set = (value: unknown) => backend.handle('monitor_update_adjustments', { wallpaperId: scene, adjustments: value });
    const defaults = {
      volume: 1, muted: false, audioSensitivity: 1, playbackSpeed: 1, fitMode: 'fill', zoom: 1,
      offsetX: 0, offsetY: 0, brightness: 0, contrast: 1, saturation: 1, hueShift: 0,
    };
    // Every field past its high (or low) end clamps to the documented bound.
    set({ volume: 2, audioSensitivity: 99, playbackSpeed: 0, zoom: 0, offsetX: 5, offsetY: -5, brightness: 2, contrast: 0, saturation: 9, hueShift: 99, fitMode: 'stretch', muted: true });
    expect(adjustments()).toEqual({
      volume: 1, muted: true, audioSensitivity: 5, playbackSpeed: Math.fround(0.1), fitMode: 'stretch', zoom: 0.5,
      offsetX: 1, offsetY: -1, brightness: 0.5, contrast: 0.5, saturation: 2, hueShift: Math.fround(Math.PI),
    });
    set({ volume: -1, audioSensitivity: -1, playbackSpeed: 99, zoom: 99, offsetX: -99, offsetY: 99, brightness: -2, contrast: 99, saturation: -1, hueShift: -99, fitMode: 'fit_blur', muted: false });
    expect(adjustments()).toEqual({
      volume: 0, muted: false, audioSensitivity: 0, playbackSpeed: 2, fitMode: 'fit_blur', zoom: 2,
      offsetX: -1, offsetY: 1, brightness: -0.5, contrast: 2, saturation: 0, hueShift: -Math.fround(Math.PI),
    });
    // Serde parity: a PRESENT field with the wrong type (non-finite numbers,
    // numeric strings, null, objects, booleans in numeric fields, a non-bool
    // muted, an unknown fitMode) fails deserialization of the WHOLE command —
    // it rejects and stores nothing, instead of coercing to a default.
    const beforeRejects = structuredClone(adjustments());
    for (const bad of [
      { volume: Number.NaN },
      { volume: '0.5' },
      { audioSensitivity: 'loud' },
      { playbackSpeed: Number.POSITIVE_INFINITY },
      { zoom: null },
      { offsetY: {} },
      { brightness: 'bright' },
      { contrast: Number.NaN },
      { saturation: true },
      { hueShift: 'left' },
      { muted: 'true' },
      { muted: 1 },
      { fitMode: 'bogus' },
      { fitMode: 123 },
    ]) {
      expect(() => set(bad), JSON.stringify(bad)).toThrow(/Invalid adjustments/);
      expect(adjustments()).toEqual(beforeRejects);
    }
    // MISSING FIELDS inside an object take the serde defaults…
    set({ volume: 0.5 });
    expect(adjustments()).toEqual({ ...defaults, volume: 0.5 });
    // …but the adjustments ARGUMENT itself is a required serde struct
    // (`adjustments: UniversalAdjustments`, not Option): a null, array or
    // non-object blob, or a MISSING argument, fails deserialization of the
    // whole command — it rejects and the stored adjustments stay untouched
    // (it must NOT silently reset to all-defaults).
    const beforeBlobRejects = structuredClone(adjustments());
    for (const badBlob of [null, ['not', 'an', 'object'], 'nope', 42, true]) {
      expect(() => set(badBlob), JSON.stringify(badBlob)).toThrow(/Invalid adjustments/);
      expect(adjustments()).toEqual(beforeBlobRejects);
    }
    expect(() => backend.handle('monitor_update_adjustments', { wallpaperId: scene })).toThrow(/Invalid adjustments/);
    expect(adjustments()).toEqual(beforeBlobRejects);
    // In-range values pass through untouched (incl. every valid fitMode).
    for (const fitMode of ['fill', 'fit_blur', 'fit_black', 'stretch']) {
      const exact = { volume: 0.25, muted: true, audioSensitivity: 2.5, playbackSpeed: 1.5, fitMode, zoom: 1.25, offsetX: -0.5, offsetY: 0.5, brightness: -0.25, contrast: 1.5, saturation: 0.5, hueShift: 1 };
      set(exact);
      expect(adjustments()).toEqual(exact);
    }
  });

  it('fitMode read-time resolution: an unset wallpaper re-reads the CURRENT defaultFitMode, while a preset snapshot freezes the resolved value', () => {
    const backend = createMockBackend(() => {}, () => {});
    const scene = 'workshop:2841928371';
    const fitModeOf = () => (backend.handle('library_list_wallpapers') as Array<{ wallpaperId: string; adjustments: { fitMode: string } }>)
      .find((w) => w.wallpaperId === scene)!.adjustments.fitMode;
    // Seeded wallpapers carry no stored fitMode ("unset"): reads resolve it
    // from settings.defaultFitMode at READ time — 'fill' by default…
    expect(fitModeOf()).toBe('fill');
    // …and changing the default changes the NEXT read (never frozen at
    // creation).
    backend.handle('settings_update', { settings: { defaultFitMode: 'fit_black' } });
    expect(fitModeOf()).toBe('fit_black');
    // A preset saved now snapshots the RESOLVED adjustments (fit_black).
    const saved = backend.handle('wallpaper_save_preset', { wallpaperId: scene, presetName: 'FitBlackSnap' }) as { presetId: string; adjustments: { fitMode: string } };
    expect(saved.adjustments.fitMode).toBe('fit_black');
    // Changing the default again moves the unset wallpaper's read…
    backend.handle('settings_update', { settings: { defaultFitMode: 'stretch' } });
    expect(fitModeOf()).toBe('stretch');
    // …but applying the preset stores its snapshot explicitly: the read
    // stays fit_black even though the current default is stretch.
    backend.handle('wallpaper_apply_preset', { wallpaperId: scene, presetId: saved.presetId });
    expect(fitModeOf()).toBe('fit_black');
  });

  it('settings_update sanitizer output: legacy battery "continue" canonicalizes and the photo scheme color parses like the backend', () => {
    const events: Array<[string, unknown]> = [];
    const backend = createMockBackend((e, p) => events.push([e, p]), () => {});
    const get = () => backend.handle('settings_get') as {
      batteryPolicy: string; photoSchemeColor: string; transitionType: string;
      qualityPreset: string; multiMonitorMode: string; defaultFitMode: string; transitionDurationSeconds: number;
    };
    const update = (settings: Record<string, unknown>) => backend.handle('settings_update', { settings });
    // Legacy "continue" canonicalizes to continue_playing (not the pause
    // default an unknown value would get) — in the stored settings AND the
    // settings://changed payload other windows receive.
    update({ batteryPolicy: 'continue' });
    expect(get().batteryPolicy).toBe('continue_playing');
    expect(events.filter(([e]) => e === 'settings://changed').at(-1)?.[1]).toMatchObject({ batteryPolicy: 'continue_playing' });
    update({ batteryPolicy: 'bogus' });
    expect(get().batteryPolicy).toBe('pause_animations');
    update({ batteryPolicy: 'switch_to_photo' });
    expect(get().batteryPolicy).toBe('switch_to_photo');
    // PhotoSchemeColor::parse().to_setting(): Rust-trim, case-folded "auto",
    // bare or #-prefixed 6-digit hex lowercased with '#'; anything else ''.
    for (const [input, expected] of [
      [' AUTO ', 'auto'],
      ['auto', 'auto'],
      ['#FF00AA', '#ff00aa'],
      ['00FFAA', '#00ffaa'],
      ['  #A1B2C3  ', '#a1b2c3'],
      ['red', ''],
      ['', ''],
      ['#12345', ''],
      ['#1234567', ''],
    ] as const) {
      update({ photoSchemeColor: input });
      expect(get().photoSchemeColor, input).toBe(expected);
    }
    // Transition canonicalization (`sanitize_settings`): legacy spellings
    // canonicalize instead of being kept, canonical names pass through,
    // and anything unknown falls back to liquid_glass — in the STORED
    // settings and in the settings://changed payload alike.
    // Round-34: every leg SEEDS A DISTINCT PRIOR VALUE first (seedBefore,
    // always a valid value ≠ expected) — consecutive fallback legs whose
    // expected value equalled the previous leg's result (e.g. bogus→''
    // both landing liquid_glass) could not distinguish a real fallback
    // from a skipped/empty patch leaving the prior value in place.
    for (const [input, expected, seedBefore] of [
      ['smooth_crossfade', 'crossfade', 'blur_dissolve'],
      ['liquid_glass_morph', 'liquid_glass', 'crossfade'],
      ['crossfade', 'crossfade', 'blur_dissolve'],
      ['blur_dissolve', 'blur_dissolve', 'crossfade'],
      ['liquid_glass', 'liquid_glass', 'crossfade'],
      ['wipe', 'liquid_glass', 'crossfade'],
      ['bogus', 'liquid_glass', 'blur_dissolve'],
      ['', 'liquid_glass', 'crossfade'],
    ] as const) {
      update({ transitionType: seedBefore });
      expect(get().transitionType, `seed ${seedBefore}`).toBe(seedBefore);
      update({ transitionType: input });
      expect(get().transitionType, input).toBe(expected);
      expect(events.filter(([e]) => e === 'settings://changed').at(-1)?.[1], input).toMatchObject({ transitionType: expected });
    }
    // Enum fallbacks (sanitize_settings): an unknown qualityPreset resets
    // to 'high' (valid values pass through), an unknown multiMonitorMode
    // to 'independent', and a bogus defaultFitMode to 'fill' — deleting
    // any one fallback would store the bogus spelling verbatim. Each leg
    // seeds a distinct valid prior first (round-34, same reasoning).
    for (const [input, expected, seedBefore] of [['bogus', 'high', 'low'], ['', 'high', 'ultra'], ['low', 'low', 'high'], ['ultra', 'ultra', 'low']] as const) {
      update({ qualityPreset: seedBefore });
      expect(get().qualityPreset, `seed ${seedBefore}`).toBe(seedBefore);
      update({ qualityPreset: input });
      expect(get().qualityPreset, input).toBe(expected);
    }
    for (const [input, expected, seedBefore] of [['bogus', 'independent', 'span'], ['', 'independent', 'clone'], ['span', 'span', 'independent'], ['clone', 'clone', 'span']] as const) {
      update({ multiMonitorMode: seedBefore });
      expect(get().multiMonitorMode, `seed ${seedBefore}`).toBe(seedBefore);
      update({ multiMonitorMode: input });
      expect(get().multiMonitorMode, input).toBe(expected);
    }
    for (const [input, expected, seedBefore] of [['bogus', 'fill', 'stretch'], ['', 'fill', 'fit_blur'], ['fit_blur', 'fit_blur', 'fill'], ['stretch', 'stretch', 'fill']] as const) {
      update({ defaultFitMode: seedBefore });
      expect(get().defaultFitMode, `seed ${seedBefore}`).toBe(seedBefore);
      update({ defaultFitMode: input });
      expect(get().defaultFitMode, input).toBe(expected);
    }
    // transitionDurationSeconds: f32-rounded, clamped to [0.3, 3.0], and a
    // finite value at/over the f32 rounding boundary falls back to the
    // 1.2 default (non-finite values never reach sanitize — the update
    // validation rejects them; see the reject-no-emit leg in the fpsCap
    // sanitizer test).
    update({ transitionDurationSeconds: 1.5 });
    expect(get().transitionDurationSeconds).toBe(Math.fround(1.5));
    update({ transitionDurationSeconds: 99 });
    expect(get().transitionDurationSeconds).toBe(3);
    update({ transitionDurationSeconds: 0.01 });
    expect(get().transitionDurationSeconds).toBe(Math.fround(0.3));
    update({ transitionDurationSeconds: 1e39 });
    expect(get().transitionDurationSeconds).toBe(Math.fround(1.2));
  });

  it('settings_update sanitizer: fpsCap falls back to 60, caption null reads as {}, and integer overflow rejects the whole update atomically', () => {
    const events: Array<[string, unknown]> = [];
    const backend = createMockBackend((e, p) => events.push([e, p]), () => {});
    const get = () => backend.handle('settings_get') as {
      fpsCap: unknown; photoCaptionByMonitor: Record<string, unknown>; transitionType: string;
      rotationIntervalSeconds: number; maxPhotoCacheBytes: number; photoDownloadsPerDay: number;
    };
    const update = (settings: Record<string, unknown>) => backend.handle('settings_update', { settings });
    // settings://changed count: a REJECTED update must emit nothing (the
    // emit fires only after a successful sanitize+store below).
    const changedCount = () => events.filter(([e]) => e === 'settings://changed').length;
    // fpsCap is a serde_json::Value in the backend: EVERY JSON value
    // deserializes (never a type rejection), and sanitize maps anything but
    // 30/60/120/'display_native' to 60.
    for (const ok of [30, 60, 120, 'display_native']) {
      update({ fpsCap: ok });
      expect(get().fpsCap, String(ok)).toBe(ok);
    }
    update({ fpsCap: 30 });
    for (const bad of [45, 0, '30', 'bogus', true, null, {}, []]) {
      update({ fpsCap: bad });
      expect(get().fpsCap, JSON.stringify(bad)).toBe(60);
      update({ fpsCap: 30 }); // re-seed so the next reset is observable
    }
    // Round-27 #21: JSON-drop patch values (undefined / function / symbol)
    // are dropped by serialization BEFORE the merge — a no-op for every
    // key, including fpsCap (whose sanitizer would otherwise map them to
    // 60) and photoCaptionByMonitor (null would reset it to {}). Stored
    // values are preserved, nothing throws, and the successful update
    // still emits settings://changed carrying the preserved values.
    update({ transitionType: 'crossfade' });
    update({ photoCaptionByMonitor: { 'DISPLAY-1': { time: true } } });
    const beforeDrops = structuredClone(get());
    for (const dropped of [undefined, () => 'x', Symbol('drop')] as const) {
      const changedBeforeDrop = changedCount();
      expect(() => update({
        fpsCap: dropped,
        transitionType: dropped,
        photoCaptionByMonitor: dropped,
        rotationIntervalSeconds: dropped,
      }), String(dropped)).not.toThrow();
      expect(get(), String(dropped)).toEqual(beforeDrops);
      expect(changedCount(), String(dropped)).toBe(changedBeforeDrop + 1);
      expect(events.filter(([e]) => e === 'settings://changed').at(-1)?.[1], String(dropped))
        .toMatchObject({ fpsCap: 30, transitionType: 'crossfade' });
    }
    // Bundled valid + dropped: the valid sibling lands, the dropped key is
    // preserved (not reset to its sanitizer fallback).
    update({ fpsCap: 120, transitionType: undefined, rotationIntervalSeconds: undefined });
    expect(get().fpsCap).toBe(120);
    expect(get().transitionType).toBe('crossfade');
    expect(get().rotationIntervalSeconds).toBe(beforeDrops.rotationIntervalSeconds);
    update({ fpsCap: 30 }); // re-seed for the legs below
    // photoCaptionByMonitor: an explicit null reads as an empty map (the
    // backend's deserialize_any visitor), NOT a rejection and NOT the prior map.
    update({ photoCaptionByMonitor: { 'DISPLAY-1': { time: true } } });
    update({ photoCaptionByMonitor: null });
    expect(get().photoCaptionByMonitor).toEqual({});
    // Integer overflow is a serde REJECTION (u64 fields at 2^64,
    // photoDownloadsPerDay is u32 at 2^32), never a clamp — and a rejected
    // update stores nothing at all.
    // DEEP snapshot (structuredClone), not a shallow spread: a rejected
    // patch that mutated the nested photoCaptionByMonitor map in place
    // (partial apply) would slip past a shallow copy sharing that map.
    const beforeOverflow = structuredClone(get());
    for (const patch of [
      { photoDownloadsPerDay: 2 ** 32 },
      { rotationIntervalSeconds: 2 ** 64 },
      { maxPhotoCacheBytes: 2 ** 64 },
      { rotationIntervalSeconds: 1.5 },
      { photoDownloadsPerDay: -1 },
    ]) {
      const changedBefore = changedCount();
      expect(() => update(patch), JSON.stringify(patch)).toThrow(/Invalid settings/);
      expect(get(), JSON.stringify(patch)).toEqual(beforeOverflow);
      // A rejected update emits NO settings://changed (only the sanitize+
      // store path at the end of settings_update may emit).
      expect(changedCount(), JSON.stringify(patch)).toBe(changedBefore);
    }
    // Bundled valid+invalid patches reject ATOMICALLY: a VALID sibling field
    // in the same patch must not be stored when another field in the patch
    // fails validation. (The single-field overflow loop above cannot see a
    // partial-apply implementation that writes the valid field first.)
    for (const patch of [
      { fpsCap: 120, rotationIntervalSeconds: 12345, photoDownloadsPerDay: 2 ** 32 },
      { maxPhotoCacheBytes: 123456789, rotationIntervalSeconds: 1.5 },
      { fpsCap: 30, maxPhotoCacheBytes: 2 ** 64 },
    ]) {
      const changedBeforeBundled = changedCount();
      expect(() => update(patch), JSON.stringify(patch)).toThrow(/Invalid settings/);
      expect(get(), JSON.stringify(patch)).toEqual(beforeOverflow);
      expect(changedCount(), JSON.stringify(patch)).toBe(changedBeforeBundled);
    }
    // Other reject shapes also emit nothing: a non-finite
    // transitionDurationSeconds (validation rejects before sanitize —
    // the 1.2 default is unreachable via settings_update) and a
    // wrong-typed caption part under a real key.
    {
      const changedBeforeRejects = changedCount();
      const beforeRejectShapes = structuredClone(get());
      expect(() => update({ transitionDurationSeconds: Number.NaN })).toThrow(/Invalid settings/);
      expect(() => update({ transitionDurationSeconds: Number.POSITIVE_INFINITY })).toThrow(/Invalid settings/);
      expect(() => update({ photoCaptionByMonitor: { 'DISPLAY-1': { time: 'yes' } as never } })).toThrow(/Invalid settings/);
      expect(changedCount()).toBe(changedBeforeRejects);
      expect(structuredClone(get())).toEqual(beforeRejectShapes);
    }
    // Rejected CAPTION patches are atomic too, deep-compared: seed a
    // stored caption map, then bundle a VALID caption change (and a null
    // caption reset) with an invalid sibling — neither may land, and the
    // nested map must be byte-identical afterwards (the deep snapshot
    // above is what makes an in-place nested mutation observable here).
    update({ photoCaptionByMonitor: { 'DISPLAY-1': { time: true } } });
    const beforeCaptionReject = structuredClone(get());
    expect(() => update({
      photoCaptionByMonitor: { 'DISPLAY-1': { time: false, album: true }, 'DISPLAY-2': { exif: true } },
      rotationIntervalSeconds: 2 ** 64,
    })).toThrow(/Invalid settings/);
    expect(structuredClone(get())).toEqual(beforeCaptionReject);
    expect(() => update({ photoCaptionByMonitor: null, photoDownloadsPerDay: 2 ** 32 })).toThrow(/Invalid settings/);
    expect(structuredClone(get())).toEqual(beforeCaptionReject);
    expect(get().photoCaptionByMonitor).toEqual({ 'DISPLAY-1': { time: true, album: false, exif: false } });
    // Seq-array form (`[time?, album?, exif?]`, serde field order): short
    // arrays default the missing trailing parts to false, exactly like
    // missing object keys.
    update({ photoCaptionByMonitor: { 'DISPLAY-1': [true, true, false], 'DISPLAY-2': [true], 'DISPLAY-3': [] } });
    expect(get().photoCaptionByMonitor).toEqual({
      'DISPLAY-1': { time: true, album: true, exif: false },
      'DISPLAY-2': { time: true, album: false, exif: false },
      'DISPLAY-3': { time: false, album: false, exif: false },
    });
    // Whitespace-only keys are pre-filtered BEFORE parts validation: bogus
    // parts under them (wrong-typed object parts AND a bogus seq array)
    // must not reject the whole update, and the keys are dropped.
    update({
      photoCaptionByMonitor: {
        '   ': { time: 'bogus' } as never,
        '\t': ['yes'] as never,
        'DISPLAY-1': { album: true },
      },
    });
    expect(get().photoCaptionByMonitor).toEqual({ 'DISPLAY-1': { time: false, album: true, exif: false } });
    // Overlong (>256 code points) and control-character keys ARE
    // pre-filtered before parts validation (round-26 prod parity: the
    // Rust deserializer reads each key first and skips invalid-key
    // entries without parsing their values): bogus parts under them do
    // NOT reject — the valid sibling lands and the invalid key is
    // dropped. (Whitespace-only keys were always pre-filtered; a FEFF
    // key below is a REAL key and still rejects.)
    for (const badKey of [
      'x'.repeat(257),
      'DISPLAY\u0001-1',
      'DISPLAY\u007f-1',
      'DISPLAY\u009f-1',
      'DISPLAY\u0085-1',
    ]) {
      update({
        photoCaptionByMonitor: { 'DISPLAY-1': { time: true }, [badKey]: { time: 'bogus' } as never },
      });
      expect(get().photoCaptionByMonitor, JSON.stringify(badKey.slice(0, 20))).toEqual({
        'DISPLAY-1': { time: true, album: false, exif: false },
      });
    }
    update({
      photoCaptionByMonitor: {
        'DISPLAY-1': { time: true },
        ['x'.repeat(257)]: { album: true },
        'DISPLAY\u0001-1': { exif: true },
      },
    });
    expect(get().photoCaptionByMonitor).toEqual({ 'DISPLAY-1': { time: true, album: false, exif: false } });
    // Exactly 256 code points is RETAINED (the cap is >256, not >=256);
    // counting is by code point, so 256 astral chars (512 UTF-16 units)
    // are retained verbatim while 257 code points are dropped — and bogus
    // parts under a 257-code-point astral key are pre-filtered with the
    // key (no reject; the valid sibling lands).
    const key256 = 'x'.repeat(256);
    const astral256 = '\u{1F600}'.repeat(256);
    expect([...astral256].length).toBe(256);
    expect(astral256.length).toBe(512);
    update({ photoCaptionByMonitor: { [key256]: { album: true }, [astral256]: { exif: true } } });
    expect(get().photoCaptionByMonitor).toEqual({
      [key256]: { time: false, album: true, exif: false },
      [astral256]: { time: false, album: false, exif: true },
    });
    update({
      photoCaptionByMonitor: { [astral256]: { time: true }, ['\u{1F600}'.repeat(257)]: { time: 'bogus' } as never },
    });
    expect(get().photoCaptionByMonitor).toEqual({
      [astral256]: { time: true, album: false, exif: false },
    });
    update({
      photoCaptionByMonitor: { [astral256]: { time: true }, ['\u{1F600}'.repeat(257)]: { album: true } },
    });
    expect(get().photoCaptionByMonitor).toEqual({ [astral256]: { time: true, album: false, exif: false } });
    // NEL (U+0085) is Rust whitespace: a NEL-only key is whitespace-only,
    // pre-filtered BEFORE parts validation (dropped, bogus parts tolerated)
    // — the reverse of JS trim. U+FEFF is NOT Rust whitespace and not a
    // C0/C1 control: a FEFF key is a REAL retained key, so bogus parts
    // under it REJECT, and valid parts store it verbatim.
    update({
      photoCaptionByMonitor: {
        'DISPLAY-1': { album: true },
        '\u0085': { time: 'bogus' } as never,
        ' \u0085\t': ['yes'] as never,
      },
    });
    expect(get().photoCaptionByMonitor).toEqual({ 'DISPLAY-1': { time: false, album: true, exif: false } });
    const beforeFeff = structuredClone(get());
    expect(() => update({
      photoCaptionByMonitor: { 'DISPLAY-1': { time: true }, '\uFEFF': { time: 'bogus' } as never },
    })).toThrow(/Invalid settings/);
    expect(structuredClone(get())).toEqual(beforeFeff);
    update({
      photoCaptionByMonitor: { 'DISPLAY-1': { time: true }, '\uFEFFDISPLAY-9': { exif: true } },
    });
    expect(get().photoCaptionByMonitor).toEqual({
      'DISPLAY-1': { time: true, album: false, exif: false },
      '\uFEFFDISPLAY-9': { time: false, album: false, exif: true },
    });
    // Invalid parts under a REAL key reject ATOMICALLY: a valid sibling
    // caption change bundled with them must not land (deep-compared).
    const beforeInvalidParts = structuredClone(get());
    for (const badParts of [
      { time: 'yes' },
      { album: 1 },
      { exif: null },
      'not-an-object',
      42,
      ['yes'],
      [true, 'no'],
      [true, false, true, true],
      // Seq-form holes/undefined elements: JSON would serialize them as
      // null, which rejects — a hole must not read as a defaulted part.
      [true, undefined],
      [true, , true],
      new Array(2),
    ] as never[]) {
      expect(() => update({
        photoCaptionByMonitor: { 'DISPLAY-1': { time: true }, 'DISPLAY-2': badParts },
      }), JSON.stringify(badParts)).toThrow(/Invalid settings/);
      expect(structuredClone(get()), JSON.stringify(badParts)).toEqual(beforeInvalidParts);
    }
    // The exact bounds pass validation (then the sanitizer clamps them).
    // (2^64-1 itself is not representable as a JS double — it rounds to
    // 2^64 — so the largest passing side is pinned with 2^53, which is
    // exact in f64 and still far above every clamp.)
    update({ photoDownloadsPerDay: 0xffff_ffff });
    expect(get().photoDownloadsPerDay).toBe(50);
    update({ rotationIntervalSeconds: 2 ** 53 });
    expect(get().rotationIntervalSeconds).toBe(24 * 3600);
    // Rotation 0 is preserved verbatim ("Never (manual only)") — the
    // lower clamp must NOT raise it to 300; every other positive value
    // clamps UP to the 300s (5 min) floor.
    update({ rotationIntervalSeconds: 0 });
    expect(get().rotationIntervalSeconds).toBe(0);
    update({ rotationIntervalSeconds: 60 });
    expect(get().rotationIntervalSeconds).toBe(300);
    update({ rotationIntervalSeconds: 299 });
    expect(get().rotationIntervalSeconds).toBe(300);
    update({ rotationIntervalSeconds: 300 });
    expect(get().rotationIntervalSeconds).toBe(300);
    update({ maxPhotoCacheBytes: 2 ** 53 });
    expect(get().maxPhotoCacheBytes).toBe(10 * 1024 * 1024 * 1024);
    // Caption cap: at most 64 entries survive (Rust
    // MAX_PHOTO_CAPTION_MONITORS). The backend merges the patch through a
    // BTreeMap (sorted raw keys), so the cap keeps the SORTED-first keys
    // (MON-00..MON-63 stay, MON-64..69 go) regardless of wire order.
    {
      const reversed: Record<string, { time: boolean }> = {};
      for (let i = 69; i >= 0; i -= 1) reversed[`MON-${String(i).padStart(2, '0')}`] = { time: true };
      update({ photoCaptionByMonitor: reversed });
      expect(Object.keys(get().photoCaptionByMonitor)).toEqual(
        Array.from({ length: 64 }, (_, i) => `MON-${String(i).padStart(2, '0')}`),
      );
      expect(get().photoCaptionByMonitor['MON-00']).toEqual({ time: true, album: false, exif: false });
      expect(get().photoCaptionByMonitor['MON-63']).toEqual({ time: true, album: false, exif: false });
      expect(get().photoCaptionByMonitor['MON-64']).toBeUndefined();
      expect(get().photoCaptionByMonitor['MON-69']).toBeUndefined();
    }
    // Whitespace-only keys are excluded BEFORE the cap counts: they sort
    // before every real key (space/tab), so if they crowded the 64 slots
    // the tail real keys would drop out. With exactly 64 real keys plus
    // whitespace keys, all 64 real keys survive and no whitespace key does.
    {
      const crowded: Record<string, { time: boolean }> = { ' ': { time: true }, '\t': { time: true }, '\u0085': { time: true } };
      for (let i = 0; i < 64; i += 1) crowded[`MON-${String(i).padStart(2, '0')}`] = { time: true };
      update({ photoCaptionByMonitor: crowded });
      expect(Object.keys(get().photoCaptionByMonitor).sort()).toEqual(
        Array.from({ length: 64 }, (_, i) => `MON-${String(i).padStart(2, '0')}`),
      );
    }
    // A stored caption entry survives sanitization (missing parts default
    // false): a plain ASCII monitor id has no control characters and must
    // be retained — asserted LAST so the null/overflow pins above exercise
    // their paths even if this retention regresses.
    update({ photoCaptionByMonitor: { 'DISPLAY-1': { time: true } } });
    expect(get().photoCaptionByMonitor).toEqual({ 'DISPLAY-1': { time: true, album: false, exif: false } });
  });

  it('settings_update hotkey cap counts CODE POINTS: length reject is by code point, then Shortcut parse rejects astral keys', () => {
    // Backend (`commands/settings.rs`): >64 CODE POINTS reject as "too long"
    // BEFORE sanitizing; exactly 64 pass the length check (`state.rs`
    // `chars().take(64)`), then `apply_hotkeys` parses a Tauri `Shortcut`
    // and global-hotkey rejects emoji as an unsupported key — the WHOLE
    // update is rejected and the stored shortcut is unchanged. So 64 astral
    // chars must NOT be stored intact; they fail at parse, not at length.
    // The code-point counting is pinned by 33 emoji (33 code points but 66
    // UTF-16 units): a UTF-16 length check would wrongly say "too long",
    // while the backend (and this mock) reaches the Shortcut parse error.
    const backend = createMockBackend(() => {}, () => {});
    const get = () => backend.handle('settings_get') as { nextHotkey: string; pauseHotkey: string };
    const update = (settings: Record<string, unknown>) => backend.handle('settings_update', { settings });
    const before = get().nextHotkey;
    expect(() => update({ nextHotkey: '\u{1F600}'.repeat(64) })).toThrow(/not a valid shortcut/);
    expect(get().nextHotkey).toBe(before);
    expect(() => update({ nextHotkey: '\u{1F600}'.repeat(33) })).toThrow(/not a valid shortcut/);
    expect(get().nextHotkey).toBe(before);
    expect(() => update({ nextHotkey: `${'\u{1F600}'.repeat(64)}x` })).toThrow(/too long/);
    expect(get().nextHotkey).toBe(before);
    // pauseHotkey gets the SAME treatment (a pause-only length/parse
    // check would leave nextHotkey's pins passing while pause slips):
    // 64 astral code points pass length then fail Shortcut parse; 33
    // astral chars (66 UTF-16 units) still fail at PARSE, not length;
    // 65 code points fail at length. Every rejection stores nothing.
    const beforePause = get().pauseHotkey;
    expect(() => update({ pauseHotkey: '\u{1F600}'.repeat(64) })).toThrow(/not a valid shortcut/);
    expect(get().pauseHotkey).toBe(beforePause);
    expect(get().nextHotkey).toBe(before);
    expect(() => update({ pauseHotkey: '\u{1F600}'.repeat(33) })).toThrow(/not a valid shortcut/);
    expect(get().pauseHotkey).toBe(beforePause);
    expect(() => update({ pauseHotkey: `${'\u{1F600}'.repeat(64)}x` })).toThrow(/too long/);
    expect(get().pauseHotkey).toBe(beforePause);
    // A bundled patch with a VALID nextHotkey but an invalid pauseHotkey
    // rejects atomically: the valid sibling must not be stored either.
    expect(() => update({ nextHotkey: 'CmdOrCtrl+Alt+Down', pauseHotkey: '\u{1F600}'.repeat(64) })).toThrow(/not a valid shortcut/);
    expect(get().nextHotkey).toBe(before);
    expect(get().pauseHotkey).toBe(beforePause);
    // Duplicate detection is on the PARSED accelerator, not the raw
    // string: exact copies, modifier-order swaps and alias/case variants
    // (Control/Ctrl, CmdOrCtrl) of the other hotkey all denote the same
    // shortcut and reject with both stored values unchanged.
    expect(() => update({ pauseHotkey: before })).toThrow(/same shortcut/);
    expect(get().pauseHotkey).toBe(beforePause);
    expect(() => update({ pauseHotkey: 'Alt+CmdOrCtrl+Right' })).toThrow(/same shortcut/);
    expect(get().pauseHotkey).toBe(beforePause);
    // The mirror direction: NEXT → the stored pause shortcut rejects too
    // (a duplicate check wired only into the pause path would let next
    // collide), with BOTH stored values unchanged.
    expect(() => update({ nextHotkey: beforePause })).toThrow(/same shortcut/);
    expect(get().nextHotkey).toBe(before);
    expect(get().pauseHotkey).toBe(beforePause);
    // BOTH hotkeys changed in ONE patch to the same new shortcut: neither
    // stored value may move (the merged pair is judged, not old-vs-new
    // single-field comparisons).
    expect(() => update({ nextHotkey: 'CmdOrCtrl+Alt+Down', pauseHotkey: 'Alt+CmdOrCtrl+Down' })).toThrow(/same shortcut/);
    expect(get().nextHotkey).toBe(before);
    expect(get().pauseHotkey).toBe(beforePause);
    // Seed Next with a plain Ctrl form, then try pause spellings that
    // canonicalize to it (alias + case + key-name variants).
    update({ nextHotkey: 'Ctrl+Alt+Right' });
    expect(get().nextHotkey).toBe('Ctrl+Alt+Right');
    for (const dup of ['Control+Alt+Right', 'CTRL+ALT+RIGHT', 'alt+control+right', 'Control + Alt + Right', 'Ctrl+Alt+ArrowRight', 'Control+Alt+ArrowRight', 'ctrl+alt+arrowright']) {
      expect(() => update({ pauseHotkey: dup }), dup).toThrow(/same shortcut/);
      expect(get().pauseHotkey, dup).toBe(beforePause);
      expect(get().nextHotkey, dup).toBe('Ctrl+Alt+Right');
    }
    // A genuinely distinct pause shortcut still lands and is stored.
    update({ pauseHotkey: 'CmdOrCtrl+Alt+Down' });
    expect(get().pauseHotkey).toBe('CmdOrCtrl+Alt+Down');
    expect(get().nextHotkey).toBe('Ctrl+Alt+Right');
    // Mirror alias leg in the NEXT direction: seed PAUSE with a plain Ctrl
    // form, then every pause spelling that canonicalizes to it (alias,
    // case, order, padded) submitted as NEXT must reject as the same
    // shortcut, with both stored values unchanged. (The pause→next
    // direction is pinned above; a duplicate check wired only into one
    // direction would pass those and miss this one.)
    update({ pauseHotkey: 'Ctrl+Alt+Down' });
    expect(get().pauseHotkey).toBe('Ctrl+Alt+Down');
    for (const dup of ['Control+Alt+Down', 'CTRL+ALT+DOWN', 'alt+control+down', 'Control + Alt + Down']) {
      expect(() => update({ nextHotkey: dup }), dup).toThrow(/same shortcut/);
      expect(get().nextHotkey, dup).toBe('Ctrl+Alt+Right');
      expect(get().pauseHotkey, dup).toBe('Ctrl+Alt+Down');
    }
  });

  it('settings_update renderGpu sanitizer: keywords trim then match EXACTLY (cased resets to auto) and adapter names cap at 200 TRIMMED chars', () => {
    // Backend `sanitize_settings` (state.rs) Rust-trims enum strings before
    // matching and persists the trimmed canonical spelling: padded keywords
    // (' auto ', 'integrated ') canonicalize to the trimmed keyword, while
    // cased variants ('AUTO', 'Auto') are invalid and reset to 'auto'. An
    // `adapter:` name is valid iff its Rust-trim is non-empty and its
    // TRIMMED char count is <= 200; the trimmed spelling is persisted.
    const backend = createMockBackend(() => {}, () => {});
    const get = () => (backend.handle('settings_get') as { renderGpu: string }).renderGpu;
    const update = (renderGpu: string) => backend.handle('settings_update', { settings: { renderGpu } });
    // Seed a non-auto value first so every reset below is observable (a
    // padded keyword stored verbatim would read ' auto ', not 'auto').
    update('dedicated');
    expect(get()).toBe('dedicated');
    for (const [padded, expected] of [
      [' auto ', 'auto'], ['auto ', 'auto'], [' auto', 'auto'],
      ['AUTO', 'auto'], ['Auto', 'auto'],
      ['integrated ', 'integrated'], [' INTEGRATED', 'auto'], ['dedicated\t', 'dedicated'],
    ] as const) {
      update(padded);
      expect(get(), JSON.stringify(padded)).toBe(expected);
      update('dedicated');
    }
    // Exact keywords pass through unchanged.
    for (const keyword of ['auto', 'integrated', 'dedicated']) {
      update(keyword);
      expect(get(), keyword).toBe(keyword);
    }
    // Adapter names: the cap counts TRIMMED chars and the trimmed spelling
    // persists: 200 trimmed chars pass (padding dropped), 201 trimmed reset.
    const at200 = `adapter:${'x'.repeat(200)}`;
    update(at200);
    expect(get()).toBe(at200);
    update(`adapter:${'x'.repeat(201)}`);
    expect(get()).toBe('auto');
    update(`adapter:${'x'.repeat(200)} `);
    expect(get()).toBe(at200);
    const padded200 = `adapter:${' '}${'y'.repeat(199)}`;
    update(padded200);
    expect(get()).toBe(`adapter:${'y'.repeat(199)}`);
    // Empty / whitespace-only adapter names are invalid (trimmed-empty).
    for (const bad of ['adapter:', 'adapter:   ', 'adapter:\t ']) {
      update(bad);
      expect(get(), JSON.stringify(bad)).toBe('auto');
    }
  });

  it('validates playlist_export path and format like the Rust command', () => {
    const backend = createMockBackend(() => {}, () => {});
    const okContents = JSON.stringify({ format: 'truongpaper-playlists', version: 1, playlists: [] });
    expect(backend.handle('playlist_export', { path: '/tmp/playlists.json', contents: okContents })).toBeNull();
    expect(() => backend.handle('playlist_export', { path: '  ', contents: okContents })).toThrow(/file/i);
    expect(() => backend.handle('playlist_export', { path: '/tmp/playlists.json', contents: 'not json' })).toThrow(/playlist export/i);
    expect(() => backend.handle('playlist_export', { path: '/tmp/playlists.json', contents: JSON.stringify({ format: 'other' }) })).toThrow(/playlist export/i);
    expect(() => backend.handle('playlist_export', {})).toThrow();
  });

  it('photo_set_favorite unknown asymmetry: a never-cached id fails even to UNfavorite, an evicted (known) id unfavorites fine', () => {
    // Backend `photo_set_favorite`: the cache ROW must exist (a never-seen id
    // errors "not in the cache" for either favorite value), while an evicted
    // row (file_present = 0) may be UNfavorited but not favorited. The mock's
    // knownPhotoIds set is that row-existence memory.
    const backend = createMockBackend(() => {}, (fn) => fn());
    const status = () => backend.handle('photo_get_status') as {
      unusedQueue: Array<{ id: string }>; favoritePhotos: Array<{ id: string }>;
    };
    // Never-cached id: BOTH directions throw the not-in-cache error (the
    // unfavorite below would be a silent no-op if the mock short-circuited).
    for (const favorite of [true, false]) {
      expect(() => backend.handle('photo_set_favorite', { photoId: 'demo-photo-9999', favorite }), String(favorite))
        .toThrow(/not in the cache/);
    }
    // Evict a known queued photo via cache clear (row survives, file gone)…
    const evictedId = status().unusedQueue[0].id;
    expect(status().favoritePhotos.map((p) => p.id)).not.toContain(evictedId);
    backend.handle('photo_clear_cache');
    // …favoriting it now fails as not-downloaded, but UNfavoriting succeeds.
    expect(() => backend.handle('photo_set_favorite', { photoId: evictedId, favorite: true })).toThrow(/not downloaded/);
    expect(backend.handle('photo_set_favorite', { photoId: evictedId, favorite: false })).toBeNull();
    expect(status().favoritePhotos.map((p) => p.id)).not.toContain(evictedId);
  });

  it('photo_toggle_album and photo_set_filter land their refill INLINE before returning (counters moved, nothing scheduled)', async () => {
    // Backend `photo_toggle_album`/`photo_set_filter` AWAIT the refill inside
    // the command (like reset-history): downloadsToday/rateLimit/cachedBytes/
    // queue must already reflect the refill when the command returns, with
    // no scheduled step owed. A scheduled (tick) refill would leave every
    // counter at its old value at assertion time.
    const scenarios: Array<[string, (backend: ReturnType<typeof createMockBackend>) => void]> = [
      ['photo_toggle_album', (backend) => backend.handle('photo_toggle_album', { albumSlug: 'bald-mountain-11-1', enabled: false })],
      ['photo_set_filter', (backend) => backend.handle('photo_set_filter', { mode: 'featured', featuredOnly: true })],
    ];
    for (const [name, run] of scenarios) {
      const events: Array<[string, unknown]> = [];
      const queued: Array<() => void> = [];
      const backend = createMockBackend(
        (e, p) => events.push([e, p]),
        (fn) => { queued.push(fn); },
      );
      const status = () => backend.handle('photo_get_status') as {
        cachedBytes: number; downloadsToday: number; rateLimitRemaining: number; unusedQueue: unknown[]; isRefilling: boolean;
      };
      const before = { ...status(), queueLength: status().unusedQueue.length };
      expect(before.downloadsToday, name).toBe(0);
      expect(before.queueLength, name).toBe(3);
      // Orientation-aware refill (backend `trigger_refill`): with orientation
      // skipping on, the fixture's TWO displays (DISPLAY-1 landscape,
      // DISPLAY-2 portrait) each get their own pass topping THAT
      // orientation's unused count to QUEUE_TARGET_UNUSED=5 — not one shared
      // pool of 5. Compute the expected downloads from the BEFORE split so
      // the pin stays exact whatever the fixture photos' orientations are.
      const orientationOf = (p: { width: number | null; height: number | null }) =>
        (p.width !== null && p.height !== null && p.height > p.width ? 'portrait' : 'landscape');
      const perOrientation = (queue: Array<{ width: number | null; height: number | null }>) => ({
        landscape: queue.filter((p) => orientationOf(p) === 'landscape').length,
        portrait: queue.filter((p) => orientationOf(p) === 'portrait').length,
      });
      const beforePerOrientation = perOrientation(status().unusedQueue as Array<{ width: number | null; height: number | null }>);
      const expectedDownloads = (5 - beforePerOrientation.landscape) + (5 - beforePerOrientation.portrait);
      expect(expectedDownloads, name).toBeGreaterThan(0);
      run(backend);
      const after = status();
      const afterPerOrientation = perOrientation(after.unusedQueue as Array<{ width: number | null; height: number | null }>);
      // Inline BEFORE return: each present orientation topped to 5 unused,
      // counters moved by exactly that many downloads, schedule queue empty.
      expect(afterPerOrientation, name).toEqual({ landscape: 5, portrait: 5 });
      expect(after.downloadsToday, name).toBe(expectedDownloads);
      expect(after.rateLimitRemaining, name).toBe(before.rateLimitRemaining - expectedDownloads);
      expect(after.cachedBytes, name).toBeGreaterThan(before.cachedBytes);
      expect(after.unusedQueue, name).toHaveLength(before.queueLength + expectedDownloads);
      expect(after.isRefilling, name).toBe(false);
      expect(queued, name).toHaveLength(0);
      const queueEvents = events.filter(([e]) => e === 'photo-queue://updated').map(([, p]) => p as { isRefilling: boolean; downloadsToday: number });
      expect(queueEvents.length, name).toBeGreaterThanOrEqual(2);
      expect(queueEvents[0], name).toMatchObject({ isRefilling: true, downloadsToday: 0 });
      expect(queueEvents.at(-1), name).toMatchObject({ isRefilling: false, downloadsToday: expectedDownloads });
      // A later tick changes nothing: the refill already landed.
      await Promise.resolve();
      for (const step of queued.splice(0)) step();
      expect(status().downloadsToday, name).toBe(expectedDownloads);
      expect(perOrientation(status().unusedQueue as Array<{ width: number | null; height: number | null }>), name).toEqual({ landscape: 5, portrait: 5 });
    }
  });

  it('photo_toggle_album awaited refill with orientation skipping OFF is a SINGLE unoriented pass (filtered queue tops to 5 total, not 5 per orientation)', () => {
    // Skip-off branch of the awaited refill: ONE refillQueue pass over the
    // active filter tops the filtered unused count to QUEUE_TARGET_UNUSED=5
    // in total. The skip-on shape (pin above) tops EACH present orientation
    // to 5, which would land at up to 10 unused here (both fixture displays
    // present, one per orientation) with roughly double the downloads.
    const events: Array<[string, unknown]> = [];
    const queued: Array<() => void> = [];
    const backend = createMockBackend(
      (e, p) => events.push([e, p]),
      (fn) => { queued.push(fn); },
    );
    const status = () => backend.handle('photo_get_status') as {
      cachedBytes: number; downloadsToday: number; rateLimitRemaining: number; unusedQueue: unknown[]; isRefilling: boolean;
    };
    backend.handle('settings_update', { settings: { skipMismatchedOrientation: false } });
    const before = status();
    const expectedDownloads = 5 - before.unusedQueue.length;
    expect(expectedDownloads).toBeGreaterThan(0);
    backend.handle('photo_toggle_album', { albumSlug: 'bald-mountain-11-1', enabled: false });
    const after = status();
    // Exactly one pass: filtered unused lands at the single target of 5,
    // counters moved by exactly that pass's downloads, still inline.
    expect(after.unusedQueue).toHaveLength(5);
    expect(after.downloadsToday).toBe(before.downloadsToday + expectedDownloads);
    expect(after.rateLimitRemaining).toBe(before.rateLimitRemaining - expectedDownloads);
    expect(after.cachedBytes).toBeGreaterThan(before.cachedBytes);
    expect(after.isRefilling).toBe(false);
    expect(queued).toHaveLength(0);
    const queueEvents = events.filter(([e]) => e === 'photo-queue://updated').map(([, p]) => p as { isRefilling: boolean; downloadsToday: number });
    expect(queueEvents.at(-1)).toMatchObject({ isRefilling: false, downloadsToday: before.downloadsToday + expectedDownloads });
  });

  it('photo_set_filter awaited refill with orientation skipping OFF is a SINGLE unoriented pass (filtered queue tops to 5 total)', () => {
    // The set_filter twin of the skip-off toggle pin above: same awaited
    // refill helper, different entry command. With skipping off it is ONE
    // pass topping the filtered unused count to 5 in total — the skip-on
    // per-orientation shape would land at {landscape:5, portrait:5}.
    const queued: Array<() => void> = [];
    const backend = createMockBackend(() => {}, (fn) => { queued.push(fn); });
    const status = () => backend.handle('photo_get_status') as {
      cachedBytes: number; downloadsToday: number; rateLimitRemaining: number; unusedQueue: Array<{ width: number | null; height: number | null }>; isRefilling: boolean;
    };
    backend.handle('settings_update', { settings: { skipMismatchedOrientation: false } });
    const before = status();
    const expectedDownloads = 5 - before.unusedQueue.length;
    expect(expectedDownloads).toBeGreaterThan(0);
    backend.handle('photo_set_filter', { mode: 'featured', featuredOnly: true });
    const after = status();
    expect(after.unusedQueue).toHaveLength(5);
    // Both orientations summed: NOT the skip-on {5, 5} shape.
    const perOrientation = {
      landscape: after.unusedQueue.filter((p) => !(p.width !== null && p.height !== null && p.height > p.width)).length,
      portrait: after.unusedQueue.filter((p) => p.width !== null && p.height !== null && p.height > p.width).length,
    };
    expect(perOrientation.landscape + perOrientation.portrait).toBe(5);
    expect(perOrientation).not.toEqual({ landscape: 5, portrait: 5 });
    expect(after.downloadsToday).toBe(before.downloadsToday + expectedDownloads);
    expect(after.rateLimitRemaining).toBe(before.rateLimitRemaining - expectedDownloads);
    expect(after.cachedBytes).toBeGreaterThan(before.cachedBytes);
    expect(after.isRefilling).toBe(false);
    expect(queued).toHaveLength(0);
  });

  it('scheduled photo_trigger_refill tops EACH present orientation to 5 when it runs (not before)', () => {
    // The scheduled twin of the inline pins above: trigger_refill must
    // NOT land inline (counters/queue untouched, one step queued), and
    // when that step runs it tops {landscape, portrait} EACH to the
    // unused target of 5 — a shared-pool refill would stop at 5 total.
    const queued: Array<() => void> = [];
    const events: Array<[string, unknown]> = [];
    const backend = createMockBackend((e, p) => events.push([e, p]), (fn) => { queued.push(fn); });
    const status = () => backend.handle('photo_get_status') as {
      cachedBytes: number; downloadsToday: number; rateLimitRemaining: number; unusedQueue: Array<{ width: number | null; height: number | null }>; isRefilling: boolean;
    };
    const orientationOf = (p: { width: number | null; height: number | null }) =>
      (p.width !== null && p.height !== null && p.height > p.width ? 'portrait' : 'landscape');
    const perOrientation = (queue: Array<{ width: number | null; height: number | null }>) => ({
      landscape: queue.filter((p) => orientationOf(p) === 'landscape').length,
      portrait: queue.filter((p) => orientationOf(p) === 'portrait').length,
    });
    const before = status();
    const beforePerOrientation = perOrientation(before.unusedQueue);
    const expectedDownloads = (5 - beforePerOrientation.landscape) + (5 - beforePerOrientation.portrait);
    expect(expectedDownloads).toBeGreaterThan(0);
    backend.handle('photo_trigger_refill');
    // Scheduled, not landed: nothing moved yet and exactly one step waits.
    expect(status().downloadsToday).toBe(before.downloadsToday);
    expect(perOrientation(status().unusedQueue)).toEqual(beforePerOrientation);
    expect(status().isRefilling).toBe(true);
    expect(queued).toHaveLength(1);
    // Capture the flush's own emissions: the normal (non-shutdown) flush
    // must emit exactly the post-refill photo-queue://updated (the
    // schedule-time emit happened before this point).
    const eventsBeforeFlush = events.length;
    for (const step of queued.splice(0)) step();
    const after = status();
    expect(perOrientation(after.unusedQueue)).toEqual({ landscape: 5, portrait: 5 });
    expect(after.downloadsToday).toBe(before.downloadsToday + expectedDownloads);
    expect(after.rateLimitRemaining).toBe(before.rateLimitRemaining - expectedDownloads);
    expect(after.cachedBytes).toBeGreaterThan(before.cachedBytes);
    expect(after.unusedQueue).toHaveLength(before.unusedQueue.length + expectedDownloads);
    expect(after.isRefilling).toBe(false);
    expect(queued).toHaveLength(0);
    const flushEvents = events.slice(eventsBeforeFlush);
    expect(flushEvents.map(([e]) => e)).toEqual(['photo-queue://updated']);
    expect(flushEvents[0][1]).toMatchObject({ downloadsToday: after.downloadsToday, rateLimitRemaining: after.rateLimitRemaining, isRefilling: false });
  });

  it('scheduled photo_retry_now tops EACH present orientation to 5 when it runs (not before)', () => {
    // The retry_now twin of the scheduled trigger pin above: retry shares
    // the scheduled path, so it must NOT land inline, and at execution it
    // tops {landscape, portrait} EACH to 5 — a shared-pool or inline retry
    // would stop at 5 total / land before the flush.
    const queued: Array<() => void> = [];
    const events: Array<[string, unknown]> = [];
    const backend = createMockBackend((e, p) => events.push([e, p]), (fn) => { queued.push(fn); });
    const status = () => backend.handle('photo_get_status') as {
      cachedBytes: number; downloadsToday: number; rateLimitRemaining: number; unusedQueue: Array<{ width: number | null; height: number | null }>; isRefilling: boolean;
    };
    const orientationOf = (p: { width: number | null; height: number | null }) =>
      (p.width !== null && p.height !== null && p.height > p.width ? 'portrait' : 'landscape');
    const perOrientation = (queue: Array<{ width: number | null; height: number | null }>) => ({
      landscape: queue.filter((p) => orientationOf(p) === 'landscape').length,
      portrait: queue.filter((p) => orientationOf(p) === 'portrait').length,
    });
    const before = status();
    const beforePerOrientation = perOrientation(before.unusedQueue);
    const expectedDownloads = (5 - beforePerOrientation.landscape) + (5 - beforePerOrientation.portrait);
    expect(expectedDownloads).toBeGreaterThan(0);
    backend.handle('photo_retry_now');
    expect(status().downloadsToday).toBe(before.downloadsToday);
    expect(perOrientation(status().unusedQueue)).toEqual(beforePerOrientation);
    expect(status().isRefilling).toBe(true);
    expect(queued).toHaveLength(1);
    const eventsBeforeFlush = events.length;
    for (const step of queued.splice(0)) step();
    const after = status();
    expect(perOrientation(after.unusedQueue)).toEqual({ landscape: 5, portrait: 5 });
    expect(after.downloadsToday).toBe(before.downloadsToday + expectedDownloads);
    expect(after.rateLimitRemaining).toBe(before.rateLimitRemaining - expectedDownloads);
    expect(after.cachedBytes).toBeGreaterThan(before.cachedBytes);
    expect(after.isRefilling).toBe(false);
    expect(queued).toHaveLength(0);
    // Normal flush emits exactly the post-refill status event, like its
    // trigger_refill twin (schedule-time emit excluded by the slice).
    const flushEvents = events.slice(eventsBeforeFlush);
    expect(flushEvents.map(([e]) => e)).toEqual(['photo-queue://updated']);
    expect(flushEvents[0][1]).toMatchObject({ downloadsToday: after.downloadsToday, rateLimitRemaining: after.rateLimitRemaining, isRefilling: false });
  });

  it('scheduled photo_trigger_refill with orientation skipping OFF is a SINGLE unoriented pass when it runs (not before)', () => {
    // The skip-off twin of the scheduled trigger pin: with skipping off the
    // scheduled step must top the filtered queue to 5 TOTAL in one pass —
    // the skip-on per-orientation shape would land at {5, 5}.
    const queued: Array<() => void> = [];
    const backend = createMockBackend(() => {}, (fn) => { queued.push(fn); });
    const status = () => backend.handle('photo_get_status') as {
      cachedBytes: number; downloadsToday: number; rateLimitRemaining: number; unusedQueue: Array<{ width: number | null; height: number | null }>; isRefilling: boolean;
    };
    backend.handle('settings_update', { settings: { skipMismatchedOrientation: false } });
    const before = status();
    const expectedDownloads = 5 - before.unusedQueue.length;
    expect(expectedDownloads).toBeGreaterThan(0);
    backend.handle('photo_trigger_refill');
    expect(status().downloadsToday).toBe(before.downloadsToday);
    expect(status().unusedQueue).toHaveLength(before.unusedQueue.length);
    expect(status().isRefilling).toBe(true);
    expect(queued).toHaveLength(1);
    for (const step of queued.splice(0)) step();
    const after = status();
    const perOrientation = {
      landscape: after.unusedQueue.filter((p) => !(p.width !== null && p.height !== null && p.height > p.width)).length,
      portrait: after.unusedQueue.filter((p) => p.width !== null && p.height !== null && p.height > p.width).length,
    };
    expect(after.unusedQueue).toHaveLength(5);
    expect(perOrientation.landscape + perOrientation.portrait).toBe(5);
    expect(perOrientation).not.toEqual({ landscape: 5, portrait: 5 });
    expect(after.downloadsToday).toBe(before.downloadsToday + expectedDownloads);
    expect(after.rateLimitRemaining).toBe(before.rateLimitRemaining - expectedDownloads);
    expect(after.cachedBytes).toBeGreaterThan(before.cachedBytes);
    expect(after.isRefilling).toBe(false);
    expect(queued).toHaveLength(0);
  });

  it('scheduled photo_retry_now with orientation skipping OFF is a SINGLE unoriented pass when it runs (not before)', () => {
    // The skip-off twin of the scheduled retry pin (skip-on, {5,5} above)
    // and of the scheduled trigger skip-off pin: retry shares the scheduled
    // path, so with skipping off its step must top the filtered queue to 5
    // TOTAL in one pass — the per-orientation shape would land at {5, 5}.
    const queued: Array<() => void> = [];
    const backend = createMockBackend(() => {}, (fn) => { queued.push(fn); });
    const status = () => backend.handle('photo_get_status') as {
      cachedBytes: number; downloadsToday: number; rateLimitRemaining: number; unusedQueue: Array<{ width: number | null; height: number | null }>; isRefilling: boolean;
    };
    backend.handle('settings_update', { settings: { skipMismatchedOrientation: false } });
    const before = status();
    const expectedDownloads = 5 - before.unusedQueue.length;
    expect(expectedDownloads).toBeGreaterThan(0);
    backend.handle('photo_retry_now');
    expect(status().downloadsToday).toBe(before.downloadsToday);
    expect(status().unusedQueue).toHaveLength(before.unusedQueue.length);
    expect(status().isRefilling).toBe(true);
    expect(queued).toHaveLength(1);
    for (const step of queued.splice(0)) step();
    const after = status();
    const perOrientation = {
      landscape: after.unusedQueue.filter((p) => !(p.width !== null && p.height !== null && p.height > p.width)).length,
      portrait: after.unusedQueue.filter((p) => p.width !== null && p.height !== null && p.height > p.width).length,
    };
    expect(after.unusedQueue).toHaveLength(5);
    expect(perOrientation.landscape + perOrientation.portrait).toBe(5);
    expect(perOrientation).not.toEqual({ landscape: 5, portrait: 5 });
    expect(after.downloadsToday).toBe(before.downloadsToday + expectedDownloads);
    expect(after.rateLimitRemaining).toBe(before.rateLimitRemaining - expectedDownloads);
    expect(after.cachedBytes).toBeGreaterThan(before.cachedBytes);
    expect(after.isRefilling).toBe(false);
    expect(queued).toHaveLength(0);
  });

  it('unknown-id favorite/delete semantics: favoriting or deleting an unknown wallpaper fails, unfavoriting one is a no-op success', () => {
    const backend = createMockBackend(() => {}, () => {});
    const before = backend.state().wallpapers.map((w) => w.wallpaperId);
    // library_delete_wallpaper on an unknown id: backend errors (the row is
    // not there to delete) and the library is left untouched.
    expect(() => backend.handle('library_delete_wallpaper', { wallpaperId: 'workshop:9999999999' }))
      .toThrow(/not in the library/);
    expect(backend.state().wallpapers.map((w) => w.wallpaperId)).toEqual(before);
    // library_set_favorite: favoriting an unknown id errors like the backend
    // (a favorite needs a real row), while UNfavoriting one deletes zero rows
    // and succeeds — the asymmetry must not collapse either way.
    expect(() => backend.handle('library_set_favorite', { wallpaperId: 'workshop:9999999999', favorite: true }))
      .toThrow(/not in the library/);
    expect(backend.handle('library_set_favorite', { wallpaperId: 'workshop:9999999999', favorite: false })).toBeNull();
    expect(backend.state().wallpapers.map((w) => w.wallpaperId)).toEqual(before);
    // playlist_delete on an unknown id is likewise a success no-op.
    const playlistsBefore = backend.state().playlists.map((p) => p.playlistId);
    expect(backend.handle('playlist_delete', { playlistId: 'no-such-playlist' })).toBeNull();
    expect(backend.state().playlists.map((p) => p.playlistId)).toEqual(playlistsBefore);
  });

  it('playback_set_paused rejects invalid monitor ids without mutating or emitting, and pauses all on a missing id', () => {
    const events: Array<[string, unknown]> = [];
    const backend = createMockBackend((e, p) => events.push([e, p]), () => {});
    const pausedFlags = () => backend.state().monitors.map((m) => [m.monitorId, m.userPaused]);
    const before = pausedFlags();
    // Blank (incl. whitespace-only) and >256-byte ids fail validation BEFORE
    // any pause is applied or pause-changed event emitted.
    for (const monitorId of ['', '   ', 'x'.repeat(257)]) {
      expect(() => backend.handle('playback_set_paused', { monitorId, paused: true }), JSON.stringify(monitorId.slice(0, 12)))
        .toThrow(/Invalid monitor id/);
    }
    // Well-formed but unconnected ids (incl. a 256-byte boundary id and a
    // trailing-space near-miss: lookup is exact, never trimmed) fail the
    // live-display check instead.
    for (const monitorId of ['DISPLAY-99', 'x'.repeat(256), 'DISPLAY-1 ']) {
      expect(() => backend.handle('playback_set_paused', { monitorId, paused: true }), monitorId.slice(0, 20))
        .toThrow(/not connected/);
    }
    expect(pausedFlags()).toEqual(before);
    expect(events.filter(([e]) => e === 'playback://pause-changed')).toEqual([]);
    // No monitorId (the sample-args form): every display pauses, event carries null.
    expect(backend.handle('playback_set_paused', { paused: true })).toBeNull();
    expect(backend.state().monitors.every((m) => m.userPaused)).toBe(true);
    expect(events.filter(([e]) => e === 'playback://pause-changed').at(-1)).toEqual([
      'playback://pause-changed', { monitorId: null, paused: true },
    ]);
    // A single connected id toggles only that display.
    expect(backend.handle('playback_set_paused', { monitorId: 'DISPLAY-2', paused: false })).toBeNull();
    expect(Object.fromEntries(pausedFlags())).toEqual({ 'DISPLAY-1': true, 'DISPLAY-2': false });
  });

  it('serde parity: wrong-typed paused/volume/enabled/featuredOnly/favorite reject the whole command with no mutation or emit', () => {
    // Rust argument types are `paused: bool`, `volume: f32`, `enabled: bool`,
    // `featured_only: bool`, `favorite: bool` — a JSON string/number/null/
    // missing value fails deserialization BEFORE any state change (no
    // Boolean()/Number() coercion rescue in the mock either).
    const events: Array<[string, unknown]> = [];
    const backend = createMockBackend((e, p) => events.push([e, p]), () => {});
    const status = () => backend.handle('photo_get_status') as {
      filterMode: string; featuredOnlyPersisted: boolean; favoritePhotos: Array<{ id: string }>;
    };
    const badBools: unknown[] = ['true', 1, 0, null, {}, []];
    // playback_set_paused: paused wrong-typed (and missing) rejects.
    const pausedBefore = backend.state().monitors.map((m) => [m.monitorId, m.userPaused]);
    for (const paused of badBools) {
      expect(() => backend.handle('playback_set_paused', { monitorId: 'DISPLAY-1', paused }), JSON.stringify(paused)).toThrow(/paused/);
    }
    expect(() => backend.handle('playback_set_paused', { monitorId: 'DISPLAY-1' })).toThrow(/paused/);
    expect(backend.state().monitors.map((m) => [m.monitorId, m.userPaused])).toEqual(pausedBefore);
    // monitor_set_volume: volume wrong-typed / non-finite / missing rejects.
    const volumeBefore = backend.state().monitors.find((m) => m.monitorId === 'DISPLAY-1')!.volume;
    for (const volume of ['0.5', null, true, {}, Number.NaN, Number.POSITIVE_INFINITY]) {
      expect(() => backend.handle('monitor_set_volume', { monitorId: 'DISPLAY-1', volume }), String(volume)).toThrow();
    }
    expect(() => backend.handle('monitor_set_volume', { monitorId: 'DISPLAY-1' })).toThrow();
    expect(backend.state().monitors.find((m) => m.monitorId === 'DISPLAY-1')!.volume).toBe(volumeBefore);
    // photo_toggle_album: enabled wrong-typed (and missing) rejects; the
    // saved album keeps its enabled flag.
    const albumBefore = backend.state().savedAlbums.find((a) => a.albumSlug === 'bald-mountain-11-1')!.isEnabled;
    for (const enabled of badBools) {
      expect(() => backend.handle('photo_toggle_album', { albumSlug: 'bald-mountain-11-1', enabled }), JSON.stringify(enabled)).toThrow(/enabled/);
    }
    expect(() => backend.handle('photo_toggle_album', { albumSlug: 'bald-mountain-11-1' })).toThrow(/enabled/);
    expect(backend.state().savedAlbums.find((a) => a.albumSlug === 'bald-mountain-11-1')!.isEnabled).toBe(albumBefore);
    // photo_set_filter: featuredOnly wrong-typed (and missing) rejects; the
    // persisted filter preference is untouched.
    const filterBefore = { mode: status().filterMode, featuredOnlyPersisted: status().featuredOnlyPersisted };
    for (const featuredOnly of badBools) {
      expect(() => backend.handle('photo_set_filter', { mode: 'all', featuredOnly }), JSON.stringify(featuredOnly)).toThrow(/featuredOnly/);
    }
    expect(() => backend.handle('photo_set_filter', { mode: 'all' })).toThrow(/featuredOnly/);
    expect({ mode: status().filterMode, featuredOnlyPersisted: status().featuredOnlyPersisted }).toEqual(filterBefore);
    // photo_set_favorite + library_set_favorite: favorite wrong-typed
    // (and missing) rejects; favorites are untouched.
    const photoId = status().favoritePhotos[0].id;
    const sceneId = 'workshop:2841928371';
    const sceneFavBefore = backend.state().wallpapers.find((w) => w.wallpaperId === sceneId)!.isFavorite;
    for (const favorite of badBools) {
      expect(() => backend.handle('photo_set_favorite', { photoId, favorite }), JSON.stringify(favorite)).toThrow(/favorite/);
      expect(() => backend.handle('library_set_favorite', { wallpaperId: sceneId, favorite }), JSON.stringify(favorite)).toThrow(/favorite/);
    }
    expect(() => backend.handle('photo_set_favorite', { photoId })).toThrow(/favorite/);
    expect(() => backend.handle('library_set_favorite', { wallpaperId: sceneId })).toThrow(/favorite/);
    expect(status().favoritePhotos.map((p) => p.id)).toEqual([photoId]);
    expect(backend.state().wallpapers.find((w) => w.wallpaperId === sceneId)!.isFavorite).toBe(sceneFavBefore);
    // Nothing above emitted anything: a rejected command must not publish
    // a status/pause snapshot other windows would act on.
    expect(events).toEqual([]);
  });

  it('playlist_save rejects over-cap names, ids and items without storing anything (and accepts the exact caps)', () => {
    const backend = createMockBackend(() => {}, () => {});
    const before = backend.state().playlists.map((p) => p.playlistId);
    const base = { playlistId: 'cap-test', name: 'Caps', mode: 'mixed', intervalSeconds: 60, items: [{ kind: 'photo_api_draw' }] };
    const rejects: Array<[Record<string, unknown>, RegExp]> = [
      [{ ...base, name: 'n'.repeat(129) }, /Playlist name/],
      [{ ...base, name: '   ' }, /Playlist name/],
      // Serde shape: name/playlistId are Rust Strings — a present non-string
      // (number/null/object/array) rejects; never String()-coerced.
      [{ ...base, name: 42 }, /Playlist name/],
      [{ ...base, name: null }, /Playlist name/],
      [{ ...base, name: { text: 'x' } }, /Playlist name/],
      [{ ...base, name: ['x'] }, /Playlist name/],
      [{ ...base, playlistId: 42 }, /Playlist id/],
      [{ ...base, playlistId: null }, /Playlist id/],
      [{ ...base, playlistId: { id: 'x' } }, /Playlist id/],
      [{ ...base, playlistId: 'i'.repeat(513) }, /Playlist id is too long/],
      [{ ...base, items: Array.from({ length: 1001 }, () => ({ kind: 'photo_api_draw' })) }, /too many items/],
      [{ ...base, items: [{ kind: 'workshop', wallpaperId: 'w'.repeat(513) }] }, /Playlist item id is too long/],
      [{ ...base, items: [{ kind: 'workshop', wallpaperId: '   ' }] }, /need a wallpaper id/],
      [{ ...base, items: [] }, /at least one item/],
      // Serde shape rejects: `items` is a required Vec (non-array/null fails
      // deserialization), item kinds and the playlist mode are closed enums,
      // and intervalSeconds is a u64 (fractional/string/negative reject) —
      // none of these may be coerced into a stored playlist.
      [{ ...base, items: 'not-an-array' }, /array/i],
      [{ ...base, items: { kind: 'photo_api_draw' } }, /array/i],
      [{ ...base, items: null }, /array/i],
      [{ ...base, items: 42 }, /array/i],
      [{ ...base, items: [{ kind: 'bogus' }] }, /Unknown playlist item kind/],
      [{ ...base, items: [{ kind: 'workshop_only_item', wallpaperId: 'workshop:1' }] }, /Unknown playlist item kind/],
      [{ ...base, mode: 'bogus' }, /Unknown playlist mode/],
      [{ ...base, mode: 'photos-only' }, /Unknown playlist mode/],
      [{ ...base, intervalSeconds: 60.5 }, /intervalSeconds/],
      [{ ...base, intervalSeconds: '60' }, /intervalSeconds/],
      [{ ...base, intervalSeconds: -1 }, /intervalSeconds/],
      [{ ...base, intervalSeconds: -60 }, /intervalSeconds/],
    ];
    for (const [playlist, pattern] of rejects) {
      expect(() => backend.handle('playlist_save', { playlist }), pattern.source).toThrow(pattern);
      // A rejected save stores nothing: the playlist list is byte-identical.
      expect(backend.state().playlists.map((p) => p.playlistId)).toEqual(before);
    }
    // Exact caps are in-range: 128-char name, 512-char playlist id, 1000 items,
    // 512-char Workshop item id all save.
    const capped = backend.handle('playlist_save', {
      playlist: {
        ...base, playlistId: 'i'.repeat(512), name: 'n'.repeat(128),
        items: [{ kind: 'workshop', wallpaperId: 'w'.repeat(512) }],
      },
    }) as { playlistId: string; name: string };
    expect(capped.playlistId).toBe('i'.repeat(512));
    expect(capped.name).toBe('n'.repeat(128));
    const thousand = backend.handle('playlist_save', {
      playlist: { ...base, playlistId: 'thousand', items: Array.from({ length: 1000 }, () => ({ kind: 'photo_api_draw' })) },
    }) as { items: unknown[] };
    expect(thousand.items).toHaveLength(1000);
    // Name/id (and Workshop item ids) are Rust-trimmed before storing: NEL
    // (U+0085) IS Rust whitespace and trims; U+FEFF is NOT and is retained
    // verbatim — the reverse of JS trim() on both.
    const trimmed = backend.handle('playlist_save', {
      playlist: {
        ...base, playlistId: '  trim-id  ', name: '\u0085 Trimmed Name \u0085',
        items: [{ kind: 'workshop', wallpaperId: '  workshop:1  ' }],
      },
    }) as { playlistId: string; name: string; items: Array<{ wallpaperId?: string }> };
    expect(trimmed.playlistId).toBe('trim-id');
    expect(trimmed.name).toBe('Trimmed Name');
    expect(trimmed.items).toEqual([{ kind: 'workshop', wallpaperId: 'workshop:1' }]);
    expect(backend.state().playlists.some((p) => p.playlistId === 'trim-id' && p.name === 'Trimmed Name')).toBe(true);
    const feff = backend.handle('playlist_save', {
      playlist: { ...base, playlistId: 'feff-id', name: '\ufeffKeep\ufeff' },
    }) as { name: string };
    expect(feff.name).toBe('\ufeffKeep\ufeff');
  });

  it('playlist_save transition canonicalization/clamp and interval boundaries mirror the backend', () => {
    const backend = createMockBackend(() => {}, () => {});
    const base = { playlistId: 'tr-test', name: 'Transitions', mode: 'mixed', intervalSeconds: 60, items: [{ kind: 'photo_api_draw' }] };
    const save = (extra: Record<string, unknown>) =>
      backend.handle('playlist_save', { playlist: { ...base, ...extra } }) as {
        intervalSeconds: number;
        transition?: { type: string; durationSeconds: number };
      };
    // Transition type canonicalization (backend IpcTransitionType::from_setting
    // via db::save_playlist): legacy spellings map, canonical names pass,
    // unknown falls back to liquid_glass.
    for (const [input, expected] of [
      ['smooth_crossfade', 'crossfade'],
      ['liquid_glass_morph', 'liquid_glass'],
      ['crossfade', 'crossfade'],
      ['blur_dissolve', 'blur_dissolve'],
      ['liquid_glass', 'liquid_glass'],
      ['wipe', 'liquid_glass'],
      ['', 'liquid_glass'],
    ] as const) {
      expect(save({ transition: { type: input, durationSeconds: 1.5 } }).transition, input)
        .toEqual({ type: expected, durationSeconds: 1.5 });
    }
    // Duration clamp [0.3, 3.0] with the exact boundaries passing through
    // and out-of-range clamping. Non-finite durations reject the whole save
    // at the IPC boundary (backend f32 deserialization), direct-call included.
    for (const [input, expected] of [
      [0.3, Math.fround(0.3)], [3, 3], [1.2, Math.fround(1.2)], [0.1, Math.fround(0.3)], [0, Math.fround(0.3)], [99, 3],
    ] as const) {
      expect(save({ transition: { type: 'crossfade', durationSeconds: input } }).transition?.durationSeconds, String(input))
        .toBe(expected);
    }
    for (const bad of [Number.NaN, Number.POSITIVE_INFINITY, Number.NEGATIVE_INFINITY]) {
      const beforeBad = backend.state().playlists.length;
      expect(() => save({ transition: { type: 'crossfade', durationSeconds: bad } }), String(bad))
        .toThrow(/transition/i);
      expect(backend.state().playlists, String(bad)).toHaveLength(beforeBad);
    }
    // IPC boundary: NaN/Infinity cannot cross Tauri IPC — the JS serializer
    // turns them into null, and a null durationSeconds fails
    // PlaylistTransition deserialization in Rust, rejecting the WHOLE save.
    // Simulate the wire by JSON round-tripping the payload (what invoke
    // actually sends), rather than calling the mock with a raw NaN (which
    // only the direct db-clamp path above ever sees).
    const countBeforeIpc = backend.state().playlists.length;
    for (const bad of [Number.NaN, Number.POSITIVE_INFINITY, Number.NEGATIVE_INFINITY]) {
      const wire = JSON.parse(JSON.stringify({
        playlist: { ...base, playlistId: 'ipc-nan', transition: { type: 'crossfade', durationSeconds: bad } },
      })) as { playlist: { transition: { durationSeconds: unknown } } };
      expect(wire.playlist.transition.durationSeconds, String(bad)).toBeNull();
      expect(() => backend.handle('playlist_save', wire), String(bad)).toThrow(/transition/i);
      expect(backend.state().playlists, String(bad)).toHaveLength(countBeforeIpc);
    }
    // transition:null is ACCEPTED (Option<PlaylistTransition> = None) and
    // stores a playlist with no transition at all.
    const noTransition = backend.handle('playlist_save', {
      playlist: { ...base, playlistId: 'ipc-null-transition', transition: null },
    }) as { transition?: unknown };
    expect(noTransition.transition).toBeUndefined();
    expect(backend.state().playlists.some((p) => p.playlistId === 'ipc-null-transition')).toBe(true);
    expect(backend.state().playlists.find((p) => p.playlistId === 'ipc-null-transition')!.transition).toBeUndefined();
    // Serde shape (`PlaylistTransition` fields are required and typed, no
    // defaults/coercion): a non-object transition, a missing/wrong-typed
    // type or durationSeconds rejects and stores nothing new.
    const countBefore = backend.state().playlists.length;
    for (const transition of [
      'crossfade',
      42,
      ['crossfade'],
      { durationSeconds: 1 },
      { type: 'crossfade' },
      { type: 123, durationSeconds: 1 },
      { type: null, durationSeconds: 1 },
      { type: 'crossfade', durationSeconds: '1' },
      { type: 'crossfade', durationSeconds: null },
    ]) {
      expect(() => save({ transition }), JSON.stringify(transition)).toThrow(/transition/i);
      expect(backend.state().playlists).toHaveLength(countBefore);
    }
    // Interval boundaries (db::save_playlist): 0 is the manual-only sentinel
    // (preserved), other values clamp to [10, 86400], exact bounds pass, and
    // a missing interval takes the serde default of 900.
    for (const [input, expected] of [
      [0, 0], [1, 10], [9, 10], [10, 10], [60, 60], [86400, 86400], [86401, 86400], [10 ** 15, 86400],
    ] as const) {
      expect(save({ intervalSeconds: input }).intervalSeconds, String(input)).toBe(expected);
    }
    const withoutInterval = backend.handle('playlist_save', {
      playlist: { playlistId: 'tr-default-interval', name: 'Default', mode: 'mixed', items: [{ kind: 'photo_api_draw' }] },
    }) as { intervalSeconds: number };
    expect(withoutInterval.intervalSeconds).toBe(900);
  });

  it('round-44 #91: playlist transition duration RTN window — inside clamps, at/beyond (incl. negative) falls back to 1.2 (drop-check mutant sensitive)', () => {
    const backend = createMockBackend(() => {}, () => {});
    const base = { playlistId: 'tr-rtn44', name: 'RTN', mode: 'mixed', intervalSeconds: 60, items: [{ kind: 'photo_api_draw' }] };
    const durationOf = (durationSeconds: number) =>
      (backend.handle('playlist_save', { playlist: { ...base, transition: { type: 'crossfade', durationSeconds } } }) as {
        transition?: { durationSeconds: number };
      }).transition?.durationSeconds;
    const F32_MAX = 3.4028234663852886e38;
    const BOUNDARY = F32_MAX + 2 ** 103;
    // Exactly f32::MAX → finite → clamp to the 3.0 ceiling.
    expect(durationOf(F32_MAX), 'f32::MAX clamps').toBe(3);
    // Inside the RTN window → still finite f32::MAX → clamp, not fallback.
    expect(durationOf(F32_MAX + 2 ** 102), 'inside window clamps').toBe(3);
    // At the boundary → non-finite f32 → 1.2 default. Dropping the
    // boundary check would fround to +Infinity and clamp to 3 — the
    // 1.2 expectation kills that mutant.
    expect(durationOf(BOUNDARY), 'at boundary falls back').toBe(Math.fround(1.2));
    expect(durationOf(BOUNDARY * 2), 'beyond boundary falls back').toBe(Math.fround(1.2));
    // Negative mirror: inside the window clamps to the 0.3 floor…
    expect(durationOf(-F32_MAX), 'negative f32::MAX clamps to floor').toBe(Math.fround(0.3));
    expect(durationOf(-(F32_MAX + 2 ** 102)), 'negative inside window clamps to floor').toBe(Math.fround(0.3));
    // …at/beyond -boundary falls back to 1.2 (a dropped check would
    // clamp -Infinity to the 0.3 floor).
    expect(durationOf(-BOUNDARY), 'negative at boundary falls back').toBe(Math.fround(1.2));
    expect(durationOf(-BOUNDARY * 2), 'negative beyond boundary falls back').toBe(Math.fround(1.2));
  });

  it('parses steam_cancel_download ids and reports whether a download was running', () => {
    const backend = createMockBackend(() => {}, () => {});
    // Valid id, nothing running: Rust returns false (no download registered).
    expect(backend.handle('steam_cancel_download', { urlOrId: '2841928371' })).toBe(false);
    // A download that has started (its progress steps are still pending on timers)
    // is found: Rust returns true.
    backend.handle('steam_download_workshop_item', { urlOrId: '3000000002', source: 'ggnetwork' });
    expect(backend.handle('steam_cancel_download', { urlOrId: '3000000002' })).toBe(true);
    for (const bad of ['', 'not-an-id', '1234567890123', 'https://example.com/sharedfiles/filedetails/?id=2841928371']) {
      expect(() => backend.handle('steam_cancel_download', { urlOrId: bad })).toThrow(/Invalid Steam Workshop|Not a Steam Workshop/);
    }
  });

  it('accepts only canonical Steam Workshop URLs and 6-12 digit ids', () => {
    const backend = createMockBackend(() => {}, () => {});
    const bad = [
      'https://example.com/sharedfiles/filedetails/?id=2841928371',
      'https://steamcommunity.com.evil.example/sharedfiles/filedetails/?id=2841928371',
      'https://steamcommunity.com/sharedfiles/filedetails/?id=28419283712x',
      'https://steamcommunity.com/sharedfiles/filedetails/?id=12345',
      'https://steamcommunity.com/profiles/76561198000000000',
      'ftp://steamcommunity.com/sharedfiles/filedetails/?id=2841928371',
      'steam://run/431960',
      '1234567890123', // 13 digits: Rust takes 6-12 only, a loose regex would match the first 12
    ];
    for (const urlOrId of bad) {
      expect(() => backend.handle('steam_inspect_url', { urlOrId })).toThrow(/Invalid Steam Workshop|Not a Steam Workshop/);
    }
    expect(() => backend.handle('steam_download_workshop_item', { urlOrId: 'https://steamcommunity.com.evil.example/sharedfiles/filedetails/?id=2841928371' })).toThrow(/Invalid Steam Workshop|Not a Steam Workshop/);
  });

  it('accepts 4-10 character alphanumeric Steam Guard codes (the Rust rule), then requires a waiting sign-in', () => {
    const backend = createMockBackend(() => {}, () => {});
    // Rust `steam_submit_2fa_code` validates the code first, then errors
    // "No Steam sign-in is waiting for a code" when nothing is waiting — a
    // valid-format code on a fresh backend must throw that, not succeed.
    for (const code of ['AB1X', 'AB12C', 'AB12CD', 'AB12CD34EF']) {
      expect(() => backend.handle('steam_submit_2fa_code', { code })).toThrow(/No Steam sign-in is waiting/);
    }
    for (const code of ['AB1', 'AB12CD34EFG', 'AB-12', 'AB 1', '']) {
      expect(() => backend.handle('steam_submit_2fa_code', { code })).toThrow(/Invalid/);
    }
    // With a sign-in waiting (credentials submitted), the same valid code is accepted.
    backend.handle('steam_login_credentials', { username: 'ian', password: 'secret' });
    expect(backend.handle('steam_submit_2fa_code', { code: 'AB12C' })).toBeNull();
  });

  it('rejects a valid Steam Guard code after the waiting sign-in is cancelled', async () => {
    const backend = createMockBackend(() => {}, () => {});
    const login = backend.handle('steam_login_credentials', { username: 'ian', password: 'secret' }) as Promise<unknown>;
    // The caller awaits the login promise; attach its rejection handler up
    // front so cancelling it below is an observed outcome, not unhandled.
    let credentialOutcome: string | null = null;
    void login.then(
      () => { credentialOutcome = 'resolved'; },
      (err: Error) => { credentialOutcome = `rejected:${err.message}`; },
    );
    // Cancelling the sign-in clears the waiting finish callback, so a
    // afterwards-submitted valid code has nothing waiting for it.
    backend.handle('steam_cancel_login');
    expect(() => backend.handle('steam_submit_2fa_code', { code: 'AB12C' })).toThrow(/No Steam sign-in is waiting/);
    // …and the pending CREDENTIALS promise itself SETTLES AS REJECTED
    // (cancelled), not left pending forever behind the closed window.
    await Promise.resolve();
    await Promise.resolve();
    expect(credentialOutcome).toBe('rejected:Steam sign-in was cancelled.');
    // QR leg (separate backend): a pending QR login likewise REJECTS on
    // steam_cancel_login rather than pending forever.
    const qrBackend = createMockBackend(() => {}, () => {});
    const qrLogin = qrBackend.handle('steam_login_qr', {}) as Promise<string>;
    let qrOutcome: string | null = null;
    void qrLogin.then(
      () => { qrOutcome = 'resolved'; },
      (err: Error) => { qrOutcome = `rejected:${err.message}`; },
    );
    expect(qrBackend.handle('steam_cancel_login')).toBeNull();
    await Promise.resolve();
    await Promise.resolve();
    expect(qrOutcome).toBe('rejected:Steam sign-in was cancelled.');
    expect(qrBackend.handle('steam_account')).toBeNull();
  });

  it('steam_logout clears the account, quiesces in-flight downloads, and settles pending credentials + QR logins as cancelled', async () => {
    // Credentials leg (twin of the steam_cancel_login pin above): sign in
    // for real (2FA finish), start a download and a SECOND pending login,
    // then log out underneath both.
    const queued: Array<() => void> = [];
    const progress: Array<{ workshopId?: string; progressPercent: number; state: string }> = [];
    const backend = createMockBackend(
      (e, p) => { if (e === 'steam-download://progress') progress.push(p as never); },
      (fn) => { queued.push(fn); }
    );
    const flush = () => { for (let step = queued.shift(); step; step = queued.shift()) step(); };
    const firstLogin = backend.handle('steam_login_credentials', { username: 'ian', password: 'secret' }) as Promise<string>;
    backend.handle('steam_submit_2fa_code', { code: 'AB12C' });
    flush();
    await expect(firstLogin).resolves.toBe('ian');
    expect(backend.handle('steam_account')).toBe('ian');
    // A download in flight (steps queued, none run) and a second pending
    // credentials login — the state logout must quiesce/settle.
    backend.handle('steam_download_workshop_item', { urlOrId: '3000000004' });
    const pendingLogin = backend.handle('steam_login_credentials', { username: 'ian', password: 'secret' }) as Promise<string>;
    let pendingOutcome: string | null = null;
    void pendingLogin.then(
      () => { pendingOutcome = 'resolved'; },
      (err: Error) => { pendingOutcome = `rejected:${err.message}`; },
    );
    expect(backend.handle('steam_logout')).toBeNull();
    // Account cleared.
    expect(backend.handle('steam_account')).toBeNull();
    // The pending credentials login SETTLED as cancelled (not left pending,
    // not resolved into a signed-in account).
    await Promise.resolve();
    await Promise.resolve();
    expect(pendingOutcome).toBe('rejected:Steam sign-in was cancelled.');
    expect(backend.handle('steam_account')).toBeNull();
    // Downloads quiesced AND deregistered: a cancel lookup now misses, and
    // flushing the queued steps emits nothing further — above all no
    // completed step and no library entry for the download. Logout first
    // emits the download's terminal report (round-26 prod parity: exactly
    // one 0% `cancelled` progress, the Rust outer handler's report for
    // "Download cancelled.") before deregistering it.
    expect(backend.handle('steam_cancel_download', { urlOrId: '3000000004' })).toBe(false);
    expect(progress.filter((p) => p.workshopId === '3000000004')).toEqual([
      expect.objectContaining({ workshopId: '3000000004', progressPercent: 0, state: 'cancelled' }),
    ]);
    const progressBeforeFlush = progress.length;
    flush();
    expect(progress.length).toBe(progressBeforeFlush);
    expect(progress.some((p) => p.workshopId === '3000000004' && p.state === 'completed')).toBe(false);
    expect(backend.state().wallpapers.some((w) => w.workshopId === '3000000004')).toBe(false);

    // QR leg (separate backend): a pending QR login is likewise settled as
    // cancelled by logout, and its scheduled matrix step never fires after.
    const qrQueued: Array<() => void> = [];
    const authEvents: string[] = [];
    const qrBackend = createMockBackend(
      (e) => { authEvents.push(e); },
      (fn) => { qrQueued.push(fn); }
    );
    const qrLogin = qrBackend.handle('steam_login_qr', {}) as Promise<string>;
    let qrOutcome: string | null = null;
    void qrLogin.then(
      () => { qrOutcome = 'resolved'; },
      (err: Error) => { qrOutcome = `rejected:${err.message}`; },
    );
    expect(qrBackend.handle('steam_logout')).toBeNull();
    await Promise.resolve();
    await Promise.resolve();
    expect(qrOutcome).toBe('rejected:Steam sign-in was cancelled.');
    expect(qrBackend.handle('steam_account')).toBeNull();
    for (let step = qrQueued.shift(); step; step = qrQueued.shift()) step();
    expect(authEvents).not.toContain('steam-auth://qr-matrix');
  });

  it('normalizes zero-padded Workshop ids to the canonical id (the Rust rule)', () => {
    const backend = createMockBackend(() => {}, () => {});
    // Leading zeros are stripped before the 6-12 digit check.
    expect(backend.handle('steam_inspect_url', { urlOrId: '0002841928371' })).toMatchObject({ workshopId: '2841928371' });
    expect(backend.handle('steam_inspect_url', { urlOrId: 'https://steamcommunity.com/sharedfiles/filedetails/?id=0002841928371' })).toMatchObject({ workshopId: '2841928371' });
    expect(backend.handle('steam_cancel_download', { urlOrId: '0002841928371' })).toBe(false);
    // All-zero ids have no canonical form and are rejected, however padded.
    for (const bad of ['000000', '0000000000', '0', '00012345']) {
      expect(() => backend.handle('steam_inspect_url', { urlOrId: bad })).toThrow(/Invalid Steam Workshop|Not a Steam Workshop/);
    }
  });

  it('cancels a running download addressed by its zero-padded id (canonical match)', () => {
    // Queue the download's progress steps instead of running them inline, so
    // the cancel really races pending steps: flushing them afterwards must
    // not complete the download or add it to the library.
    const queued: Array<() => void> = [];
    const progress: Array<{ progressPercent: number; state: string }> = [];
    const backend = createMockBackend(
      (e, p) => { if (e === 'steam-download://progress') progress.push(p as never); },
      (fn) => { queued.push(fn); }
    );
    backend.handle('steam_download_workshop_item', { urlOrId: '3000000003', source: 'ggnetwork' });
    expect(queued.length).toBeGreaterThan(0);
    expect(backend.state().wallpapers.some((w) => w.workshopId === '3000000003')).toBe(false);
    // Padded forms normalize to the canonical id the download is registered
    // under, so the running download is found — not a false "not running".
    expect(backend.handle('steam_cancel_download', { urlOrId: '0003000000003' })).toBe(true);
    const afterCancel = progress.length;
    expect(progress.at(-1)).toMatchObject({ state: 'cancelled' });
    // And it is gone afterwards, however the canonical id is addressed.
    expect(backend.handle('steam_cancel_download', { urlOrId: 'https://steamcommunity.com/sharedfiles/filedetails/?id=0003000000003' })).toBe(false);
    // Flush every pending step: a cancelled download emits nothing further —
    // above all no 100/completed step and no library entry.
    for (const step of queued.splice(0)) step();
    expect(progress.length).toBe(afterCancel);
    expect(progress.some((p) => p.state === 'completed' || p.progressPercent === 100)).toBe(false);
    expect(backend.state().wallpapers.some((w) => w.workshopId === '3000000003')).toBe(false);
  });

  it('scopes photo_reset_history like the Rust filter (preserving on-screen photos)', () => {
    // Rust `photo_reset_history` -> `reset_exhausted_filter_history` with the
    // album filter built from the slug: a valid slug clears only that album,
    // an absent slug (None) clears every album, and a present-but-malformed
    // slug (parse_album_slug fails -> empty slug list -> AND 0) matches
    // nothing. Either way the photos currently on screen keep their history
    // entries. Fixture: history counts bald 3 / cape-horn 3 / seattle 3 /
    // husky 3 / mt-rainier 2 = 14, with one on-screen photo in bald-mountain
    // and one in cape-horn.
    const history = (backend: ReturnType<typeof createMockBackend>) =>
      (backend.handle('photo_get_status') as { historyCount: number }).historyCount;

    // One album with an on-screen photo: only its non-displayed entries go (3-1).
    let backend = createMockBackend(() => {}, () => {});
    backend.handle('photo_reset_history', { albumSlug: 'bald-mountain-11-1' });
    expect(history(backend)).toBe(12);

    // One album with nothing on screen: all of its entries go (3).
    backend = createMockBackend(() => {}, () => {});
    backend.handle('photo_reset_history', { albumSlug: 'seattle-street-night' });
    expect(history(backend)).toBe(11);

    // An album with no shown photos at all resets nothing.
    backend = createMockBackend(() => {}, () => {});
    backend.handle('photo_reset_history', { albumSlug: 'no-such-album-xyz' });
    expect(history(backend)).toBe(14);

    // No slug at all (None): every album resets, on-screen entries preserved
    // (only bald-mountain: DISPLAY-2's seeded photo sits in the pool now).
    backend = createMockBackend(() => {}, () => {});
    backend.handle('photo_reset_history', {});
    expect(history(backend)).toBe(1);

    // Empty/malformed slugs match nothing — they must not widen to clear-all.
    for (const albumSlug of ['', '   ', 'no such slug!']) {
      backend = createMockBackend(() => {}, () => {});
      backend.handle('photo_reset_history', { albumSlug });
      expect(history(backend)).toBe(14);
    }
  });

  it('scopes photo_reset_history for URL, uppercase, trailing-slash and query slug forms', () => {
    const history = (backend: ReturnType<typeof createMockBackend>) =>
      (backend.handle('photo_get_status') as { historyCount: number }).historyCount;
    // Each form alone (fresh backend): seattle-street-night has 3 history
    // entries and nothing on screen, so a scoped reset drops 14 -> 11.
    for (const albumSlug of [
      'https://iantruongphotography.com/album/seattle-street-night',
      'SEATTLE-STREET-NIGHT',
      'seattle-street-night/',
      'https://iantruongphotography.com/album/seattle-street-night?featured=true',
      // Hash-cut: everything from '#' is dropped before the slug check.
      'https://iantruongphotography.com/album/seattle-street-night#featured',
      'seattle-street-night#top',
      // Padded: surrounding whitespace is trimmed (bare and URL forms).
      '  seattle-street-night  ',
      '  https://iantruongphotography.com/album/seattle-street-night  ',
      // Multi-slash: ALL trailing slashes are trimmed off.
      'seattle-street-night///',
      'https://iantruongphotography.com/album/seattle-street-night//',
      // Bare segment: the final path segment / bare slug with no host at all.
      'seattle-street-night',
      'album/seattle-street-night',
      '/album/seattle-street-night',
    ]) {
      const backend = createMockBackend(() => {}, () => {});
      backend.handle('photo_reset_history', { albumSlug });
      expect(history(backend), albumSlug).toBe(11);
    }
    // Multi-slash INSIDE the path is not collapsed: after '/album/' the tail
    // is '/seattle-street-night', which contains '/' and is not a valid slug,
    // so (like Rust parse_album_slug) it matches nothing and resets nothing.
    for (const albumSlug of [
      'https://iantruongphotography.com/album//seattle-street-night',
      'seattle-street-night/extra',
    ]) {
      const backend = createMockBackend(() => {}, () => {});
      backend.handle('photo_reset_history', { albumSlug });
      expect(history(backend), albumSlug).toBe(14);
    }
    // Rust trim semantics (char::is_whitespace / Pattern_White_Space, cf.
    // workshop_id.rs): U+0085 NEL IS trimmed by Rust, so a NEL-padded slug
    // resets seattle (14 -> 11)…
    for (const albumSlug of ['\u0085seattle-street-night\u0085', '\u0085seattle-street-night']) {
      const backend = createMockBackend(() => {}, () => {});
      backend.handle('photo_reset_history', { albumSlug });
      expect(history(backend), JSON.stringify(albumSlug)).toBe(11);
    }
    // …but U+FEFF is NOT Rust whitespace (JS trim removes it, Rust does not):
    // a FEFF-padded slug fails the slug charset and matches nothing (14).
    for (const albumSlug of ['\ufeffseattle-street-night', 'seattle-street-night\ufeff']) {
      const backend = createMockBackend(() => {}, () => {});
      backend.handle('photo_reset_history', { albumSlug });
      expect(history(backend), JSON.stringify(albumSlug)).toBe(14);
    }
  });

  it('photo_reset_history refill lands INLINE before return (valid, absent and malformed slugs alike)', async () => {
    // The backend awaits photo_trigger_refill inside reset-history, so the
    // refill counters must already have moved SYNCHRONOUSLY when the command
    // returns — with nothing left on the schedule queue to land later. The
    // scheduled-refill (tick) path would leave every counter at its old value
    // until the tick fires; assert both the immediate move and that a tick
    // afterwards changes nothing.
    for (const args of [
      { albumSlug: 'seattle-street-night' }, // valid scoped slug
      {}, // absent slug (reset all)
      { albumSlug: 'not a slug!' }, // malformed: matches nothing, still refills inline
      { albumSlug: '' }, // empty: ditto
    ]) {
      const events: Array<[string, unknown]> = [];
      const queued: Array<() => void> = [];
      const backend = createMockBackend(
        (e, p) => events.push([e, p]),
        (fn) => { queued.push(fn); },
      );
      const status = () => backend.handle('photo_get_status') as {
        cachedBytes: number; downloadsToday: number; rateLimitRemaining: number; unusedQueue: unknown[]; isRefilling: boolean;
      };
      const before = { ...status(), queueLength: status().unusedQueue.length };
      expect(before.downloadsToday).toBe(0);
      expect(before.queueLength).toBe(3); // featured filter, 3 of the 5 queued are featured
      // Orientation-aware inline refill (see the toggle/set-filter pin): the
      // backend's trigger_refill loops the orientations present on the live
      // displays (landscape + portrait in this fixture), topping EACH to 5
      // unused. Expected downloads come from the BEFORE per-orientation split.
      const orientationOf = (p: { width: number | null; height: number | null }) =>
        (p.width !== null && p.height !== null && p.height > p.width ? 'portrait' : 'landscape');
      const perOrientation = (queue: Array<{ width: number | null; height: number | null }>) => ({
        landscape: queue.filter((p) => orientationOf(p) === 'landscape').length,
        portrait: queue.filter((p) => orientationOf(p) === 'portrait').length,
      });
      const beforePerOrientation = perOrientation(status().unusedQueue as Array<{ width: number | null; height: number | null }>);
      const expectedDownloads = (5 - beforePerOrientation.landscape) + (5 - beforePerOrientation.portrait);
      expect(expectedDownloads).toBeGreaterThan(0);
      backend.handle('photo_reset_history', args);
      // Inline BEFORE return: each orientation topped to 5 unused, budget
      // counters moved by exactly that many, scheduled queue empty.
      const after = status();
      expect(perOrientation(after.unusedQueue as Array<{ width: number | null; height: number | null }>)).toEqual({ landscape: 5, portrait: 5 });
      expect(after.downloadsToday, JSON.stringify(args)).toBe(expectedDownloads);
      expect(after.rateLimitRemaining).toBe(before.rateLimitRemaining - expectedDownloads);
      expect(after.cachedBytes).toBeGreaterThan(before.cachedBytes);
      expect(after.unusedQueue).toHaveLength(before.queueLength + expectedDownloads);
      expect(after.isRefilling).toBe(false);
      expect(queued).toHaveLength(0);
      // Status was emitted around the awaited refill: first the refilling
      // snapshot (old counters), then the landed one (new counters).
      const queueEvents = events.filter(([e]) => e === 'photo-queue://updated').map(([, p]) => p as { isRefilling: boolean; downloadsToday: number });
      expect(queueEvents.length).toBeGreaterThanOrEqual(2);
      expect(queueEvents[0]).toMatchObject({ isRefilling: true, downloadsToday: 0 });
      expect(queueEvents.at(-1)).toMatchObject({ isRefilling: false, downloadsToday: expectedDownloads });
      // A later tick (microtask + any queued step) changes nothing: the
      // refill already landed, there is no second wave behind it.
      await Promise.resolve();
      for (const step of queued.splice(0)) step();
      expect(status().downloadsToday).toBe(expectedDownloads);
      expect(perOrientation(status().unusedQueue as Array<{ width: number | null; height: number | null }>)).toEqual({ landscape: 5, portrait: 5 });
    }
  });

  it('photo_reset_history requeues a NON-EMPTY shown pool back into the unused queue (scoped and reset-all)', () => {
    // With the pool empty (the inline-refill test above) requeue is
    // unobservable. Rotate twice so the pool holds a non-favorite photo
    // (seq3, mt-rainier) and the favorite seq1 (bald-mountain), then reset:
    // pooled photos of the reset scope(s) are unused again and must appear
    // in the queue; on-screen and other-scope pooled photos must not.
    const setup = () => {
      const backend = createMockBackend(() => {}, (fn) => fn());
      const status = () => backend.handle('photo_get_status') as {
        unusedQueue: Array<{ id: string }>; currentPhotoByMonitor: Record<string, { id: string } | null>; historyCount: number;
      };
      const queueIds = () => status().unusedQueue.map((p) => p.id);
      backend.handle('photo_rotate_next', { monitorId: 'DISPLAY-1' }); // seq3 shows, seq1 (favorite) pools
      backend.handle('photo_rotate_next', { monitorId: 'DISPLAY-1' }); // seq5 shows, seq3 pools
      expect(status().currentPhotoByMonitor['DISPLAY-1']!.id).toBe('demo-photo-0005');
      expect(queueIds()).not.toContain('demo-photo-0003'); // pooled, not queued
      expect(queueIds()).not.toContain('demo-photo-0001'); // pooled favorite, not queued
      return { backend, status, queueIds };
    };
    // Scoped reset: only the named album's pooled photo requeues.
    {
      const { backend, status, queueIds } = setup();
      backend.handle('photo_reset_history', { albumSlug: 'mt-rainier-astro' });
      expect(queueIds()).toContain('demo-photo-0003');
      // Other album's pooled favorite stays pooled (not queued)…
      expect(queueIds()).not.toContain('demo-photo-0001');
      // …the on-screen photo is never requeued underneath itself…
      expect(queueIds()).not.toContain('demo-photo-0005');
      expect(status().currentPhotoByMonitor['DISPLAY-1']!.id).toBe('demo-photo-0005');
      // History fixture total 14, plus one mt-rainier entry from seq3's
      // rotation above (3 mt entries); the scoped reset deletes those,
      // on-screen keep for mt-rainier is 0.
      expect(status().historyCount).toBe(13);
    }
    // Reset-all: every pooled photo (favorite included, per the backend
    // UNUSED predicate) requeues; displayed stays out.
    {
      const { backend, status, queueIds } = setup();
      backend.handle('photo_reset_history', {});
      expect(queueIds()).toContain('demo-photo-0003');
      expect(queueIds()).toContain('demo-photo-0001');
      expect(queueIds()).not.toContain('demo-photo-0005');
      expect(status().currentPhotoByMonitor['DISPLAY-1']!.id).toBe('demo-photo-0005');
      // Only the one on-screen history entry survives a reset-all.
      expect(status().historyCount).toBe(1);
    }
  });

  it('clamps photo_set_cache_limit writes to the 100 MB – 10 GB contract range', () => {
    const backend = createMockBackend(() => {}, () => {});
    const maxCacheBytes = () => (backend.handle('photo_get_status') as { maxCacheBytes: number }).maxCacheBytes;
    backend.handle('photo_set_cache_limit', { maxBytes: 1 });
    expect(maxCacheBytes()).toBe(100 * 1024 * 1024);
    // Zero is a valid u64 write: it clamps UP to the floor (it must not
    // disable eviction, and must not be rejected as a missing value).
    backend.handle('photo_set_cache_limit', { maxBytes: 0 });
    expect(maxCacheBytes()).toBe(100 * 1024 * 1024);
    // The exact bounds are in-range and pass through unchanged.
    backend.handle('photo_set_cache_limit', { maxBytes: 100 * 1024 * 1024 });
    expect(maxCacheBytes()).toBe(100 * 1024 * 1024);
    backend.handle('photo_set_cache_limit', { maxBytes: 10 * 1024 * 1024 * 1024 });
    expect(maxCacheBytes()).toBe(10 * 1024 * 1024 * 1024);
    backend.handle('photo_set_cache_limit', { maxBytes: 20 * 1024 * 1024 * 1024 });
    expect(maxCacheBytes()).toBe(10 * 1024 * 1024 * 1024);
    // In-range writes pass through unchanged.
    backend.handle('photo_set_cache_limit', { maxBytes: 500 * 1024 * 1024 });
    expect(maxCacheBytes()).toBe(500 * 1024 * 1024);
  });

  it('rejects non-finite or missing photo_set_cache_limit values instead of clamping them (Rust u64 argument)', () => {
    // Rust `photo_set_cache_limit(max_bytes: u64)`: NaN/Infinity serialize to
    // null and a missing argument fails deserialization, so the command
    // rejects before any clamping — it must not silently become the 100 MB
    // floor. Fractional, negative, non-number and > u64::MAX values fail the
    // same deserialization (serde rejects a JSON number outside u64 range).
    const backend = createMockBackend(() => {}, () => {});
    const maxCacheBytes = () => (backend.handle('photo_get_status') as { maxCacheBytes: number }).maxCacheBytes;
    const before = maxCacheBytes();
    for (const args of [
      { maxBytes: Number.NaN },
      { maxBytes: Number.POSITIVE_INFINITY },
      { maxBytes: Number.NEGATIVE_INFINITY },
      {},
      { maxBytes: undefined },
      { maxBytes: 1.5 },
      { maxBytes: (100 * 1024 * 1024) + 0.5 },
      { maxBytes: -1 },
      { maxBytes: -100 * 1024 * 1024 },
      { maxBytes: '524288000' },
      { maxBytes: null },
      { maxBytes: true },
      { maxBytes: 2 ** 64 }, // one past u64::MAX: Rust rejects, mock must too
      { maxBytes: Number.MAX_VALUE },
    ]) {
      expect(() => backend.handle('photo_set_cache_limit', args), JSON.stringify(args)).toThrow();
      expect(maxCacheBytes()).toBe(before);
    }
    // (u64::MAX itself cannot be expressed as a JS number distinct from 2**64,
    // so no in-range boundary value is pinned here — every value above must
    // reject and leave the stored limit untouched, asserted per case.)
  });

  it('photo_set_cache_limit evicts oldest POOLED photos only (queued-but-unshown retained), sparing favorites and displayed photos, and emits status', () => {
    const MBYTES = 1024 * 1024;
    const events: Array<[string, unknown]> = [];
    const queued: Array<() => void> = [];
    const backend = createMockBackend(
      (e, p) => events.push([e, p]),
      (fn) => { queued.push(fn); },
    );
    const status = () => backend.handle('photo_get_status') as {
      cachedBytes: number; maxCacheBytes: number; unusedQueue: Array<{ id: string; bytes: number }>;
      favoritePhotos: Array<{ id: string }>; currentPhotoByMonitor: Record<string, { id: string } | null>;
    };
    // Capture every initial photo's size for exact eviction arithmetic.
    const bytesById = new Map<string, number>();
    for (const p of [...status().unusedQueue, ...Object.values(status().currentPhotoByMonitor).filter(Boolean) as Array<{ id: string; bytes: number }>]) {
      bytesById.set(p.id, p.bytes);
    }
    const favoriteId = status().favoritePhotos[0].id; // demo-photo-0001 (DISPLAY-1's current, favorited)
    // Top the featured queue up (adds 2 photos, cached 92MB -> ~120MB) by
    // flushing the scheduled refill step.
    backend.handle('photo_trigger_refill');
    for (const step of queued.splice(0)) step();
    for (const p of status().unusedQueue) bytesById.set(p.id, p.bytes);
    const featuredQueueIds = status().unusedQueue.map((p) => p.id);
    // Rotate DISPLAY-1 twice: seq3 shows then retires to the pool, seq5 shows.
    // Pool afterwards (oldest lastShown first): [favoriteId (favorite), seq3].
    backend.handle('photo_rotate_next', { monitorId: 'DISPLAY-1' });
    backend.handle('photo_rotate_next', { monitorId: 'DISPLAY-1' });
    const displayedAfterRotates = status().currentPhotoByMonitor['DISPLAY-1']!.id;
    const cachedBefore = status().cachedBytes;
    expect(cachedBefore).toBeGreaterThan(100 * MBYTES);
    events.length = 0;
    backend.handle('photo_set_cache_limit', { maxBytes: 100 * MBYTES });
    const after = status();
    // Backend plan_cache_eviction(FINAL src semantics): the budget counts
    // only NON-favorite cached bytes, and the ONLY candidates are
    // non-favorite, already-shown (pooled), non-displayed photos, oldest
    // lastShownAt first — queued-but-unshown photos are never evicted by a
    // limit change. Rotations above pooled [favoriteId (favorite), seq3]
    // and left seq5 displayed, so seq3 is the sole candidate: even though
    // freeing it does not bring the non-favorite total under the floor,
    // nothing else may be evicted (seq4, the oldest QUEUED photo, retained
    // below distinguishes this from a queue-eviction order).
    const seq3 = featuredQueueIds[0];
    const seq5 = featuredQueueIds[1];
    expect(displayedAfterRotates).toBe(seq5);
    expect(after.cachedBytes).toBe(cachedBefore - bytesById.get(seq3)! - 15518925); // seq3 + seeded pooled demo-photo-0002 (15518925 B, oldest)
    expect(after.maxCacheBytes).toBe(100 * MBYTES);
    // Status emitted exactly once for the limit change, carrying the
    // post-eviction counters.
    const emitted = events.filter(([e]) => e === 'photo-queue://updated').map(([, p]) => p as { cachedBytes: number; maxCacheBytes: number });
    expect(emitted).toHaveLength(1);
    expect(emitted[0]).toMatchObject({ cachedBytes: after.cachedBytes, maxCacheBytes: 100 * MBYTES });
    // Protection: the favorite (oldest lastShownAt of all, pooled) and the
    // displayed photo survive eviction untouched.
    expect(status().favoritePhotos.map((p) => p.id)).toContain(favoriteId);
    expect(status().currentPhotoByMonitor['DISPLAY-1']!.id).toBe(displayedAfterRotates);
    // The evicted pooled id is KNOWN but not downloaded any more: favoriting fails.
    expect(() => backend.handle('photo_set_favorite', { photoId: seq3, favorite: true })).toThrow(/not downloaded/);
    // The displayed photo is protected (still favoritable as on-screen)…
    expect(backend.handle('photo_set_favorite', { photoId: seq5, favorite: true })).toBeNull();
    // …and queued-but-unshown photos are NEVER evicted by a limit change:
    // seq4 (oldest queued) is retained and still favorites fine, even though
    // the non-favorite total remains over the floor after seq3's eviction.
    expect(backend.handle('photo_set_favorite', { photoId: 'demo-photo-0004', favorite: true })).toBeNull();
  });

  it('photo_set_cache_limit eviction is multi-candidate oldest-first and stops at the budget', () => {
    const MBYTES = 1024 * 1024;
    const queued: Array<() => void> = [];
    const backend = createMockBackend(
      () => {},
      (fn) => { queued.push(fn); },
    );
    const status = () => backend.handle('photo_get_status') as {
      cachedBytes: number; favoritePhotos: Array<{ id: string; bytes: number }>;
      unusedQueue: Array<{ id: string; bytes: number }>; currentPhotoByMonitor: Record<string, { id: string; bytes: number } | null>;
    };
    const bytesById = new Map<string, number>();
    const remember = (p: { id: string; bytes: number }) => bytesById.set(p.id, p.bytes);
    const rememberAll = () => {
      status().unusedQueue.forEach(remember);
      status().favoritePhotos.forEach(remember);
      Object.values(status().currentPhotoByMonitor).filter(Boolean).forEach((p) => remember(p as { id: string; bytes: number }));
    };
    rememberAll();
    // Top the featured queue up first (this grows the cached non-favorite
    // total past the 100 MB floor by a mid-candidate-list margin)…
    backend.handle('photo_trigger_refill');
    for (const step of queued.splice(0)) step();
    rememberAll();
    // …then switch the status filter to ALL so the (featured-scoped)
    // status queue enumerates every queued photo — the eviction budget
    // counts ALL non-favorite cached bytes, including non-featured queued
    // ones that the default featured queue hides from this test.
    backend.handle('photo_set_filter', { mode: 'all', featuredOnly: false });
    rememberAll();
    // Rotate four times: the first three shown photos retire into the pool
    // (oldest lastShownAt first) and the fourth stays displayed. The
    // initial favorite pools too (protected).
    const shown: string[] = [];
    for (let i = 0; i < 4; i += 1) {
      backend.handle('photo_rotate_next', { monitorId: 'DISPLAY-1' });
      shown.push(status().currentPhotoByMonitor['DISPLAY-1']!.id);
      rememberAll();
    }
    const displayedId = shown[3];
    // Non-favorite pooled candidates, oldest shown first: the first three
    // photos these rotations showed (each retired by the next rotation).
    // Seeded demo-photo-0002 sits in the previously-shown pool (oldest
    // lastShownAt) and is the first eviction candidate.
    bytesById.set('demo-photo-0002', 15518925);
    const candidates = ['demo-photo-0002', ...shown.slice(0, 3)];
    const favoriteId = status().favoritePhotos[0].id;
    const cachedBefore = status().cachedBytes;
    // Backend accounting: budget counts non-favorite bytes only (every
    // distinct cached non-favorite photo: queued + pooled + displayed);
    // eviction frees oldest-first until the excess over the 100 MB floor
    // is covered, then STOPS (the remaining candidates must survive).
    const evictableIds = new Set<string>([
      ...status().unusedQueue.map((p) => p.id),
      ...candidates,
      ...Object.values(status().currentPhotoByMonitor).filter(Boolean).map((p) => (p as { id: string }).id),
    ]);
    evictableIds.add('demo-photo-0002');
    evictableIds.delete(favoriteId);
    const evictableBytes = [...evictableIds].reduce((sum, id) => sum + bytesById.get(id)!, 0);
    // Choose the limit from the ACTUAL evictable total so the excess lands
    // strictly inside the candidate list (past candidate 0, within
    // candidate 1): `photo_set_filter`'s backend-accurate inline refill is
    // orientation-aware and tops each orientation up, so a fixed 100 MB
    // floor no longer lands mid-list (it would evict all three). The
    // resulting limit stays above the 100 MB clamp floor because the
    // 100 MB excess already exceeds candidates 0+1.
    const limitBytes = evictableBytes - (bytesById.get(candidates[0])! + Math.floor(bytesById.get(candidates[1])! / 2));
    expect(limitBytes).toBeGreaterThanOrEqual(100 * MBYTES);
    const bytesToFree = evictableBytes - limitBytes;
    const expectedEvicted: string[] = [];
    let remaining = bytesToFree;
    for (const id of candidates) {
      if (remaining <= 0) break;
      expectedEvicted.push(id);
      remaining -= bytesById.get(id)!;
    }
    // Setup precondition: the floor must fall strictly inside the candidate
    // list, or this test would pin single/no-candidate eviction again.
    // Multi-candidate pin: the excess is sized to cover candidate 0 plus
    // half of candidate 1, so at least TWO candidates must evict.
    expect(expectedEvicted.length).toBeGreaterThanOrEqual(2);
    expect(expectedEvicted.length).toBeLessThan(candidates.length);
    const expectedRetained = candidates.filter((id) => !expectedEvicted.includes(id));
    backend.handle('photo_set_cache_limit', { maxBytes: limitBytes });
    // Evicted oldest-first: exactly the simulated prefix is gone (known but
    // no longer downloaded)…
    for (const id of expectedEvicted) {
      expect(() => backend.handle('photo_set_favorite', { photoId: id, favorite: true }), id).toThrow(/not downloaded/);
    }
    // …and stop-at-budget: every later candidate survives in the pool.
    for (const id of expectedRetained) {
      expect(backend.handle('photo_set_favorite', { photoId: id, favorite: true }), id).toBeNull();
    }
    expect(status().cachedBytes).toBe(cachedBefore - expectedEvicted.reduce((sum, id) => sum + bytesById.get(id)!, 0));
    // Protection still holds around the multi-candidate eviction.
    expect(status().favoritePhotos.map((p) => p.id)).toContain(favoriteId);
    expect(status().currentPhotoByMonitor['DISPLAY-1']!.id).toBe(displayedId);
    expect(backend.handle('photo_set_favorite', { photoId: displayedId, favorite: true })).toBeNull();
  });

  it('photo_clear_cache deletes non-favorite pooled (and queued) photos, keeps favorites/on-screen, and recomputes cachedBytes', () => {
    const events: Array<[string, unknown]> = [];
    const queued: Array<() => void> = [];
    const backend = createMockBackend(
      (e, p) => events.push([e, p]),
      (fn) => { queued.push(fn); },
    );
    const status = () => backend.handle('photo_get_status') as {
      cachedBytes: number; unusedQueue: Array<{ id: string; bytes: number }>;
      favoritePhotos: Array<{ id: string; bytes: number }>; currentPhotoByMonitor: Record<string, { id: string; bytes: number } | null>;
    };
    const bytesById = new Map<string, number>();
    const remember = (p: { id: string; bytes: number }) => bytesById.set(p.id, p.bytes);
    status().unusedQueue.forEach(remember);
    Object.values(status().currentPhotoByMonitor).filter(Boolean).forEach((p) => remember(p as { id: string; bytes: number }));
    const favoriteId = status().favoritePhotos[0].id;
    backend.handle('photo_trigger_refill');
    for (const step of queued.splice(0)) step();
    status().unusedQueue.forEach(remember);
    const featuredIds = status().unusedQueue.map((p) => p.id);
    const seq3 = featuredIds[0];
    const seq7 = featuredIds[2];
    // Two rotations: seq3 shows, then seq5 shows and seq3 retires into the
    // previously-shown pool (non-favorite); seq7 stays queued.
    backend.handle('photo_rotate_next', { monitorId: 'DISPLAY-1' });
    backend.handle('photo_rotate_next', { monitorId: 'DISPLAY-1' });
    const pooledId = seq3;
    const keptIds = new Set<string>([
      favoriteId,
      ...Object.values(status().currentPhotoByMonitor).filter(Boolean).map((p) => (p as { id: string }).id),
    ]);
    const expectedKeptBytes = [...keptIds].reduce((sum, id) => sum + bytesById.get(id)!, 0);
    expect(status().cachedBytes).toBeGreaterThan(expectedKeptBytes);
    const cachedBytesBeforeClear = status().cachedBytes;
    events.length = 0;
    backend.handle('photo_clear_cache');
    // cachedBytes is exactly the distinct favorite + on-screen set now.
    expect(status().cachedBytes).toBe(expectedKeptBytes);
    // Backend `photo_clear_cache` ends with emit_status: exactly one
    // photo-queue://updated carrying the post-clear (dropped) cachedBytes —
    // other windows must learn the cache shrank without a status re-read.
    const emitted = events.filter(([e]) => e === 'photo-queue://updated').map(([, p]) => p as { cachedBytes: number });
    expect(emitted).toHaveLength(1);
    expect(emitted[0].cachedBytes).toBe(expectedKeptBytes);
    expect(emitted[0].cachedBytes).toBeLessThan(cachedBytesBeforeClear);
    expect(status().currentPhotoByMonitor['DISPLAY-1']).toBeTruthy();
    // The non-favorite pooled photo's file is GONE (pool deletion): it is a
    // known id but no longer downloaded, so favoriting it fails.
    expect(() => backend.handle('photo_set_favorite', { photoId: pooledId, favorite: true })).toThrow(/not downloaded/);
    // A non-favorite QUEUED photo (seq7, never shown) was cleared the same way.
    expect(() => backend.handle('photo_set_favorite', { photoId: seq7, favorite: true })).toThrow(/not downloaded/);
    // The favorite (pooled) and on-screen photos stay cached/favoritable.
    expect(status().favoritePhotos.map((p) => p.id)).toEqual([favoriteId]);
    expect(backend.handle('photo_set_favorite', { photoId: favoriteId, favorite: true })).toBeNull();
  });

  it('rejects commands outside the contract', () => {
    const backend = createMockBackend();
    expect(() => backend.handle('photo_unknown_command')).toThrow(/Unhandled command/);
  });

  it('answers the plugin commands used by the UI', () => {
    const backend = createMockBackend();
    expect(backend.handle('plugin:app|version')).toBe('1.0.0');
    expect(backend.handle('plugin:updater|check', {})).toBeNull();
    expect(backend.handle('plugin:window|get_all_windows')).toEqual(['main', 'tray-popover']);
    expect(backend.handle('plugin:window|hide')).toBeNull();
  });

  it('returns contract-shaped data for the read commands', () => {
    const backend = createMockBackend();
    const status = backend.handle('photo_get_status') as {
      unusedQueue: unknown[]; maxCacheBytes: number;
      albumTitles: Record<string, string>; downloadsToday: number; downloadsPerDay: number;
    };
    // The status queue is filter-scoped (backend list_unused_queue): the
    // default filter is 'featured' and 3 of the 5 sample queue photos are
    // featured, so the contract-shaped status carries those 3.
    expect(status.unusedQueue).toHaveLength(3);
    expect(status.unusedQueue.every((p) => (p as { featured: boolean }).featured)).toBe(true);
    expect(status.maxCacheBytes).toBe(2 * 1024 * 1024 * 1024);
    // The Rust PhotoStatus carries the daily download budget and known album
    // titles; the preview must expose the same fields with its sample values.
    expect(status.downloadsPerDay).toBe(48);
    expect(status.downloadsToday).toBe(0);
    expect(status.albumTitles).toEqual({
      'bald-mountain-11-1': 'Bald Mountain 11/1',
      'cape-horn-11-7': 'Cape Horn 11/7',
      'seattle-street-night': 'Seattle Street Night',
      'husky-stadium-sports': 'Husky Stadium',
      'mt-rainier-astro': 'Mt. Rainier Milky Way',
    });
    expect((backend.handle('monitors_list') as unknown[]).length).toBeGreaterThanOrEqual(2);
    expect((backend.handle('library_list_wallpapers') as Array<{ type: string }>).map((w) => w.type).sort()).toEqual(
      ['application', 'scene', 'video', 'web']
    );
    expect(backend.handle('update_feed_status')).toBe('ok');
  });

  it('rotates from the local queue and emits wallpaper://changed + photo-queue://updated', () => {
    const events: string[] = [];
    // Capture (don't run) the background-refill step so its orientation/
    // top counts can be asserted: rotate picks the head of the filtered
    // queue, dropping that orientation to the <=2 refill threshold and
    // scheduling ONE per-orientation refill pass, which tops EACH
    // present orientation up separately (asserted below).
    const queued: Array<() => void> = [];
    const backend = createMockBackend((e) => events.push(e), (fn) => { queued.push(fn); });
    const status = () => backend.handle('photo_get_status') as {
      downloadsToday: number; cachedBytes: number; rateLimitRemaining: number;
      unusedQueue: Array<{ id: string; width: number | null; height: number | null }>;
    };
    const perOrientation = (queue: Array<{ width: number | null; height: number | null }>) => ({
      landscape: queue.filter((p) => !(p.width !== null && p.height !== null && p.height > p.width)).length,
      portrait: queue.filter((p) => p.width !== null && p.height !== null && p.height > p.width).length,
    });
    const before = status();
    const beforeId = before.unusedQueue[0].id;
    expect(perOrientation(before.unusedQueue)).toEqual({ landscape: 3, portrait: 0 });
    const shown = backend.handle('photo_rotate_next', { monitorId: 'DISPLAY-1' }) as { id: string };
    expect(shown.id).toBe(beforeId);
    expect(events).toContain('wallpaper://changed');
    expect(events).toContain('photo-queue://updated');
    // Background refill is SCHEDULED, not landed: one step queued, the
    // filtered queue sits at 2 unused, no downloads counted yet.
    expect(queued).toHaveLength(1);
    const mid = status();
    expect(perOrientation(mid.unusedQueue)).toEqual({ landscape: 2, portrait: 0 });
    expect(mid.downloadsToday).toBe(before.downloadsToday);
    for (const step of queued.splice(0)) step();
    // The background pass tops EACH present orientation to 5 (per-orientation
    // refill like Rust trigger_refill): landscape 2->5 and portrait 0->5,
    // deterministically {landscape:5, portrait:5} for this fixture, with
    // exactly the 8-photo top-up counted as downloads and rate-limit spent.
    const after = status();
    expect(perOrientation(after.unusedQueue)).toEqual({ landscape: 5, portrait: 5 });
    expect(after.unusedQueue).toHaveLength(10);
    expect(after.downloadsToday).toBe(before.downloadsToday + 8);
    expect(after.rateLimitRemaining).toBe(before.rateLimitRemaining - 8);
    expect(after.cachedBytes).toBeGreaterThan(mid.cachedBytes);
    expect(after.cachedBytes).toBeGreaterThan(before.cachedBytes);
  });

  it('retires the displaced photo into the previously-shown pool on rotate, workshop apply, none apply and playlist-workshop apply', () => {
    // Retirement is observable only through the pool: after each trigger the
    // displaced photo is in NO other set (not queued — showing removed it,
    // not current — the trigger displaced it, not favorited), so a successful
    // favorite of it can only have found it in the shown pool.
    const setup = () => {
      const backend = createMockBackend(() => {}, (fn) => fn());
      const status = () => backend.handle('photo_get_status') as {
        currentPhotoByMonitor: Record<string, { id: string } | null>; favoritePhotos: Array<{ id: string }>;
      };
      // Rotate once so a NON-favorite photo (seq3) is DISPLAY-1's current.
      backend.handle('photo_rotate_next', { monitorId: 'DISPLAY-1' });
      const displacedId = status().currentPhotoByMonitor['DISPLAY-1']!.id;
      expect(status().favoritePhotos.map((p) => p.id)).not.toContain(displacedId);
      return { backend, status, displacedId };
    };
    const expectPooled = (backend: ReturnType<typeof createMockBackend>, status: () => { favoritePhotos: Array<{ id: string }> }, id: string) => {
      expect(backend.handle('photo_set_favorite', { photoId: id, favorite: true })).toBeNull();
      expect(status().favoritePhotos.map((p) => p.id)).toContain(id);
    };

    // (a) Rotation away: seq3 shows, next rotation retires it to the pool.
    {
      const { backend, status, displacedId } = setup();
      backend.handle('photo_rotate_next', { monitorId: 'DISPLAY-1' });
      expect(status().currentPhotoByMonitor['DISPLAY-1']!.id).not.toBe(displacedId);
      expectPooled(backend, status, displacedId);
    }
    // (b) Direct Workshop apply replaces the photo runtime: previous retires.
    {
      const { backend, status, displacedId } = setup();
      backend.handle('monitor_apply_wallpaper', { monitorId: 'DISPLAY-1', source: { kind: 'workshop', wallpaperId: 'workshop:2841928371' } });
      expect(status().currentPhotoByMonitor['DISPLAY-1']).toBeNull();
      expectPooled(backend, status, displacedId);
    }
    // (c) "No wallpaper" apply clears the on-screen photo into the pool.
    {
      const { backend, status, displacedId } = setup();
      backend.handle('monitor_apply_wallpaper', { monitorId: 'DISPLAY-1', source: { kind: 'none' } });
      expect(status().currentPhotoByMonitor['DISPLAY-1']).toBeNull();
      expectPooled(backend, status, displacedId);
    }
    // (d) A playlist Workshop item replaces the photo runtime: previous retires.
    {
      const { backend, status, displacedId } = setup();
      backend.handle('playlist_save', {
        playlist: { playlistId: 'pool-retire-pl', name: 'Pool Retire', mode: 'workshop_only', intervalSeconds: 60, items: [{ kind: 'workshop', wallpaperId: 'workshop:2841928371' }] },
      });
      backend.handle('monitor_apply_wallpaper', { monitorId: 'DISPLAY-1', source: { kind: 'playlist', playlistId: 'pool-retire-pl' } });
      expect(status().currentPhotoByMonitor['DISPLAY-1']).toBeNull();
      expectPooled(backend, status, displacedId);
    }
    // (e) Playlist photo runtime: applying a photos playlist reuses the
    // on-screen photo as the playlist's runtime (null activeWallpaperId);
    // an explicit rotation from that runtime is allowed and retires the
    // displaced photo into the pool, like any other rotation.
    {
      const { backend, status, displacedId } = setup();
      backend.handle('playlist_save', {
        playlist: { playlistId: 'pool-retire-photo-pl', name: 'Pool Retire Photos', mode: 'photos_only', intervalSeconds: 60, items: [{ kind: 'photo_api_draw' }] },
      });
      backend.handle('monitor_apply_wallpaper', { monitorId: 'DISPLAY-1', source: { kind: 'playlist', playlistId: 'pool-retire-photo-pl' } });
      // Reused, not displaced yet: the same photo is the playlist runtime now.
      expect(status().currentPhotoByMonitor['DISPLAY-1']!.id).toBe(displacedId);
      backend.handle('photo_rotate_next', { monitorId: 'DISPLAY-1' });
      expect(status().currentPhotoByMonitor['DISPLAY-1']!.id).not.toBe(displacedId);
      expectPooled(backend, status, displacedId);
    }
    // (f) Empty Photo{None} playlist runtime: a none apply clears the
    // display, applying the photos playlist draws a fresh photo into the
    // empty runtime, and rotating THAT playlist runtime retires the drawn
    // photo into the pool.
    {
      const { backend, status } = setup();
      backend.handle('playlist_save', {
        playlist: { playlistId: 'pool-retire-empty-pl', name: 'Pool Retire Empty', mode: 'photos_only', intervalSeconds: 60, items: [{ kind: 'photo_api_draw' }] },
      });
      backend.handle('monitor_apply_wallpaper', { monitorId: 'DISPLAY-1', source: { kind: 'none' } });
      expect(status().currentPhotoByMonitor['DISPLAY-1']).toBeNull();
      backend.handle('monitor_apply_wallpaper', { monitorId: 'DISPLAY-1', source: { kind: 'playlist', playlistId: 'pool-retire-empty-pl' } });
      const drawnId = status().currentPhotoByMonitor['DISPLAY-1']!.id;
      expect(status().favoritePhotos.map((p) => p.id)).not.toContain(drawnId);
      backend.handle('photo_rotate_next', { monitorId: 'DISPLAY-1' });
      expect(status().currentPhotoByMonitor['DISPLAY-1']!.id).not.toBe(drawnId);
      expectPooled(backend, status, drawnId);
    }
    // (g) TRUE empty Photo{None} playlist runtime, constructed WITHOUT any
    // draw: with the Albums filter matching nothing (no album enabled), a
    // none-apply clears the display and applying the photos playlist CANNOT
    // draw (its draw falls back to the empty current photo). The runtime is
    // a playlist source with a null wallpaper and NO current photo — unlike
    // (f), where the apply itself drew. An explicit rotation from there is
    // allowed (Photo{None} is a photo runtime) and draws the first photo;
    // re-enabling the album via photo_add_album must not draw by itself.
    {
      const backend = createMockBackend(() => {}, (fn) => fn());
      const status = () => backend.handle('photo_get_status') as {
        currentPhotoByMonitor: Record<string, { id: string } | null>; favoritePhotos: Array<{ id: string }>;
        downloadsToday: number; cachedBytes: number; rateLimitRemaining: number; unusedQueue: Array<{ id: string }>;
      };
      // Disable the only saved album, then switch to the Albums filter:
      // matches nothing, refill overrides are null, no draw is possible.
      backend.handle('photo_toggle_album', { albumSlug: 'bald-mountain-11-1', enabled: false });
      backend.handle('photo_set_filter', { mode: 'albums', featuredOnly: false });
      backend.handle('playlist_save', {
        playlist: { playlistId: 'pool-retire-true-empty-pl', name: 'True Empty', mode: 'photos_only', intervalSeconds: 60, items: [{ kind: 'photo_api_draw' }] },
      });
      backend.handle('monitor_apply_wallpaper', { monitorId: 'DISPLAY-1', source: { kind: 'none' } });
      expect(status().currentPhotoByMonitor['DISPLAY-1']).toBeNull();
      backend.handle('monitor_apply_wallpaper', { monitorId: 'DISPLAY-1', source: { kind: 'playlist', playlistId: 'pool-retire-true-empty-pl' } });
      // The apply drew NOTHING: a genuine Photo{None} playlist runtime.
      expect(status().currentPhotoByMonitor['DISPLAY-1']).toBeNull();
      const monitor = (backend.handle('monitors_list') as Array<{ monitorId: string; activeSource: unknown; activeWallpaperId: string | null }>)
        .find((m) => m.monitorId === 'DISPLAY-1')!;
      expect(monitor.activeSource).toEqual({ kind: 'playlist', playlistId: 'pool-retire-true-empty-pl' });
      expect(monitor.activeWallpaperId).toBeNull();
      // photo_add_album re-enables the album AND runs the awaited refill
      // (Rust parity, round 26/27): the empty playlist runtime draws the
      // head of the filtered queue.
      backend.handle('photo_add_album', { urlOrSlug: 'bald-mountain-11-1' });
      const drawnId = status().currentPhotoByMonitor['DISPLAY-1']!.id;
      expect(drawnId).toBe('demo-photo-0005');
      expect(status().unusedQueue.map((p) => p.id)).not.toContain(drawnId);
      // Rotating THAT photo away retires it into the pool.
      backend.handle('photo_rotate_next', { monitorId: 'DISPLAY-1' });
      expect(status().currentPhotoByMonitor['DISPLAY-1']!.id).not.toBe(drawnId);
      expectPooled(backend, status, drawnId);
    }
  });

  it('pool fallback: with the queue exhausted and no download budget, rotation reuses the oldest previously-shown photo BEFORE favorites', () => {
    const queued: Array<() => void> = [];
    const backend = createMockBackend(() => {}, (fn) => { queued.push(fn); });
    const status = () => backend.handle('photo_get_status') as {
      currentPhotoByMonitor: Record<string, { id: string } | null>; favoritePhotos: Array<{ id: string }>;
      downloadsToday: number; unusedQueue: Array<{ id: string; width: number; height: number }>; historyCount: number;
    };
    const favoriteId = status().favoritePhotos[0].id; // demo-photo-0001, DISPLAY-1's initial current
    // Orientation counts of the filtered queue, captured around the
    // scheduled refill below so its per-orientation work is asserted
    // (not just that SOME download happened).
    const orientationCounts = () => ({
      landscape: status().unusedQueue.filter((p) => p.width >= p.height).length,
      portrait: status().unusedQueue.filter((p) => p.height > p.width).length,
    });
    const countsBeforeRefill = orientationCounts();
    // Exhaust the daily download budget: 1/day, one triggered refill spends it.
    // exhaustionAutoReset is OFF for this leg (round-20): with it on, the
    // mock's refill auto-resets the shown history at zero budget and the
    // pool fallback below would never run — this pin isolates pool order.
    backend.handle('settings_update', { settings: { photoDownloadsPerDay: 1, exhaustionAutoReset: false } });
    backend.handle('photo_trigger_refill');
    for (const step of queued.splice(0)) step();
    expect(status().downloadsToday).toBeGreaterThan(0);
    // The scheduled refill is orientation-aware even under the tight
    // budget: BOTH present orientations gain queued photos (landscape
    // loop, then portrait — never a single shared pool), neither exceeds
    // the per-orientation target of 5, and every gained photo is exactly
    // one counted download.
    const countsAfterRefill = orientationCounts();
    expect(countsAfterRefill.landscape).toBeGreaterThan(countsBeforeRefill.landscape);
    expect(countsAfterRefill.portrait).toBeGreaterThan(countsBeforeRefill.portrait);
    expect(countsAfterRefill.landscape).toBeLessThanOrEqual(5);
    expect(countsAfterRefill.portrait).toBeLessThanOrEqual(5);
    expect(status().downloadsToday).toBe(
      (countsAfterRefill.landscape - countsBeforeRefill.landscape)
      + (countsAfterRefill.portrait - countsBeforeRefill.portrait),
    );
    // Rotate through every DISPLAY-1-matching queued photo until the matching
    // queue is exhausted. The scheduled refill is orientation-aware (it tops
    // up each present orientation), so the exact queued ids are derived from
    // status rather than assumed: DISPLAY-1 is the landscape display
    // (width >= height). Each displaced current retires to the pool in shown
    // order, starting with the initial current (favoriteId).
    const shownOrder: string[] = [status().currentPhotoByMonitor['DISPLAY-1']!.id];
    for (let guard = 0; guard < 24; guard += 1) {
      if (!status().unusedQueue.some((p) => p.width >= p.height)) break;
      const shown = backend.handle('photo_rotate_next', { monitorId: 'DISPLAY-1' }) as { id: string };
      shownOrder.push(shown.id);
    }
    expect(status().unusedQueue.some((p) => p.width >= p.height)).toBe(false);
    expect(shownOrder.length).toBeGreaterThanOrEqual(3);
    // Pool (oldest lastShownAt first) is every shown photo except the one
    // currently displayed (shownOrder's last).
    const pooledNewer = shownOrder[1];
    // Rewire the favorites preference WITHOUT touching pool order: unfavorite
    // the pool's oldest entry and favorite a NEWER pooled photo. Favorites
    // now prefers pooledNewer; the pool still prefers favoriteId. The next rotation
    // (queue matching is exhausted, budget is 0, so refill adds nothing and
    // the fallback runs) distinguishes the two orders.
    backend.handle('photo_set_favorite', { photoId: favoriteId, favorite: false });
    backend.handle('photo_set_favorite', { photoId: pooledNewer, favorite: true });
    expect(status().favoritePhotos.map((p) => p.id)).toEqual([pooledNewer]);
    const historyBeforePoolReshow = status().historyCount;
    const shown = backend.handle('photo_rotate_next', { monitorId: 'DISPLAY-1' }) as { id: string };
    expect(shown.id).toBe(favoriteId);
    expect(status().currentPhotoByMonitor['DISPLAY-1']!.id).toBe(favoriteId);
    // The pool fallback RE-SHOWS favoriteId, which is already in history:
    // the distinct-photo count must not move for the re-show.
    expect(status().historyCount).toBe(historyBeforePoolReshow);
  });

  it('exhaustion ON leg: zero daily budget + empty queue auto-resets shown history and refills from the pool with NO downloads', () => {
    const queued: Array<() => void> = [];
    const backend = createMockBackend(() => {}, (fn) => { queued.push(fn); });
    const status = () => backend.handle('photo_get_status') as {
      currentPhotoByMonitor: Record<string, { id: string } | null>; downloadsToday: number;
      unusedQueue: Array<{ id: string; width: number; height: number }>; historyCount: number;
    };
    // Exhaust the daily budget (1/day, one triggered refill spends it) with
    // exhaustionAutoReset ON (the default; sibling pool pin uses OFF).
    backend.handle('settings_update', { settings: { photoDownloadsPerDay: 1, exhaustionAutoReset: true } });
    backend.handle('photo_trigger_refill');
    for (const step of queued.splice(0)) step();
    const downloadsAtExhaustion = status().downloadsToday;
    expect(downloadsAtExhaustion).toBeGreaterThan(0);
    // Drain every DISPLAY-1-matching (landscape) queued photo; each
    // displaced current retires to the previously-shown pool.
    const shownOrder: string[] = [status().currentPhotoByMonitor['DISPLAY-1']!.id];
    for (let guard = 0; guard < 24; guard += 1) {
      if (!status().unusedQueue.some((p) => p.width >= p.height)) break;
      const shown = backend.handle('photo_rotate_next', { monitorId: 'DISPLAY-1' }) as { id: string };
      shownOrder.push(shown.id);
    }
    expect(status().unusedQueue.some((p) => p.width >= p.height)).toBe(false);
    expect(shownOrder.length).toBeGreaterThanOrEqual(3);
    const historyBefore = status().historyCount;
    expect(historyBefore).toBeGreaterThan(2);
    // Zero budget, empty matching queue, auto-reset ON: the next rotate's
    // refill resets the filtered shown history (on-screen photos keep
    // theirs) and returns the pool to the queue — the draw succeeds from
    // previously-shown photos with downloadsToday UNMOVED.
    const shown = backend.handle('photo_rotate_next', { monitorId: 'DISPLAY-1' }) as { id: string };
    expect(shownOrder).toContain(shown.id);
    // The exhausted rotation really ROTATED: the drawn photo is not the
    // one that was on screen before it (shownOrder's last entry) — a
    // silent re-show of the current photo would pass the contains check.
    expect(shown.id).not.toBe(shownOrder[shownOrder.length - 1]);
    expect(status().currentPhotoByMonitor['DISPLAY-1']!.id).toBe(shown.id);
    expect(status().downloadsToday).toBe(downloadsAtExhaustion);
    // The auto-reset dropped the pre-reset shown history (on-screen
    // photos keep theirs): strictly fewer distinct photos are counted
    // than before the exhausted rotation.
    expect(status().historyCount).toBeLessThan(historyBefore);
  });

  it('rotation-exhausted throw leg: empty queue + emptied pool/favorites at zero budget surfaces the exact no-photo error', () => {
    const queued: Array<() => void> = [];
    const backend = createMockBackend(() => {}, (fn) => { queued.push(fn); });
    const status = () => backend.handle('photo_get_status') as {
      currentPhotoByMonitor: Record<string, { id: string } | null>; downloadsToday: number;
      unusedQueue: Array<{ id: string }>; favoritePhotos: Array<{ id: string }>;
    };
    backend.handle('settings_update', { settings: { photoDownloadsPerDay: 1, exhaustionAutoReset: false } });
    backend.handle('photo_trigger_refill');
    for (const step of queued.splice(0)) step();
    expect(status().downloadsToday).toBeGreaterThan(0); // daily budget spent
    // Drain the queue by rotating DISPLAY-1, tracking every shown id.
    const shownOrder: string[] = [status().currentPhotoByMonitor['DISPLAY-1']!.id];
    for (let guard = 0; guard < 24; guard += 1) {
      if (status().unusedQueue.length === 0) break;
      try {
        const shown = backend.handle('photo_rotate_next', { monitorId: 'DISPLAY-1' }) as { id: string };
        shownOrder.push(shown.id);
      } catch { break; }
    }
    // Drain precondition: at least three distinct shown photos were
    // retired into the pool (initial + >=2 rotations), so the emptying
    // loop below really had a multi-photo pool to clear — a drain that
    // stopped at the first rotation would pass vacuously.
    expect(shownOrder.length).toBeGreaterThanOrEqual(3);
    // Empty every fallback source: blacklist whatever remains queued and
    // every pooled (previously-shown) photo, unfavorite all favorites.
    for (const p of [...status().unusedQueue]) {
      backend.handle('photo_blacklist_and_skip', { photoId: p.id });
    }
    const currentId = status().currentPhotoByMonitor['DISPLAY-1']!.id;
    for (const id of shownOrder) {
      if (id !== currentId) backend.handle('photo_blacklist_and_skip', { photoId: id });
    }
    for (const fav of [...status().favoritePhotos]) {
      backend.handle('photo_set_favorite', { photoId: fav.id, favorite: false });
    }
    // Albums filter with NO enabled album matches nothing at all, so the
    // rotation refill cannot download a replacement either.
    const albums = backend.handle('photo_list_albums') as Array<{ albumSlug: string; isEnabled: boolean }>;
    for (const album of albums) {
      if (album.isEnabled) backend.handle('photo_toggle_album', { albumSlug: album.albumSlug, enabled: false });
    }
    backend.handle('photo_set_filter', { mode: 'albums', featuredOnly: false });
    expect(status().unusedQueue).toEqual([]);
    expect(status().favoritePhotos).toEqual([]);
    expect(status().downloadsToday).toBeGreaterThan(0);
    // Empty queue + empty pool + no favorites + spent budget: the exact
    // backend error surfaces (never a silent re-show of the current photo).
    expect(() => backend.handle('photo_rotate_next', { monitorId: 'DISPLAY-1' }))
      .toThrow(/^No photo for this display yet\. Try another photo source\.$/);
    expect(status().currentPhotoByMonitor['DISPLAY-1']!.id).toBe(currentId);
  });

  it('history counts DISTINCT photos: a pool re-show does not increment, and a reset-then-reshow counts exactly once', () => {
    // Backend photos_history is keyed by photo_id (upsert): showing the same
    // photo again updates its row, never a second count. Both directions
    // pinned: (1) re-showing a pooled photo that is already in history
    // leaves historyCount unchanged; (2) after its album history is reset
    // (row deleted), the next show counts +1 again — and only once.
    const backend = createMockBackend(() => {}, (fn) => fn());
    const status = () => backend.handle('photo_get_status') as {
      currentPhotoByMonitor: Record<string, { id: string } | null>; favoritePhotos: Array<{ id: string }>; historyCount: number;
    };
    const favoriteId = status().favoritePhotos[0].id; // demo-photo-0001 (bald-mountain), seeded in history
    backend.handle('photo_rotate_next', { monitorId: 'DISPLAY-1' }); // favorite pools; a new photo shows (+1)
    const afterFirstRotate = status().historyCount;
    // (1) Pool re-show via apply-favorite: already counted -> no increment.
    backend.handle('photo_apply_favorite', { monitorId: 'DISPLAY-1', photoId: favoriteId });
    expect(status().currentPhotoByMonitor['DISPLAY-1']!.id).toBe(favoriteId);
    expect(status().historyCount).toBe(afterFirstRotate);
    // Rotate it away (pools again), then reset its album's history scoped:
    // the favorite is not on screen, so its history row is deleted.
    backend.handle('photo_rotate_next', { monitorId: 'DISPLAY-1' });
    expect(status().currentPhotoByMonitor['DISPLAY-1']!.id).not.toBe(favoriteId);
    backend.handle('photo_reset_history', { albumSlug: 'bald-mountain-11-1' });
    const afterReset = status().historyCount;
    // (2) Reset-then-reshow: counts exactly once again.
    backend.handle('photo_apply_favorite', { monitorId: 'DISPLAY-1', photoId: favoriteId });
    expect(status().currentPhotoByMonitor['DISPLAY-1']!.id).toBe(favoriteId);
    expect(status().historyCount).toBe(afterReset + 1);
    // …and a further pool re-show does not count a second time.
    backend.handle('photo_rotate_next', { monitorId: 'DISPLAY-1' });
    const afterRerotate = status().historyCount;
    backend.handle('photo_apply_favorite', { monitorId: 'DISPLAY-1', photoId: favoriteId });
    expect(status().historyCount).toBe(afterRerotate);
  });

  it('blacklisting a pooled photo removes it (and its favorite) from every pool, once', () => {
    const backend = createMockBackend(() => {}, (fn) => fn());
    const status = () => backend.handle('photo_get_status') as {
      currentPhotoByMonitor: Record<string, { id: string } | null>; favoritePhotos: Array<{ id: string }>; blacklistCount: number;
    };
    backend.handle('photo_rotate_next', { monitorId: 'DISPLAY-1' });
    const pooledId = status().currentPhotoByMonitor['DISPLAY-1']!.id; // seq3, about to retire
    backend.handle('photo_rotate_next', { monitorId: 'DISPLAY-1' }); // seq3 -> pool
    // Favorite it FROM the pool first (proves pool membership), then blacklist.
    expect(backend.handle('photo_set_favorite', { photoId: pooledId, favorite: true })).toBeNull();
    expect(status().favoritePhotos.map((p) => p.id)).toContain(pooledId);
    expect(backend.handle('photo_blacklist_and_skip', { photoId: pooledId })).toBeNull();
    expect(status().blacklistCount).toBe(1);
    expect(status().favoritePhotos.map((p) => p.id)).not.toContain(pooledId);
    // Gone from queue/current/pool/favorites and blacklisted: re-favoriting
    // fails with the BLACKLIST message (backend checks blacklist before
    // file-presence — round-20 mock parity change).
    expect(() => backend.handle('photo_set_favorite', { photoId: pooledId, favorite: true })).toThrow(/is blacklisted; cannot favorite it/);
    // Blacklisting the same id again is a distinct-id no-op (count stays 1).
    expect(backend.handle('photo_blacklist_and_skip', { photoId: pooledId })).toBeNull();
    expect(status().blacklistCount).toBe(1);
  });

  it('blacklist decrements cachedBytes EXACTLY once per photo (pooled, queued and on-screen) and emits status on every call', () => {
    // Backend `photo_blacklist_and_skip` deletes the cached file (its bytes
    // leave cached_bytes exactly once — the count is distinct ids) and ALWAYS
    // ends with emit_status, for every pool placement and every repeat.
    const make = () => {
      const events: Array<[string, unknown]> = [];
      const queued: Array<() => void> = [];
      const backend = createMockBackend(
        (e, p) => events.push([e, p]),
        (fn) => { queued.push(fn); },
      );
      const status = () => backend.handle('photo_get_status') as {
        cachedBytes: number; blacklistCount: number;
        unusedQueue: Array<{ id: string; bytes: number }>;
        favoritePhotos: Array<{ id: string; bytes: number }>;
        currentPhotoByMonitor: Record<string, { id: string; bytes: number } | null>;
      };
      const queueEvents = () => events.filter(([e]) => e === 'photo-queue://updated').map(([, p]) => p as { cachedBytes: number });
      return { backend, events, status, queueEvents };
    };
    // Pooled (previously-shown, not queued/current/favorite): bytes leave
    // exactly once; a repeat blacklist neither decrements again nor skips
    // the status emit the backend sends unconditionally.
    {
      const { backend, status, queueEvents } = make();
      backend.handle('photo_rotate_next', { monitorId: 'DISPLAY-1' });
      const pooled = status().currentPhotoByMonitor['DISPLAY-1']!;
      backend.handle('photo_rotate_next', { monitorId: 'DISPLAY-1' }); // pooled now
      const cachedBefore = status().cachedBytes;
      const emitsBefore = queueEvents().length;
      backend.handle('photo_blacklist_and_skip', { photoId: pooled.id });
      expect(status().cachedBytes).toBe(cachedBefore - pooled.bytes);
      expect(status().blacklistCount).toBe(1);
      // Exactly one emit (no rotation on this path) carrying post bytes.
      expect(queueEvents().length).toBe(emitsBefore + 1);
      expect(queueEvents().at(-1)!.cachedBytes).toBe(cachedBefore - pooled.bytes);
      backend.handle('photo_blacklist_and_skip', { photoId: pooled.id });
      expect(status().cachedBytes).toBe(cachedBefore - pooled.bytes);
      expect(status().blacklistCount).toBe(1);
      expect(queueEvents().length).toBe(emitsBefore + 2);
      expect(queueEvents().at(-1)!.cachedBytes).toBe(cachedBefore - pooled.bytes);
    }
    // Queued-but-never-shown (non-pool): same exact-once + emit contract.
    {
      const { backend, status, queueEvents } = make();
      const queuedPhoto = status().unusedQueue[0];
      const cachedBefore = status().cachedBytes;
      backend.handle('photo_blacklist_and_skip', { photoId: queuedPhoto.id });
      expect(status().cachedBytes).toBe(cachedBefore - queuedPhoto.bytes);
      expect(status().blacklistCount).toBe(1);
      expect(queueEvents().length).toBe(1);
      expect(queueEvents()[0].cachedBytes).toBe(cachedBefore - queuedPhoto.bytes);
      backend.handle('photo_blacklist_and_skip', { photoId: queuedPhoto.id });
      expect(status().cachedBytes).toBe(cachedBefore - queuedPhoto.bytes);
      expect(status().blacklistCount).toBe(1);
      expect(queueEvents().length).toBe(2);
    }
    // On-screen: bytes leave exactly once even though the skip rotation
    // replaces the photo; the repeat call (photo now in no pool) must not
    // decrement again and must still emit.
    {
      const { backend, status, queueEvents } = make();
      const onScreen = status().currentPhotoByMonitor['DISPLAY-1']!;
      const cachedBefore = status().cachedBytes;
      backend.handle('photo_blacklist_and_skip', { photoId: onScreen.id });
      expect(status().currentPhotoByMonitor['DISPLAY-1']!.id).not.toBe(onScreen.id);
      expect(status().cachedBytes).toBe(cachedBefore - onScreen.bytes);
      expect(status().blacklistCount).toBe(1);
      expect(queueEvents().length).toBeGreaterThanOrEqual(1);
      expect(queueEvents().at(-1)!.cachedBytes).toBe(cachedBefore - onScreen.bytes);
      const emitsAfterFirst = queueEvents().length;
      backend.handle('photo_blacklist_and_skip', { photoId: onScreen.id });
      expect(status().cachedBytes).toBe(cachedBefore - onScreen.bytes);
      expect(status().blacklistCount).toBe(1);
      expect(queueEvents().length).toBeGreaterThan(emitsAfterFirst);
      expect(queueEvents().at(-1)!.cachedBytes).toBe(cachedBefore - onScreen.bytes);
    }
  });

  it('photo_set_cache_limit at the EXACT budget evicts only up to zero remaining, and at/above the evictable total evicts nothing (but still emits)', () => {
    const MBYTES = 1024 * 1024;
    // Same setup discipline as the multi-candidate test above: refill, switch
    // to the ALL filter so every queued photo counts, rotate four times so
    // three candidates pool (oldest-shown first) behind the favorite.
    const setup = () => {
      const events: Array<[string, unknown]> = [];
      const queued: Array<() => void> = [];
      const backend = createMockBackend(
        (e, p) => events.push([e, p]),
        (fn) => { queued.push(fn); },
      );
      const status = () => backend.handle('photo_get_status') as {
        cachedBytes: number; favoritePhotos: Array<{ id: string; bytes: number }>;
        unusedQueue: Array<{ id: string; bytes: number }>; currentPhotoByMonitor: Record<string, { id: string; bytes: number } | null>;
      };
      const bytesById = new Map<string, number>();
      const rememberAll = () => {
        status().unusedQueue.forEach((p) => bytesById.set(p.id, p.bytes));
        status().favoritePhotos.forEach((p) => bytesById.set(p.id, p.bytes));
        Object.values(status().currentPhotoByMonitor).filter(Boolean).forEach((p) => bytesById.set((p as { id: string }).id, (p as { bytes: number }).bytes));
      };
      rememberAll();
      backend.handle('photo_trigger_refill');
      for (const step of queued.splice(0)) step();
      rememberAll();
      backend.handle('photo_set_filter', { mode: 'all', featuredOnly: false });
      rememberAll();
      const shown: string[] = [];
      for (let i = 0; i < 4; i += 1) {
        backend.handle('photo_rotate_next', { monitorId: 'DISPLAY-1' });
        shown.push(status().currentPhotoByMonitor['DISPLAY-1']!.id);
        rememberAll();
      }
      bytesById.set('demo-photo-0002', 15518925);
      const candidates = ['demo-photo-0002', ...shown.slice(0, 3)];
      const favoriteId = status().favoritePhotos[0].id;
      const evictableIds = new Set<string>([
        ...status().unusedQueue.map((p) => p.id),
        ...candidates,
        ...Object.values(status().currentPhotoByMonitor).filter(Boolean).map((p) => (p as { id: string }).id),
      ]);
      evictableIds.add('demo-photo-0002');
      evictableIds.delete(favoriteId);
      const evictableBytes = [...evictableIds].reduce((sum, id) => sum + bytesById.get(id)!, 0);
      return { backend, events, status, bytesById, candidates, evictableBytes, cachedBefore: status().cachedBytes };
    };
    // EXACT budget: the excess over the limit equals theFIRST candidate's
    // bytes precisely, so freeing it brings the remaining bytes-to-free to
    // exactly ZERO — eviction must stop there (an off-by-one `<=` loop would
    // also evict the next candidate). The limit must stay within the
    // mock's 100MB..10GB clamp range for the arithmetic to be exact.
    {
      const { backend, events, status, bytesById, candidates, evictableBytes, cachedBefore } = setup();
      const [first, second] = candidates;
      const exactLimit = evictableBytes - bytesById.get(first)!;
      expect(exactLimit).toBeGreaterThanOrEqual(100 * MBYTES);
      events.length = 0;
      backend.handle('photo_set_cache_limit', { maxBytes: exactLimit });
      // Capture the limit-change emit NOW: the favorite probes below emit too.
      const emitted = events.filter(([e]) => e === 'photo-queue://updated').map(([, p]) => p as { cachedBytes: number });
      expect(emitted).toHaveLength(1);
      expect(emitted[0].cachedBytes).toBe(cachedBefore - bytesById.get(first)!);
      expect(() => backend.handle('photo_set_favorite', { photoId: first, favorite: true })).toThrow(/not downloaded/);
      // Stopped at exactly zero remaining: the next candidate survives.
      expect(backend.handle('photo_set_favorite', { photoId: second, favorite: true })).toBeNull();
      expect(status().cachedBytes).toBe(cachedBefore - bytesById.get(first)!);
    }
    // AT and ABOVE the evictable total: no eviction at all (every candidate
    // survives favoritable, cachedBytes unchanged) — but the status emit
    // still fires exactly once (the backend emits unconditionally).
    for (const extra of [0, 50 * MBYTES]) {
      const { backend, events, status, candidates, evictableBytes, cachedBefore } = setup();
      const limit = evictableBytes + extra;
      expect(limit).toBeGreaterThanOrEqual(100 * MBYTES);
      events.length = 0;
      backend.handle('photo_set_cache_limit', { maxBytes: limit });
      // Capture the limit-change emit NOW: the favorite probes below emit too.
      const emitted = events.filter(([e]) => e === 'photo-queue://updated').map(([, p]) => p as { cachedBytes: number });
      expect(emitted, String(extra)).toHaveLength(1);
      expect(emitted[0].cachedBytes, String(extra)).toBe(cachedBefore);
      expect(status().cachedBytes, String(extra)).toBe(cachedBefore);
      for (const id of candidates) {
        expect(backend.handle('photo_set_favorite', { photoId: id, favorite: true }), `${extra}:${id}`).toBeNull();
      }
    }
  });

  it('simulates download progress and adds the item to the library', async () => {
    const progress: Array<{ progressPercent: number; state: string }> = [];
    const backend = createMockBackend(
      (e, p) => e === 'steam-download://progress' && progress.push(p as never),
      (fn) => fn()
    );
    const id = await backend.handle('steam_download_workshop_item', { urlOrId: '3000000001', source: 'ggnetwork' });
    expect(id).toBe('workshop:3000000001');
    expect(progress.at(-1)).toMatchObject({ progressPercent: 100, state: 'completed' });
    expect(backend.state().wallpapers.some((w) => w.workshopId === '3000000001')).toBe(true);
  });

  it('emits a QR matrix and a 2FA prompt for the Steam sign-in flows', () => {
    const events: Array<[string, unknown]> = [];
    const backend = createMockBackend((e, p) => events.push([e, p]), (fn) => fn());
    backend.handle('steam_login_qr');
    backend.handle('steam_login_credentials', { username: 'a', password: 'b' });
    const qr = events.find(([e]) => e === 'steam-auth://qr-matrix')![1] as { matrix: boolean[][] };
    expect(qr.matrix.length).toBe(29);
    expect(events.some(([e]) => e === 'steam-auth://need-2fa')).toBe(true);
    expect(() => backend.handle('steam_submit_2fa_code', { code: '1' })).toThrow(/Invalid/);
  });

  it('tracks application trust per wallpaper id', () => {
    const backend = createMockBackend();
    // The Application wallpaper (Desktop Aquarium EXE): Rust only fingerprints
    // and trusts application wallpapers, so the happy path must use this id,
    // not a scene wallpaper.
    const id = 'workshop:1100550912';
    expect(backend.handle('application_is_trusted', { wallpaperId: id })).toBe(false);
    // Fingerprint round-trip: trust binds to the fingerprint just read.
    // The Rust command returns the FULL fingerprint (canonical exe path +
    // companions segment + exe sha256), never the bare exe hex alone.
    const fingerprint = backend.handle('application_fingerprint', { wallpaperId: id }) as string;
    expect(fingerprint).toMatch(/^\/mock\/TruongPaper\/workshop\/1100550912\/aquarium\.exe\|lib:\|sha256:[0-9a-f]{64}$/);
    expect(backend.handle('application_set_trusted', { wallpaperId: id, expectedFingerprint: fingerprint })).toBeNull();
    expect(backend.handle('application_is_trusted', { wallpaperId: id })).toBe(true);
    expect(backend.handle('application_is_trusted', { wallpaperId: 'workshop:other' })).toBe(false);
    expect(() => backend.handle('application_is_trusted', { wallpaperId: '' })).toThrow(/Invalid wallpaper id/);
    expect(() => backend.handle('application_set_trusted', {})).toThrow(/Invalid wallpaper id/);
  });

  it('refuses application trust for a wrong or blank fingerprint, and records nothing', () => {
    const backend = createMockBackend();
    const id = 'workshop:1100550912';
    expect(() => backend.handle('application_set_trusted', { wallpaperId: id, expectedFingerprint: '0'.repeat(64) }))
      .toThrow(/changed since it was reviewed/);
    expect(backend.handle('application_is_trusted', { wallpaperId: id })).toBe(false);
    for (const expectedFingerprint of ['', '   ']) {
      expect(() => backend.handle('application_set_trusted', { wallpaperId: id, expectedFingerprint }))
        .toThrow(/Missing expected executable fingerprint/);
    }
    // No fingerprint at all fails closed too, exactly like a blank one (the
    // Rust command's expected_fingerprint argument is required).
    expect(() => backend.handle('application_set_trusted', { wallpaperId: id }))
      .toThrow(/Missing expected executable fingerprint/);
    expect(backend.handle('application_is_trusted', { wallpaperId: id })).toBe(false);
    // A PADDED valid fingerprint is trimmed by Rust (`expected_fingerprint.trim()`)
    // and accepted — padding must not turn a reviewed fingerprint into a mismatch.
    const hex = backend.handle('application_fingerprint', { wallpaperId: id }) as string;
    for (const expectedFingerprint of [`  ${hex}  `, `\t${hex}\n`]) {
      const fresh = createMockBackend();
      expect(fresh.handle('application_set_trusted', { wallpaperId: id, expectedFingerprint })).toBeNull();
      expect(fresh.handle('application_is_trusted', { wallpaperId: id })).toBe(true);
    }
    // Rust-trim parity (char::is_whitespace): U+0085 NEL IS Rust whitespace,
    // so a NEL-padded fingerprint trims and is accepted like the spaces above…
    const nelPadded = createMockBackend();
    expect(nelPadded.handle('application_set_trusted', { wallpaperId: id, expectedFingerprint: `\u0085${hex}\u0085` })).toBeNull();
    expect(nelPadded.handle('application_is_trusted', { wallpaperId: id })).toBe(true);
    // …but U+FEFF is NOT Rust whitespace (JS trim removes it; Rust does not):
    // a FEFF-padded fingerprint is NOT the reviewed one — it must reject as
    // changed-since-reviewed and record no trust, on either side.
    for (const expectedFingerprint of [`\ufeff${hex}`, `${hex}\ufeff`, `\ufeff${hex}\ufeff`]) {
      const feffPadded = createMockBackend();
      expect(() => feffPadded.handle('application_set_trusted', { wallpaperId: id, expectedFingerprint }))
        .toThrow(/changed since it was reviewed/);
      expect(feffPadded.handle('application_is_trusted', { wallpaperId: id })).toBe(false);
    }
    // Blank/missing wallpaperId fails closed on every trust command, BEFORE
    // any fingerprint comparison or trust recording (Rust `trim().is_empty()`).
    for (const args of [{}, { expectedFingerprint: hex }]) {
      expect(() => backend.handle('application_set_trusted', args)).toThrow(/Invalid wallpaper id/);
    }
    for (const wallpaperId of ['', '   ']) {
      expect(() => backend.handle('application_set_trusted', { wallpaperId, expectedFingerprint: hex }))
        .toThrow(/Invalid wallpaper id/);
      expect(() => backend.handle('application_fingerprint', { wallpaperId })).toThrow(/Invalid wallpaper id/);
      expect(() => backend.handle('application_is_trusted', { wallpaperId })).toThrow(/Invalid wallpaper id/);
    }
    // A MISSING wallpaperId on application_fingerprint must fail closed too
    // (Rust's required String argument cannot deserialize as absent).
    expect(() => backend.handle('application_fingerprint', {})).toThrow();
    expect(backend.handle('application_is_trusted', { wallpaperId: id })).toBe(false);
    // Rust-trim outcomes for WHITESPACE-ONLY ids (the blank check is Rust
    // `trim()`, Unicode White_Space — not JS trim):
    //  - U+0085 NEL IS Rust whitespace, so a NEL-only id trims to empty and
    //    is rejected as invalid on all three commands (JS trim keeps NEL,
    //    so a JS-trim mirror would wrongly proceed to lookup/false).
    for (const wallpaperId of ['\u0085', '\u0085\u0085 ', ' \u0085']) {
      expect(() => backend.handle('application_set_trusted', { wallpaperId, expectedFingerprint: hex }), JSON.stringify(wallpaperId))
        .toThrow(/Invalid wallpaper id/);
      expect(() => backend.handle('application_fingerprint', { wallpaperId }), JSON.stringify(wallpaperId)).toThrow(/Invalid wallpaper id/);
      expect(() => backend.handle('application_is_trusted', { wallpaperId }), JSON.stringify(wallpaperId)).toThrow(/Invalid wallpaper id/);
    }
    //  - U+FEFF is NOT Rust whitespace (JS trim removes it; Rust does not):
    //    a FEFF-only id is a NON-blank (unknown) id — is_trusted answers
    //    false, and fingerprint/set_trusted reach the library lookup and
    //    fail THERE, never with the blank-id error.
    for (const wallpaperId of ['\ufeff', '\ufeff\ufeff']) {
      expect(backend.handle('application_is_trusted', { wallpaperId }), JSON.stringify(wallpaperId)).toBe(false);
      expect(() => backend.handle('application_fingerprint', { wallpaperId }), JSON.stringify(wallpaperId))
        .toThrow(/is not in the library/);
      expect(() => backend.handle('application_set_trusted', { wallpaperId, expectedFingerprint: hex }), JSON.stringify(wallpaperId))
        .toThrow(/is not in the library/);
    }
  });

  it('non-string wallpaperId / expectedFingerprint reject application_* instead of String()-coercing into trust', () => {
    // Serde parity: wallpaper_id/expected_fingerprint are required Rust
    // Strings. A one-element array, a number, or an object whose toString()
    // yields the real id/fingerprint must NOT be coerced into a lookup or
    // a trust grant — every command rejects and records nothing.
    const backend = createMockBackend();
    const id = 'workshop:1100550912';
    const hex = backend.handle('application_fingerprint', { wallpaperId: id }) as string;
    const coercibleIds = [[id], { toString: () => id }, 1100550912, true] as never[];
    for (const badId of coercibleIds) {
      expect(() => backend.handle('application_is_trusted', { wallpaperId: badId }), String(badId)).toThrow(/Invalid wallpaper id/);
      expect(() => backend.handle('application_fingerprint', { wallpaperId: badId }), String(badId)).toThrow(/Invalid wallpaper id/);
      expect(() => backend.handle('application_set_trusted', { wallpaperId: badId, expectedFingerprint: hex }), String(badId)).toThrow(/Invalid wallpaper id/);
      // No trust was recorded under the real id by any coerced attempt.
      expect(backend.handle('application_is_trusted', { wallpaperId: id })).toBe(false);
    }
    const coercibleFingerprints = [[hex], { toString: () => hex }, 42, true] as never[];
    for (const badFingerprint of coercibleFingerprints) {
      expect(() => backend.handle('application_set_trusted', { wallpaperId: id, expectedFingerprint: badFingerprint }), String(badFingerprint))
        .toThrow(/Missing expected executable fingerprint/);
      expect(backend.handle('application_is_trusted', { wallpaperId: id })).toBe(false);
    }
  });

  it('errors application_fingerprint for scene and unknown wallpapers, like Rust', () => {
    // Rust application_fingerprint -> application_exe_for_db: a wallpaper that
    // is not in the library, or whose type is not "application", is an error
    // (never a fingerprint); the mock mirrors that library/type gate.
    const backend = createMockBackend();
    expect(() => backend.handle('application_fingerprint', { wallpaperId: 'workshop:2841928371' }))
      .toThrow(/not an Application wallpaper/);
    expect(() => backend.handle('application_fingerprint', { wallpaperId: 'workshop:9999999999' }))
      .toThrow(/is not in the library/);
    // set_trusted reaches the same exe lookup (after the blank check): a
    // scene wallpaper cannot be trusted with any non-blank fingerprint.
    expect(() => backend.handle('application_set_trusted', { wallpaperId: 'workshop:2841928371', expectedFingerprint: '0'.repeat(64) }))
      .toThrow(/not an Application wallpaper/);
    expect(() => backend.handle('application_set_trusted', { wallpaperId: 'workshop:9999999999', expectedFingerprint: '0'.repeat(64) }))
      .toThrow(/is not in the library/);
  });

  it('padded VALID application ids TRIM-RESOLVE to the stored row (round-44): fingerprint + set_trusted succeed under padded spellings', () => {
    // CORRECTED (round-44): Rust `db::get_wallpaper` now trim-resolves
    // (`resolve_stored_wallpaper_id`: exact-trimmed probe, then the
    // first stored row whose trimmed id matches), and
    // `application_fingerprint_for_db` reaches the row through it — a
    // padded valid id fingerprints IDENTICALLY to the bare id, and
    // set_trusted accepts it. (The pre-round-44 RAW-lookup premise of
    // this leg is superseded; the blank-check still rejects
    // whitespace-only ids, pinned elsewhere.) Same-spelling trust
    // cells only here: the cross-spelling trust-key cells (bare read
    // after a padded write and vice versa) are pinned in the
    // round-48 #91 leg at the end of this file — the mock now keys
    // trust VERBATIM by caller spelling, mirroring the backend's
    // `application_trust_key`, so cross-spelling reads miss.
    const backend = createMockBackend();
    const id = 'workshop:1100550912';
    const hex = backend.handle('application_fingerprint', { wallpaperId: id }) as string;
    for (const padded of [`  ${id}  `, `\t${id}`, `${id}\n`, ` ${id}`]) {
      expect(backend.handle('application_fingerprint', { wallpaperId: padded }), JSON.stringify(padded)).toBe(hex);
      expect(backend.handle('application_is_trusted', { wallpaperId: padded }), JSON.stringify(padded)).toBe(false);
    }
    // A padded set_trusted lands (fingerprint verified against the
    // resolved row) and the SAME padded spelling then reads trusted.
    const padded = `  ${id}  `;
    expect(backend.handle('application_set_trusted', { wallpaperId: padded, expectedFingerprint: hex })).toBeNull();
    expect(backend.handle('application_is_trusted', { wallpaperId: padded })).toBe(true);
    // Bare-id path still works on a fresh backend: set bare, read bare.
    const fresh = createMockBackend();
    const freshHex = fresh.handle('application_fingerprint', { wallpaperId: id }) as string;
    expect(freshHex).toBe(hex);
    expect(fresh.handle('application_set_trusted', { wallpaperId: id, expectedFingerprint: freshHex })).toBeNull();
    expect(fresh.handle('application_is_trusted', { wallpaperId: id })).toBe(true);
    expect(fresh.handle('application_fingerprint', { wallpaperId: ` ${id}` })).toBe(hex);
  });

  it('only the FULL "<exe>|lib:|sha256:<hex>" fingerprint trusts (Rust): bare hex and lib-less forms reject', () => {
    // Rust application_fingerprint returns the full fingerprint
    // (`<exe path>|lib:<companions>|sha256:<hex>`) and
    // application_set_trusted accepts ONLY that exact current form: an
    // exe-hex-only expectation is refused, because consent must cover
    // the whole trusted code set (path + companions), not just the exe.
    const backend = createMockBackend();
    const id = 'workshop:1100550912';
    const fingerprint = backend.handle('application_fingerprint', { wallpaperId: id }) as string;
    expect(fingerprint).toMatch(/^\/mock\/TruongPaper\/workshop\/1100550912\/aquarium\.exe\|lib:\|sha256:[0-9a-f]{64}$/);
    const hex = fingerprint.split('|sha256:')[1];
    expect(hex).toMatch(/^[0-9a-f]{64}$/);
    // The exact full form round-trips.
    expect(backend.handle('application_set_trusted', { wallpaperId: id, expectedFingerprint: fingerprint })).toBeNull();
    expect(backend.handle('application_is_trusted', { wallpaperId: id })).toBe(true);
    // Bare exe hex: refused as changed-since-reviewed, nothing recorded.
    const bareHex = createMockBackend();
    expect(() => bareHex.handle('application_set_trusted', { wallpaperId: id, expectedFingerprint: hex }))
      .toThrow(/changed since it was reviewed/);
    expect(bareHex.handle('application_is_trusted', { wallpaperId: id })).toBe(false);
    // Path + sha256 but NO lib: segment: equally refused — the companions
    // segment is part of the reviewed fingerprint.
    const libLess = createMockBackend();
    const libLessForm = `/mock/TruongPaper/workshop/1100550912/aquarium.exe|sha256:${hex}`;
    expect(() => libLess.handle('application_set_trusted', { wallpaperId: id, expectedFingerprint: libLessForm }))
      .toThrow(/changed since it was reviewed/);
    expect(libLess.handle('application_is_trusted', { wallpaperId: id })).toBe(false);
    // FORGED lib: segment (correct path + correct hex, but a fabricated
    // companion-library list): equally refused — smuggling an extra DLL
    // into the reviewed set is a changed-since-reviewed rejection, and
    // nothing is recorded trusted.
    const forgedLib = createMockBackend();
    const forgedLibForm = `/mock/TruongPaper/workshop/1100550912/aquarium.exe|lib:evil-helper.dll|sha256:${hex}`;
    expect(() => forgedLib.handle('application_set_trusted', { wallpaperId: id, expectedFingerprint: forgedLibForm }))
      .toThrow(/changed since it was reviewed/);
    expect(forgedLib.handle('application_is_trusted', { wallpaperId: id })).toBe(false);
    // Wrong-path full form (correct hex, different exe path): refused —
    // the hex alone inside a fabricated path must not pass.
    const wrongPath = createMockBackend();
    const wrongPathForm = `/mock/TruongPaper/workshop/1100550912/evil.exe|lib:|sha256:${hex}`;
    expect(() => wrongPath.handle('application_set_trusted', { wallpaperId: id, expectedFingerprint: wrongPathForm }))
      .toThrow(/changed since it was reviewed/);
    expect(wrongPath.handle('application_is_trusted', { wallpaperId: id })).toBe(false);
    // Right path, wrong hex: equally rejected, nothing recorded.
    const wrongHexForm = `/mock/TruongPaper/workshop/1100550912/aquarium.exe|lib:|sha256:${'0'.repeat(64)}`;
    expect(() => wrongPath.handle('application_set_trusted', { wallpaperId: id, expectedFingerprint: wrongHexForm }))
      .toThrow(/changed since it was reviewed/);
    expect(wrongPath.handle('application_is_trusted', { wallpaperId: id })).toBe(false);
  });

  it('validates album slugs like the backend', () => {
    const backend = createMockBackend();
    expect(() => backend.handle('photo_add_album', { urlOrSlug: 'not a slug!' })).toThrow();
    const album = backend.handle('photo_add_album', { urlOrSlug: 'cape-horn-11-7' }) as { displayName: string };
    expect(album.displayName).toBe('Cape Horn 11/7');
  });

  it('photo_add_album RE-ADD returns the STORED row: original addedAt survives (never the fresh timestamp), no duplicate', () => {
    const backend = createMockBackend();
    let now = 1_700_000_000_000;
    const dateSpy = vi.spyOn(Date, 'now').mockImplementation(() => now);
    try {
      const first = backend.handle('photo_add_album', { urlOrSlug: 'cape-horn-11-7' }) as { albumSlug: string; addedAt: number };
      expect(first.addedAt).toBe(1_700_000_000_000);
      // Re-add much later (a different display name must not matter either):
      // the backend upsert never touches added_at and RETURNS the stored
      // row, so the caller sees the original time despite `created`
      // carrying the fresh clock value internally (mockTauri.ts:1381-1394).
      now = 1_800_000_000_000;
      const again = backend.handle('photo_add_album', { urlOrSlug: 'cape-horn-11-7', displayName: 'Cape Horn 11/7' }) as { albumSlug: string; addedAt: number };
      expect(again.addedAt).toBe(first.addedAt);
      expect(again.addedAt).not.toBe(1_800_000_000_000);
      const listed = backend.handle('photo_list_albums') as Array<{ albumSlug: string; addedAt: number }>;
      const rows = listed.filter((a) => a.albumSlug === 'cape-horn-11-7');
      expect(rows).toHaveLength(1);
      expect(rows[0].addedAt).toBe(first.addedAt);
    } finally {
      dateSpy.mockRestore();
    }
  });

  it('accepts URL, query, hash, padded and multi-slash photo_add_album forms (Rust parse_album_slug)', () => {
    // Each form alone resolves to the same known album cape-horn-11-7.
    for (const urlOrSlug of [
      'https://iantruongphotography.com/album/cape-horn-11-7',
      'https://iantruongphotography.com/album/cape-horn-11-7?featured=true',
      'https://iantruongphotography.com/album/cape-horn-11-7#featured',
      'https://iantruongphotography.com/album/cape-horn-11-7?featured=true#top',
      'cape-horn-11-7?x=1',
      'cape-horn-11-7#top',
      // Padded (spaces) around bare and URL forms.
      '  cape-horn-11-7  ',
      '  https://iantruongphotography.com/album/cape-horn-11-7  ',
      // Multi-slash trailing.
      'cape-horn-11-7///',
      'https://iantruongphotography.com/album/cape-horn-11-7//',
      // Uppercase URL/host/slug normalizes to the lowercase canonical slug.
      'HTTPS://IANTRUONGPHOTOGRAPHY.COM/album/Cape-Horn-11-7',
    ]) {
      const backend = createMockBackend();
      const album = backend.handle('photo_add_album', { urlOrSlug }) as { albumSlug: string; displayName: string };
      expect(album.albumSlug, urlOrSlug).toBe('cape-horn-11-7');
      expect(album.displayName, urlOrSlug).toBe('Cape Horn 11/7');
    }
    // Whitespace-only and empty forms reject rather than saving a slug-less album.
    for (const urlOrSlug of ['', '   ', 'https://iantruongphotography.com/album/']) {
      const backend = createMockBackend();
      expect(() => backend.handle('photo_add_album', { urlOrSlug }), JSON.stringify(urlOrSlug)).toThrow();
    }
  });

  it('validates preset names like Rust db::save_preset (blank/whitespace/>128 rejected, trimmed)', () => {
    const backend = createMockBackend(() => {}, () => {});
    const scene = 'workshop:2841928371';
    const presetCount = () => Object.values(backend.handle('wallpaper_list_presets') as Record<string, unknown[]>)
      .flat().length;
    const before = presetCount();
    for (const presetName of ['', '   ', '\t\n ', 'x'.repeat(129), 'y'.repeat(200)]) {
      expect(() => backend.handle('wallpaper_save_preset', { wallpaperId: scene, presetName }), JSON.stringify(presetName.slice(0, 20)))
        .toThrow(/Preset name must be 1-128 characters/);
      expect(presetCount()).toBe(before);
    }
    // Missing presetName is a missing required argument, not a default name.
    expect(() => backend.handle('wallpaper_save_preset', { wallpaperId: scene })).toThrow(/Preset name/);
    expect(presetCount()).toBe(before);
    // Exactly 128 chars is accepted; surrounding whitespace is trimmed (Rust trim).
    const exact = backend.handle('wallpaper_save_preset', { wallpaperId: scene, presetName: 'z'.repeat(128) }) as { name: string };
    expect([...exact.name].length).toBe(128);
    const padded = backend.handle('wallpaper_save_preset', { wallpaperId: scene, presetName: '  Night  ' }) as { name: string };
    expect(padded.name).toBe('Night');
    // Rust trim semantics (char::is_whitespace / Pattern_White_Space): U+0085
    // NEL IS trimmed, U+FEFF is NOT (the reverse of JS trim on FEFF).
    const nelPadded = backend.handle('wallpaper_save_preset', { wallpaperId: scene, presetName: '\u0085Night\u0085' }) as { name: string };
    expect(nelPadded.name).toBe('Night');
    const feffPadded = backend.handle('wallpaper_save_preset', { wallpaperId: scene, presetName: '\ufeffNight' }) as { name: string };
    expect(feffPadded.name).toBe('\ufeffNight');
    // A FEFF-only name is one Rust character (not blank): accepted verbatim,
    // where a JS-trim mirror would wrongly reject it as empty.
    const feffOnly = backend.handle('wallpaper_save_preset', { wallpaperId: scene, presetName: '\ufeff' }) as { name: string };
    expect(feffOnly.name).toBe('\ufeff');
    // The 1-128 limit counts Unicode scalar values (Rust chars().count()),
    // not UTF-16 code units: an astral character is ONE.
    const astral128 = backend.handle('wallpaper_save_preset', { wallpaperId: scene, presetName: '😀'.repeat(128) }) as { name: string };
    expect([...astral128.name].length).toBe(128);
    expect(astral128.name.length).toBe(256); // UTF-16 units — a .length mirror would wrongly reject this
    const astralPadded = backend.handle('wallpaper_save_preset', { wallpaperId: scene, presetName: `  ${'😀'.repeat(128)}  ` }) as { name: string };
    expect([...astralPadded.name].length).toBe(128);
    const countBeforeAstral129 = presetCount();
    expect(() => backend.handle('wallpaper_save_preset', { wallpaperId: scene, presetName: '😀'.repeat(129) }))
      .toThrow(/Preset name must be 1-128 characters/);
    expect(presetCount()).toBe(countBeforeAstral129);
  });

  // ---- Round-24 #92 mock legs: span routing (Rust monitor.rs semantics) ----
  it('span: monitors_list reports the DRAWN source entry (source+wallpaper+volume) for a secondary; a spanned apply installs on the source entry; set_volume persists BOTH entries', () => {
    const backend = createMockBackend(() => {}, () => {});
    const monitors = () => backend.handle('monitors_list') as Array<Record<string, unknown>>;
    const monitor = (id: string) => monitors().find((m) => m.monitorId === id)!;
    const status = () => backend.handle('photo_get_status') as { currentPhotoByMonitor: Record<string, { id: string } | null> };
    const photoId = (id: string) => status().currentPhotoByMonitor[id]?.id ?? null;
    const setSpan = (mode: string) => backend.handle('settings_update', { settings: { multiMonitorMode: mode } });
    const scene = 'workshop:2841928371';
    // Pre-span setup (independent): DISPLAY-1 (the future span SOURCE)
    // shows a Scene at volume 0.4; DISPLAY-2 shows Photos at volume 0.6.
    backend.handle('monitor_apply_wallpaper', { monitorId: 'DISPLAY-1', source: { kind: 'workshop', wallpaperId: scene } });
    backend.handle('monitor_set_volume', { monitorId: 'DISPLAY-1', volume: 0.4 });
    backend.handle('monitor_apply_wallpaper', { monitorId: 'DISPLAY-2', source: { kind: 'photo_api' } });
    expect(monitor('DISPLAY-2').activeSource).toEqual({ kind: 'photo_api' });
    expect(monitor('DISPLAY-2').volume).toBe(0.6);
    // Span read routing (Rust monitors_list + reported drawn source): the
    // secondary reports the SOURCE entry's activeSource/activeWallpaperId
    // AND volume — DISPLAY-2's own persisted photo source is NOT what it
    // draws while spanned.
    setSpan('span');
    expect(monitor('DISPLAY-2').activeSource).toEqual({ kind: 'workshop', wallpaperId: scene });
    expect(monitor('DISPLAY-2').activeWallpaperId).toBe(scene);
    expect(monitor('DISPLAY-2').volume).toBe(Math.fround(0.4));
    expect(monitor('DISPLAY-1').activeSource).toEqual({ kind: 'workshop', wallpaperId: scene });
    // A volume write on the source is what the secondary then reports.
    backend.handle('monitor_set_volume', { monitorId: 'DISPLAY-1', volume: 0.7 });
    expect(monitor('DISPLAY-2').volume).toBe(Math.fround(0.7));
    // Un-span: DISPLAY-2's OWN persisted source/volume resurface untouched.
    setSpan('independent');
    expect(monitor('DISPLAY-2').activeSource).toEqual({ kind: 'photo_api' });
    expect(monitor('DISPLAY-2').activeWallpaperId).toBeNull();
    expect(monitor('DISPLAY-2').volume).toBe(0.6);
    expect(monitor('DISPLAY-1').volume).toBe(Math.fround(0.7));
    // Set-volume on a spanned secondary persists BOTH entries (Rust), so
    // after un-spanning both agree at the new value.
    setSpan('span');
    backend.handle('monitor_set_volume', { monitorId: 'DISPLAY-2', volume: 0.25 });
    setSpan('independent');
    expect(monitor('DISPLAY-1').volume).toBe(0.25);
    expect(monitor('DISPLAY-2').volume).toBe(0.25);
    // Apply routing: a spanned photo_api apply for the secondary INSTALLS
    // on the source entry — DISPLAY-1's own source flips workshop->photo
    // (an unrouted apply would leave it on the Scene) — while the photo
    // ASSIGNMENT stays under the requested carrier (DISPLAY-2, Rust
    // `assign_photo_to_monitor(&monitor_id, …)`): the carrier already
    // shows a matching portrait photo, so the spanned re-apply reuses it
    // (no redraw), and DISPLAY-1's carrier assignment (null, retired by
    // its Scene) stays untouched.
    backend.handle('monitor_apply_wallpaper', { monitorId: 'DISPLAY-1', source: { kind: 'workshop', wallpaperId: scene } });
    setSpan('span');
    const carrierBefore = photoId('DISPLAY-2');
    expect(carrierBefore).not.toBeNull();
    backend.handle('monitor_apply_wallpaper', { monitorId: 'DISPLAY-2', source: { kind: 'photo_api' } });
    expect(monitor('DISPLAY-1').activeSource).toEqual({ kind: 'photo_api' });
    expect(photoId('DISPLAY-2')).toBe(carrierBefore);
    expect(photoId('DISPLAY-1')).toBeNull();
  });

  it('span: photo_apply_favorite for a secondary installs on the span source entry but ASSIGNS under the requested carrier', () => {
    const backend = createMockBackend(() => {}, () => {});
    const status = () => backend.handle('photo_get_status') as { currentPhotoByMonitor: Record<string, { id: string } | null>; favoritePhotos: Array<{ id: string }> };
    const photoId = (id: string) => status().currentPhotoByMonitor[id]?.id ?? null;
    const monitors = () => backend.handle('monitors_list') as Array<Record<string, unknown>>;
    const monitor = (id: string) => monitors().find((m) => m.monitorId === id)!;
    const favId = status().favoritePhotos[0].id;
    const scene = 'workshop:2841928371';
    // Displace the favorite from DISPLAY-1, then put DISPLAY-1 (the future
    // span source) on a Scene so the favorite's INSTALL on the source
    // entry is observable as its source flipping workshop->photo_api.
    backend.handle('photo_rotate_next', { monitorId: 'DISPLAY-1' });
    backend.handle('monitor_apply_wallpaper', { monitorId: 'DISPLAY-1', source: { kind: 'workshop', wallpaperId: scene } });
    expect(photoId('DISPLAY-1')).toBeNull();
    expect(monitor('DISPLAY-1').activeSource).toEqual({ kind: 'workshop', wallpaperId: scene });
    backend.handle('settings_update', { settings: { multiMonitorMode: 'span' } });
    backend.handle('photo_apply_favorite', { monitorId: 'DISPLAY-2', photoId: favId });
    // Install routed: the SOURCE entry's runtime/source became the favorite's.
    expect(monitor('DISPLAY-1').activeSource).toEqual({ kind: 'photo_api' });
    expect(monitor('DISPLAY-2').activeSource).toEqual({ kind: 'photo_api' });
    // Assignment carrier (Rust `assign_photo_to_monitor(&monitor_id, …)`
    // with the REQUESTED id): status records the favorite under
    // DISPLAY-2, and DISPLAY-1's carrier assignment stays untouched.
    expect(photoId('DISPLAY-2')).toBe(favId);
    expect(photoId('DISPLAY-1')).toBeNull();
  });

  it('span: playback_next/rotate for a secondary keys on its OWN source (not the span source) and assigns under the requested carrier', () => {
    const backend = createMockBackend(() => {}, () => {});
    const status = () => backend.handle('photo_get_status') as { currentPhotoByMonitor: Record<string, { id: string } | null> };
    const photoId = (id: string) => status().currentPhotoByMonitor[id]?.id ?? null;
    const monitors = () => backend.handle('monitors_list') as Array<Record<string, unknown>>;
    const scene = 'workshop:2841928371';
    // Pre-span setup: DISPLAY-1 (the future span source) shows a single
    // Scene; DISPLAY-2 shows Photos. If playback_next keyed on the SOURCE
    // entry (the drawn runtime) it would refuse ("single wallpaper");
    // Rust `next_on_monitor` reads the REQUESTED monitor's own persisted
    // source, so it must advance.
    backend.handle('monitor_apply_wallpaper', { monitorId: 'DISPLAY-1', source: { kind: 'workshop', wallpaperId: scene } });
    backend.handle('monitor_apply_wallpaper', { monitorId: 'DISPLAY-2', source: { kind: 'photo_api' } });
    expect(photoId('DISPLAY-1')).toBeNull();
    const carrierBefore = photoId('DISPLAY-2');
    expect(carrierBefore).not.toBeNull();
    backend.handle('settings_update', { settings: { multiMonitorMode: 'span' } });
    // playback_next on the secondary advances by its OWN photo source; the
    // assignment records under the REQUESTED carrier (Rust
    // `assign_photo_to_monitor(&monitor_id, …)`), the span source's
    // carrier row stays untouched, and the secondary still REPORTS the
    // drawn (source) Scene while spanned.
    expect(backend.handle('playback_next', { monitorId: 'DISPLAY-2' })).toBeNull();
    expect(photoId('DISPLAY-2')).not.toBe(carrierBefore);
    expect(photoId('DISPLAY-2')).not.toBeNull();
    expect(photoId('DISPLAY-1')).toBeNull();
    expect(monitors().find((m) => m.monitorId === 'DISPLAY-2')!.activeSource).toEqual({ kind: 'workshop', wallpaperId: scene });
    // Explicit rotate_next on the secondary likewise keys eligibility on
    // the requested monitor and assigns under it.
    const beforeRotate = photoId('DISPLAY-2');
    const shown = backend.handle('photo_rotate_next', { monitorId: 'DISPLAY-2' }) as { id: string };
    expect(photoId('DISPLAY-2')).toBe(shown.id);
    expect(photoId('DISPLAY-2')).not.toBe(beforeRotate);
    expect(photoId('DISPLAY-1')).toBeNull();
  });

  it('span: wallpaper_set_lock_screen captures the still from the span SOURCE entry for a secondary with no still of its own', () => {
    const backend = createMockBackend(() => {}, () => {});
    // Clear DISPLAY-2's own entry (no source, no still) BEFORE spanning.
    backend.handle('monitor_apply_wallpaper', { monitorId: 'DISPLAY-2', source: { kind: 'none' } });
    backend.handle('settings_update', { settings: { multiMonitorMode: 'span' } });
    // DISPLAY-1 (source) shows a photo with a filePath still: capture
    // routes there, so the secondary's lock-screen succeeds despite its
    // own empty entry. An unrouted capture would throw "no preview image".
    expect(backend.handle('wallpaper_set_lock_screen', { monitorId: 'DISPLAY-2' })).toBeNull();
    // Negative control: clear the SOURCE too — now neither entry has a
    // still and the capture must throw again.
    backend.handle('monitor_apply_wallpaper', { monitorId: 'DISPLAY-1', source: { kind: 'none' } });
    expect(() => backend.handle('wallpaper_set_lock_screen', { monitorId: 'DISPLAY-2' })).toThrow(/no preview image/);
  });

  it('refill-commit eviction: pooled candidates evicted by a refill DOWNLOAD commit under a lowered limit (not only by the limit change itself)', () => {
    const MBYTES = 1024 * 1024;
    const queued: Array<() => void> = [];
    const backend = createMockBackend(() => {}, (fn) => { queued.push(fn); });
    const status = () => backend.handle('photo_get_status') as {
      cachedBytes: number; unusedQueue: Array<{ id: string }>; favoritePhotos: Array<{ id: string }>;
      currentPhotoByMonitor: Record<string, { id: string } | null>;
    };
    const flushRefills = () => { for (const step of queued.splice(0)) step(); };
    // Top the queue up (cached over the 100MB floor), then rotate ONCE so
    // the pool holds only the (protected) favorite.
    backend.handle('photo_trigger_refill');
    flushRefills();
    const queueBefore = status().unusedQueue.map((p) => p.id);
    backend.handle('photo_rotate_next', { monitorId: 'DISPLAY-1' });
    const firstShown = status().currentPhotoByMonitor['DISPLAY-1']!.id;
    expect(firstShown).toBe(queueBefore[0]);
    // Lower the limit: over budget, but NO eviction may happen yet — the
    // only pooled photo is the favorite, displayed/queued are protected.
    const cachedOver = status().cachedBytes;
    expect(cachedOver).toBeGreaterThan(100 * MBYTES);
    backend.handle('photo_set_cache_limit', { maxBytes: 100 * MBYTES });
    // The seeded pooled demo-photo-0002 (15518925 B) is the one candidate:
    // it alone is evicted by the limit change itself.
    expect(status().cachedBytes).toBe(cachedOver - 15518925);
    // Rotate again: the previously-shown photo becomes a pooled,
    // non-favorite candidate while the total stays over the lowered limit.
    // Rotation itself does not evict.
    backend.handle('photo_rotate_next', { monitorId: 'DISPLAY-1' });
    const secondShown = status().currentPhotoByMonitor['DISPLAY-1']!.id;
    expect(secondShown).not.toBe(firstShown);
    expect(status().cachedBytes).toBe(cachedOver - 15518925);
    const queueIdsBeforeRefill = new Set(status().unusedQueue.map((p) => p.id));
    // Capture the favorite id BEFORE the refill: asserting `toContain` with an
    // id re-read from the post-refill result would be tautological (it cannot
    // fail even if the favorite was evicted and another took its place).
    const favoriteId = status().favoritePhotos[0].id;
    // A refill DOWNLOAD commits new rows; each commit evicts the pooled
    // candidate. Proof a download committed: a brand-new queued id.
    backend.handle('photo_trigger_refill');
    flushRefills();
    const queueAfter = status().unusedQueue.map((p) => p.id);
    expect(queueAfter.some((id) => !queueIdsBeforeRefill.has(id))).toBe(true);
    // The pooled candidate is now KNOWN but not downloaded (evicted):
    // favoriting it fails, while the displayed photo and the favorite
    // survive untouched.
    expect(() => backend.handle('photo_set_favorite', { photoId: firstShown, favorite: true })).toThrow(/not downloaded/);
    expect(status().currentPhotoByMonitor['DISPLAY-1']!.id).toBe(secondShown);
    expect(status().favoritePhotos.map((p) => p.id)).toContain(favoriteId);
    expect(backend.handle('photo_set_favorite', { photoId: secondShown, favorite: true })).toBeNull();
  });

  it('preset ordering: same-millisecond saves list by created_at,preset_id BINARY order (…-10 before …-9)', () => {
    const backend = createMockBackend(() => {}, () => {});
    const scene = 'workshop:2841928371';
    const nowSpy = vi.spyOn(Date, 'now').mockReturnValue(1700000000000);
    try {
      const saved: Array<{ presetId: string; name: string }> = [];
      for (let i = 0; i <= 10; i += 1) {
        saved.push(backend.handle('wallpaper_save_preset', { wallpaperId: scene, presetName: `p${i}` }) as { presetId: string; name: string });
      }
      // All eleven share one created_at ms in this fresh backend, with ids
      // …-0 … …-10: binary id order places …-10 before …-2 (and before …-9),
      // the reverse of insertion order.
      expect(saved.map((p) => p.presetId.split('-').pop())).toEqual(['0', '1', '2', '3', '4', '5', '6', '7', '8', '9', '10']);
      const listed = (backend.handle('wallpaper_list_presets') as Record<string, Array<{ presetId: string; name: string }>>)[scene];
      expect(listed.map((p) => p.name)).toEqual(['p0', 'p1', 'p10', 'p2', 'p3', 'p4', 'p5', 'p6', 'p7', 'p8', 'p9']);
      expect(listed.map((p) => p.presetId)).toEqual([...listed.map((p) => p.presetId)].sort());
    } finally {
      nowSpy.mockRestore();
    }
  });
});

describe('round-42 mockTauri legs (slice 91)', () => {
  it('uppercase /ALBUM/ marker names the slug in photo_add_album + photo_reset_history; extra segment after it still rejects/no-ops', () => {
    for (const urlOrSlug of [
      'https://iantruongphotography.com/ALBUM/cape-horn-11-7',
      'https://iantruongphotography.com/AlBuM/Cape-Horn-11-7',
      '/ALBUM/cape-horn-11-7',
      'HTTPS://IANTRUONGPHOTOGRAPHY.COM/ALBUM/cape-horn-11-7?featured=true',
    ]) {
      const backend = createMockBackend(() => {}, () => {});
      const album = backend.handle('photo_add_album', { urlOrSlug }) as { albumSlug: string; displayName: string };
      expect(album.albumSlug, urlOrSlug).toBe('cape-horn-11-7');
      expect(album.displayName, urlOrSlug).toBe('Cape Horn 11/7');
    }
    // Marker case does not rescue an extra path segment after the slug.
    {
      const backend = createMockBackend(() => {}, () => {});
      expect(() => backend.handle('photo_add_album', { urlOrSlug: 'https://iantruongphotography.com/ALBUM/cape-horn-11-7/extra' }))
        .toThrow(/Invalid album URL or slug/);
    }
    // photo_reset_history with an uppercase marker scopes to that album
    // (seattle-street-night has 3 entries: 14 -> 11), like the lowercase form.
    const history = (backend: ReturnType<typeof createMockBackend>) =>
      (backend.handle('photo_get_status') as { historyCount: number }).historyCount;
    for (const albumSlug of [
      'https://iantruongphotography.com/ALBUM/seattle-street-night',
      '/AlBuM/seattle-street-night',
    ]) {
      const backend = createMockBackend(() => {}, () => {});
      backend.handle('photo_reset_history', { albumSlug });
      expect(history(backend), albumSlug).toBe(11);
    }
    {
      const backend = createMockBackend(() => {}, () => {});
      backend.handle('photo_reset_history', { albumSlug: '/ALBUM/seattle-street-night/extra' });
      expect(history(backend)).toBe(14);
    }
  });

  it('caption trimmed-duplicate legs: valid first + bogus second skipped unvalidated, padded-256 retained, dup does not consume the 64 cap', () => {
    const backend = createMockBackend(() => {}, () => {});
    const get = () => backend.handle('settings_get') as { photoCaptionByMonitor: Record<string, { time: boolean; album: boolean; exif: boolean }> };
    const update = (photoCaptionByMonitor: unknown) => backend.handle('settings_update', { settings: { photoCaptionByMonitor } });
    // Valid first (padded spelling trims to DISPLAY-1) + bogus second with
    // the same trimmed key: the duplicate is skipped via IgnoredAny, so its
    // wrong-typed parts must NOT reject the update and the first value wins.
    expect(() => update({
      '  DISPLAY-1  ': { time: true },
      'DISPLAY-1': { time: 'bogus' } as never,
    })).not.toThrow();
    expect(get().photoCaptionByMonitor).toEqual({ 'DISPLAY-1': { time: true, album: false, exif: false } });
    // Same with a non-object bogus duplicate (seq/scalar junk under the dup).
    // NOTE (round-42 prod): entries process in SORTED raw-key order, so
    // the valid spelling must sort first — 'DISPLAY-1' < 'DISPLAY-1\t'.
    expect(() => update({
      'DISPLAY-1': { album: true },
      'DISPLAY-1\t': 'not-an-object' as never,
    })).not.toThrow();
    expect(get().photoCaptionByMonitor).toEqual({ 'DISPLAY-1': { time: false, album: true, exif: false } });
    expect(() => update({
      'DISPLAY-1': { exif: true },
      'DISPLAY-1 ': ['yes'] as never,
    })).not.toThrow();
    expect(get().photoCaptionByMonitor).toEqual({ 'DISPLAY-1': { time: false, album: false, exif: true } });
    // Padded-256: a key that trims to exactly 256 code points is RETAINED
    // (the cap is on the trimmed key, >256 drops).
    const key256 = 'x'.repeat(256);
    update({ [`  ${key256}  `]: { time: true } });
    expect(get().photoCaptionByMonitor).toEqual({ [key256]: { time: true, album: false, exif: false } });
    // Padded-257 drops (and bogus parts under it are pre-filtered, no reject).
    expect(() => update({ [` ${'y'.repeat(257)} `]: { time: 'bogus' } as never, 'DISPLAY-2': { album: true } })).not.toThrow();
    expect(get().photoCaptionByMonitor).toEqual({ 'DISPLAY-2': { time: false, album: true, exif: false } });
    // A trimmed duplicate does not consume a cap slot: 63 distinct keys, a
    // padded duplicate of the first (bogus parts, skipped), then the 64th
    // distinct key must still land; a 65th distinct key is the one dropped.
    const crowded: Record<string, unknown> = {};
    for (let i = 0; i < 63; i += 1) crowded[`MON-${String(i).padStart(2, '0')}`] = { time: true };
    crowded['MON-00 '] = { time: 'bogus' }; // sorts after 'MON-00': valid first in sorted order
    crowded['MON-63'] = { album: true };
    crowded['MON-64'] = { exif: true };
    expect(() => update(crowded)).not.toThrow();
    const keys = Object.keys(get().photoCaptionByMonitor);
    expect(keys).toHaveLength(64);
    expect(keys).toContain('MON-63');
    expect(keys).not.toContain('MON-64');
    expect(get().photoCaptionByMonitor['MON-00']).toEqual({ time: true, album: false, exif: false });
    expect(get().photoCaptionByMonitor['MON-63']).toEqual({ time: false, album: true, exif: false });
    // Round-44 #91 bogus-FIRST twin: when the bogus duplicate sorts
    // FIRST in raw-key order (a leading tab/space sorts before 'D'),
    // IT is the first valid occurrence — validated, not skipped — so
    // the whole update REJECTS on it and the stored captions are
    // untouched. (The legs above pin the opposite order: valid first,
    // bogus second skipped unvalidated.)
    update({ 'DISPLAY-9': { exif: true } });
    const beforeBogusFirst = structuredClone(get().photoCaptionByMonitor);
    expect(() => update({
      '\tDISPLAY-1': { time: 'bogus' } as never,
      'DISPLAY-1': { time: true },
    })).toThrow(/photoCaptionByMonitor values need boolean/);
    expect(get().photoCaptionByMonitor, 'rejected on first: stored captions unchanged').toEqual(beforeBogusFirst);
    // Non-object bogus first (leading space sorts before 'D'): same
    // reject-on-first, stored captions unchanged.
    expect(() => update({
      ' DISPLAY-9': 'not-an-object' as never,
      'DISPLAY-9': { time: true },
    })).toThrow(/photoCaptionByMonitor values must be objects/);
    expect(get().photoCaptionByMonitor).toEqual(beforeBogusFirst);
    // Seq-form bogus first (leading newline sorts first): rejects too.
    expect(() => update({
      '\nDISPLAY-9': ['yes'] as never,
      'DISPLAY-9': { album: true },
    })).toThrow(/photoCaptionByMonitor values need boolean/);
    expect(get().photoCaptionByMonitor).toEqual(beforeBogusFirst);
  });

  it('spanSourceId mock legs: stamped unconditionally in span mode (>1 display) even for none/pinned-web sources; absent in independent mode', () => {
    type Mon = { monitorId: string; spanSourceId?: string; activeSource: unknown };
    const monitors = (backend: ReturnType<typeof createMockBackend>) => backend.handle('monitors_list') as Mon[];
    // Independent mode (the seed): no spanSourceId stamp on any monitor.
    {
      const backend = createMockBackend(() => {}, () => {});
      for (const m of monitors(backend)) {
        expect('spanSourceId' in m, m.monitorId).toBe(false);
        expect(m.spanSourceId).toBeUndefined();
      }
    }
    // Span mode with 2 displays: EVERY monitor is stamped with the primary's
    // id, even though one source is `none` (ineligible for hosted spanning).
    {
      const backend = createMockBackend(() => {}, () => {});
      backend.handle('monitor_apply_wallpaper', { monitorId: 'DISPLAY-1', source: { kind: 'none' } });
      backend.handle('settings_update', { settings: { multiMonitorMode: 'span' } });
      const list = monitors(backend);
      expect(list).toHaveLength(2);
      for (const m of list) expect(m.spanSourceId, m.monitorId).toBe('DISPLAY-1');
    }
    // Span source pinned to a web wallpaper (ineligible — pinned runtimes
    // never route): the stamp still lands on every monitor, while the
    // secondary keeps reporting its OWN source (no drawn-source routing).
    {
      const backend = createMockBackend(() => {}, () => {});
      backend.handle('monitor_apply_wallpaper', { monitorId: 'DISPLAY-1', source: { kind: 'workshop', wallpaperId: 'workshop:2504133121' } });
      backend.handle('settings_update', { settings: { multiMonitorMode: 'span' } });
      const list = monitors(backend);
      for (const m of list) expect(m.spanSourceId, m.monitorId).toBe('DISPLAY-1');
      const secondary = list.find((m) => m.monitorId === 'DISPLAY-2')!;
      expect(secondary.activeSource).not.toEqual({ kind: 'workshop', wallpaperId: 'workshop:2504133121' });
    }
    // Switching back to independent removes the stamp again.
    {
      const backend = createMockBackend(() => {}, () => {});
      backend.handle('settings_update', { settings: { multiMonitorMode: 'span' } });
      expect(monitors(backend).every((m) => m.spanSourceId === 'DISPLAY-1')).toBe(true);
      backend.handle('settings_update', { settings: { multiMonitorMode: 'independent' } });
      for (const m of monitors(backend)) expect('spanSourceId' in m, m.monitorId).toBe(false);
    }
  });

  it('playlist padded-id input legs: apply + playback_next + playlist_delete resolve the trimmed id', () => {
    const backend = createMockBackend(() => {}, () => {});
    const monitors = () => backend.handle('monitors_list') as Array<{ monitorId: string; activeSource: unknown; activeWallpaperId: string | null }>;
    // Apply with a padded playlist id resolves the stored playlist and the
    // monitor reports the canonical (unpadded) stored id.
    backend.handle('monitor_apply_wallpaper', { monitorId: 'DISPLAY-1', source: { kind: 'playlist', playlistId: '  demo-playlist-1  ' } });
    expect(monitors().find((m) => m.monitorId === 'DISPLAY-1')!.activeSource)
      .toEqual({ kind: 'playlist', playlistId: 'demo-playlist-1' });
    // Playback advance on that display steps to the workshop item.
    expect(backend.handle('playback_next', { monitorId: 'DISPLAY-1' })).toBeNull();
    expect(monitors().find((m) => m.monitorId === 'DISPLAY-1')!.activeWallpaperId).toBe('workshop:2841928371');
    // Delete with a padded (tab/newline) id removes the playlist row and
    // the display sourced to it falls back to the photo API.
    backend.handle('playlist_delete', { playlistId: '\tdemo-playlist-1\n' });
    const listed = backend.handle('playlist_list') as Array<{ playlistId: string }>;
    expect(listed.some((p) => p.playlistId === 'demo-playlist-1')).toBe(false);
    expect(monitors().find((m) => m.monitorId === 'DISPLAY-1')!.activeSource).toEqual({ kind: 'photo_api' });
  });

  it('mutation-isolation: catalog entries returned by photo_fetch_public_catalog are clones (mutating them does not poison the backend)', () => {
    const backend = createMockBackend(() => {}, () => {});
    const first = backend.handle('photo_fetch_public_catalog') as Array<Record<string, unknown>>;
    const snapshot = structuredClone(first);
    expect(first.length).toBeGreaterThan(0);
    first[0].slug = 'MUTATED-SLUG';
    first[0].title = 'MUTATED TITLE';
    first.push({ slug: 'injected-album', title: 'Injected' });
    const second = backend.handle('photo_fetch_public_catalog') as Array<Record<string, unknown>>;
    expect(second).toEqual(snapshot);
  });

  it('mutation-isolation: photoStatus queue items are clones (mutating the returned queue does not poison the backend)', () => {
    const backend = createMockBackend(() => {}, () => {});
    const status = () => backend.handle('photo_get_status') as { unusedQueue: Array<Record<string, unknown>> };
    const first = status();
    const snapshot = structuredClone(first.unusedQueue);
    expect(first.unusedQueue.length).toBeGreaterThan(0);
    first.unusedQueue[0].albumSlug = 'MUTATED-ALBUM';
    first.unusedQueue[0].id = 'MUTATED-ID';
    first.unusedQueue.push({ id: 'injected-photo' });
    expect(status().unusedQueue).toEqual(snapshot);
  });

  it('mutation-isolation: playlist_list entries are clones (mutating name/items does not poison the backend)', () => {
    const backend = createMockBackend(() => {}, () => {});
    const first = backend.handle('playlist_list') as Array<{ playlistId: string; name: string; items: Array<Record<string, unknown>> }>;
    const snapshot = structuredClone(first);
    const demo = first.find((p) => p.playlistId === 'demo-playlist-1')!;
    demo.name = 'MUTATED NAME';
    demo.items[0].kind = 'MUTATED-KIND';
    demo.items.push({ kind: 'workshop', wallpaperId: 'workshop:9999999999' });
    expect(backend.handle('playlist_list')).toEqual(snapshot);
  });

  it('mutation-isolation: photo_list_albums entries are clones (mutating a returned album does not poison the backend)', () => {
    const backend = createMockBackend(() => {}, () => {});
    const first = backend.handle('photo_list_albums') as Array<Record<string, unknown>>;
    const snapshot = structuredClone(first);
    expect(first.length).toBeGreaterThan(0);
    first[0].displayName = 'MUTATED NAME';
    first[0].isEnabled = !(first[0].isEnabled as boolean);
    first.push({ albumSlug: 'injected-album' });
    expect(backend.handle('photo_list_albums')).toEqual(snapshot);
  });

  it('mutation-isolation: wallpaper_list_presets entries are clones (mutating name/properties does not poison the backend)', () => {
    const backend = createMockBackend(() => {}, () => {});
    const scene = 'workshop:2841928371';
    backend.handle('wallpaper_save_preset', { wallpaperId: scene, presetName: 'Night' });
    const first = (backend.handle('wallpaper_list_presets') as Record<string, Array<Record<string, unknown>>>)[scene];
    const snapshot = structuredClone(first);
    expect(first.length).toBe(1);
    first[0].name = 'MUTATED NAME';
    (first[0].properties as Record<string, unknown>).rain_speed = 999;
    (first[0].adjustments as Record<string, unknown>).volume = 0.12345;
    const second = (backend.handle('wallpaper_list_presets') as Record<string, Array<Record<string, unknown>>>)[scene];
    expect(second).toEqual(snapshot);
  });

  it('round-43 #91: transitionDurationSeconds RTN window — at/below the f32 rounding boundary clamps to 3.0, at/above it falls back to 1.2', () => {
    // Rust f64->f32 cast rounds to nearest: a finite double strictly
    // below f32::MAX + 0.5 ULP (2^103 at the top binade) rounds to the
    // FINITE f32::MAX and clamps to 3.0; at/above that boundary it
    // rounds to non-finite f32 and sanitize falls back to 1.2. The
    // window between f32::MAX and the boundary is where a
    // `|v| <= f32::MAX` check (or a bare Math.fround) diverges.
    const backend = createMockBackend(() => {}, () => {});
    const get = () => (backend.handle('settings_get') as { transitionDurationSeconds: number }).transitionDurationSeconds;
    const update = (transitionDurationSeconds: number) =>
      backend.handle('settings_update', { settings: { transitionDurationSeconds } });
    const F32_MAX = 3.4028234663852886e38;
    const BOUNDARY = F32_MAX + 2 ** 103;
    // Seed a distinct prior (1.5) so every leg's landing is observable.
    update(1.5);
    expect(get()).toBe(Math.fround(1.5));
    // Exactly f32::MAX: finite f32 → clamp to the 3.0 ceiling.
    update(F32_MAX);
    expect(get(), 'f32::MAX clamps').toBe(3);
    update(1.5);
    // Strictly inside the window (f32::MAX < v < boundary): still
    // rounds to finite f32::MAX → clamp, never the 1.2 fallback.
    update(F32_MAX + 2 ** 102);
    expect(get(), 'inside RTN window clamps').toBe(3);
    update(1.5);
    // Exactly AT the boundary: rounds to non-finite → 1.2 default.
    update(BOUNDARY);
    expect(get(), 'at boundary falls back').toBe(Math.fround(1.2));
    update(1.5);
    // Beyond the boundary (finite double, non-finite f32): 1.2.
    update(BOUNDARY * 2);
    expect(get(), 'beyond boundary falls back').toBe(Math.fround(1.2));
    // Negative mirror: -f32::MAX is finite → clamps to the 0.3 floor.
    update(-F32_MAX);
    expect(get(), 'negative f32::MAX clamps to floor').toBe(Math.fround(0.3));
    // Round-44 #91: negative RTN window legs (each re-seeded to a
    // distinct 1.5 prior so the landing is observable). Inside the
    // window the magnitude still rounds to finite f32::MAX → floor;
    // AT/beyond -boundary it rounds to -Infinity f32 → the 1.2
    // fallback. A drop-the-boundary-check mutant (bare Math.fround +
    // clamp) lands -Infinity clamped to the 0.3 floor at/beyond the
    // boundary — distinct from the 1.2 fallback, so these legs kill it.
    update(1.5);
    update(-(F32_MAX + 2 ** 102));
    expect(get(), 'negative inside RTN window clamps to floor').toBe(Math.fround(0.3));
    update(1.5);
    update(-BOUNDARY);
    expect(get(), 'negative at boundary falls back to 1.2').toBe(Math.fround(1.2));
    update(1.5);
    update(-BOUNDARY * 2);
    expect(get(), 'negative beyond boundary falls back to 1.2').toBe(Math.fround(1.2));
  });

  it('round-44 #91: adjustments RTN boundary — inside the f32 rounding window clamps to the bound, at/beyond it (incl. negative) falls back to the per-field default (drop-check mutant sensitive)', () => {
    const backend = createMockBackend(() => {}, () => {});
    const scene = 'workshop:2841928371';
    const adjustments = () => backend.state().wallpapers.find((w) => w.wallpaperId === scene)!.adjustments as unknown as Record<string, unknown>;
    const set = (value: unknown) => backend.handle('monitor_update_adjustments', { wallpaperId: scene, adjustments: value });
    const F32_MAX = 3.4028234663852886e38;
    const BOUNDARY = F32_MAX + 2 ** 103;
    // Fields chosen so default ≠ either bound (brightness default 0 in
    // [-0.5, 0.5]; zoom default 1 in [0.5, 2]): dropping the boundary
    // check in numericField would fround to ±Infinity and CLAMP to the
    // bound instead of falling back to the default — every at/beyond
    // leg below distinguishes the two.
    // Exactly f32::MAX (finite f32) → clamps to the bound.
    set({ brightness: F32_MAX, zoom: -F32_MAX });
    expect(adjustments().brightness, 'brightness at f32::MAX').toBe(0.5);
    expect(adjustments().zoom, 'zoom at -f32::MAX').toBe(0.5);
    // Strictly inside the RTN window → still finite f32::MAX → clamp.
    set({ brightness: F32_MAX + 2 ** 102, zoom: -(F32_MAX + 2 ** 102) });
    expect(adjustments().brightness, 'brightness inside window').toBe(0.5);
    expect(adjustments().zoom, 'zoom negative inside window').toBe(0.5);
    // At the boundary → non-finite f32 → per-field DEFAULT (0 / 1), not
    // the clamp a dropped boundary check would produce (0.5 / 0.5).
    set({ brightness: BOUNDARY, zoom: -BOUNDARY });
    expect(adjustments().brightness, 'brightness at boundary falls back to default 0').toBe(0);
    expect(adjustments().zoom, 'zoom at negative boundary falls back to default 1').toBe(1);
    // Beyond the boundary (both signs) → default as well.
    set({ brightness: BOUNDARY * 2, zoom: -(BOUNDARY * 2) });
    expect(adjustments().brightness, 'brightness beyond boundary').toBe(0);
    expect(adjustments().zoom, 'zoom beyond negative boundary').toBe(1);
    // A boundary-magnitude write on one field does not disturb siblings:
    // in-range fields in the same payload land normally.
    set({ brightness: BOUNDARY, volume: 0.25 });
    expect(adjustments().brightness).toBe(0);
    expect(adjustments().volume).toBe(0.25);
  });

  it('round-43 #91: caption cap astral-vs-BMP ordering — code-point order keeps U+FFFD as the 64th key and drops the astral key (UTF-16 order would invert them)', () => {
    // Sorted raw-key (BTreeMap) order is by code point: every ASCII
    // 'M…' key < U+FFFD (65533) < U+10000 (65536). With 63 ASCII keys
    // plus those two (65 distinct), the 64-cap keeps U+FFFD and drops
    // the astral key. JS default string ordering (UTF-16 code units)
    // puts the astral's high surrogate (0xD800) BEFORE U+FFFD — the
    // inverse — so a code-unit sort keeps the wrong 64th entry.
    const backend = createMockBackend(() => {}, () => {});
    const get = () => (backend.handle('settings_get') as { photoCaptionByMonitor: Record<string, unknown> }).photoCaptionByMonitor;
    const bmp = '\uFFFD';
    const astral = '\u{10000}';
    const patch: Record<string, { time: boolean }> = {};
    // Wire order deliberately astral-first: only the sort decides.
    patch[astral] = { time: true };
    patch[bmp] = { time: true };
    for (let i = 0; i < 63; i += 1) patch[`M${String(i).padStart(3, '0')}`] = { time: true };
    backend.handle('settings_update', { settings: { photoCaptionByMonitor: patch } });
    const keys = Object.keys(get());
    expect(keys).toHaveLength(64);
    expect(keys).toContain(bmp);
    expect(keys).not.toContain(astral);
    expect(get()[bmp]).toEqual({ time: true, album: false, exif: false });
  });

  it('round-43 #91 + round-44 #91: signed-in shutdown download — Rust track_download refuses PRE-emit (exact refusal text, ZERO progress events for every source/sign-in state)', async () => {
    // CORRECTED (round-44): the round-43 mock emitted a
    // downloading→error pair before throwing 'Steam session is
    // shutting down'. Rust (commands/steam.rs) calls
    // `track_download` BEFORE the first emit_progress and propagates
    // its refusal with `?` — the exact text is 'Downloads are
    // unavailable while TruongPaper is shutting down' and NO progress
    // event ever fires, for any source or sign-in state. The mock now
    // mirrors Rust; these legs pin that (the round-44 explicit-source
    // legs assert the same refusal, not a pair).
    const REFUSAL = 'Downloads are unavailable while TruongPaper is shutting down';
    const events: Array<[string, unknown]> = [];
    const backend = createMockBackend((e, p) => events.push([e, p]), (fn) => fn());
    // Sign in for real (credentials + immediate 2FA finish).
    const login = backend.handle('steam_login_credentials', { username: 'ian', password: 'secret' }) as Promise<string>;
    backend.handle('steam_submit_2fa_code', { code: '12345' });
    await login;
    expect(backend.handle('steam_account')).toBe('ian');
    backend.handle('runtime_shutdown_for_update');
    events.length = 0;
    // Default (Steam) source, signed in: pre-track refusal, no emits.
    expect(() => backend.handle('steam_download_workshop_item', { urlOrId: '3000000001' }))
      .toThrow(REFUSAL);
    expect(events).toEqual([]);
    // Guest (GGNetwork) source: same pre-track refusal (track_download
    // gates every source), still no emits.
    events.length = 0;
    expect(() => backend.handle('steam_download_workshop_item', { urlOrId: '3000000002', source: 'ggnetwork' }))
      .toThrow(REFUSAL);
    expect(events).toEqual([]);
    // Signed-OUT Steam source: same refusal (the gate precedes the
    // sign-in check), no emits.
    const signedOut = createMockBackend((e, p) => events.push([e, p]), (fn) => fn());
    signedOut.handle('runtime_shutdown_for_update');
    events.length = 0;
    expect(() => signedOut.handle('steam_download_workshop_item', { urlOrId: '3000000003' }))
      .toThrow(REFUSAL);
    expect(events).toEqual([]);
    // Round-44 #91: EXPLICIT source:'steam' and its externally-tagged
    // map form while signed in take the SAME pre-track refusal with
    // zero emits (resolved-source parity with the omitted source).
    events.length = 0;
    expect(() => backend.handle('steam_download_workshop_item', { urlOrId: '3000000004', source: 'steam' }))
      .toThrow(REFUSAL);
    expect(events).toEqual([]);
    events.length = 0;
    expect(() => backend.handle('steam_download_workshop_item', { urlOrId: '3000000005', source: { steam: null } }))
      .toThrow(REFUSAL);
    expect(events).toEqual([]);
    // Round-44 #91 invalid-id PRECEDENCE: url parsing precedes the
    // shutdown admission gate, so an unparseable id (even with the
    // explicit Steam source, signed in, after shutdown) rejects with
    // the INVALID error and emits NOTHING — never the shutdown refusal.
    events.length = 0;
    expect(() => backend.handle('steam_download_workshop_item', { urlOrId: 'not-an-id', source: 'steam' }))
      .toThrow(/Invalid Steam Workshop URL or ID: not-an-id/);
    expect(events).toEqual([]);
    expect(() => backend.handle('steam_download_workshop_item', { urlOrId: '' }))
      .toThrow(/Invalid Steam Workshop URL or ID/);
    expect(events).toEqual([]);
    // And the source-enum check precedes even the id parse: a bogus
    // source + bogus id rejects as a SOURCE error, still with no emits.
    expect(() => backend.handle('steam_download_workshop_item', { urlOrId: 'not-an-id', source: 'bogus-source' }))
      .toThrow(/Unknown download source/);
    expect(events).toEqual([]);
  });

  it('round-43 #91: clone isolation extra sites — favoritePhotos, rotate return, wallpaper://changed payload, inspect tags', () => {
    const events: Array<[string, unknown]> = [];
    const backend = createMockBackend((e, p) => events.push([e, p]), () => {});
    const status = () => backend.handle('photo_get_status') as {
      favoritePhotos: Array<Record<string, unknown>>; currentPhotoByMonitor: Record<string, Record<string, unknown> | null>;
    };
    // Favorite the on-screen photo so favoritePhotos is non-empty.
    const currentId = status().currentPhotoByMonitor['DISPLAY-1']!.id as string;
    backend.handle('photo_set_favorite', { photoId: currentId, favorite: true });
    const favSnapshot = structuredClone(status().favoritePhotos);
    expect(favSnapshot.length).toBeGreaterThan(0);
    const favFirst = status().favoritePhotos;
    favFirst[0].id = 'MUTATED-FAV-ID';
    favFirst[0].albumSlug = 'MUTATED-ALBUM';
    favFirst.push({ id: 'injected-favorite' });
    expect(status().favoritePhotos).toEqual(favSnapshot);
    // Rotate return: mutating the returned photo must not poison the
    // stored current photo.
    const shown = backend.handle('photo_rotate_next', { monitorId: 'DISPLAY-1' }) as Record<string, unknown>;
    const shownSnapshot = structuredClone(shown);
    shown.id = 'MUTATED-SHOWN-ID';
    shown.albumSlug = 'MUTATED-ALBUM';
    shown.filePath = '/mutated/path.jpg';
    expect(status().currentPhotoByMonitor['DISPLAY-1']).toEqual(shownSnapshot);
    // wallpaper://changed payload: the rotate just emitted one;
    // mutating its currentItem/source must not poison monitors/status.
    const changed = events.filter(([e]) => e === 'wallpaper://changed').at(-1)?.[1] as {
      currentItem: Record<string, unknown>; source: Record<string, unknown>;
    };
    expect(changed).toBeTruthy();
    const monitorsSnapshot = structuredClone(backend.handle('monitors_list'));
    const statusSnapshot = structuredClone(status());
    changed.currentItem.id = 'MUTATED-PAYLOAD-ID';
    changed.source.kind = 'MUTATED-KIND';
    expect(backend.handle('monitors_list')).toEqual(monitorsSnapshot);
    expect(status()).toEqual(statusSnapshot);
    // Inspect tags: mutating a returned preview's tags/title must not
    // poison the stored wallpaper's projectJson.
    const preview = backend.handle('steam_inspect_url', {
      urlOrId: 'https://steamcommunity.com/sharedfiles/filedetails/?id=2841928371',
    }) as { title: string; tags: string[] };
    const tagsSnapshot = [...preview.tags];
    const titleSnapshot = preview.title;
    preview.tags.push('MUTATED-TAG');
    preview.title = 'MUTATED TITLE';
    const preview2 = backend.handle('steam_inspect_url', {
      urlOrId: 'https://steamcommunity.com/sharedfiles/filedetails/?id=2841928371',
    }) as { title: string; tags: string[] };
    expect(preview2.tags).toEqual(tagsSnapshot);
    expect(preview2.title).toBe(titleSnapshot);
  });

  it('round-44 #91: clone isolation extra returns — monitors_list nested source, settings_get nested captions, library_list nested blobs, photo_get_status currentPhotoByMonitor direct, backend.state()', () => {
    const backend = createMockBackend(() => {}, () => {});
    const scene = 'workshop:2841928371';
    // --- monitors_list: mutating a returned monitor's NESTED
    // activeSource / volume must not poison the stored monitor.
    const monitorsOf = () => backend.handle('monitors_list') as Array<{
      monitorId: string; volume: number; activeSource: { kind: string; wallpaperId?: string };
    }>;
    const monitorsSnapshot = structuredClone(monitorsOf());
    const m0 = monitorsOf()[0];
    m0.activeSource.kind = 'MUTATED-KIND';
    m0.activeSource.wallpaperId = 'workshop:mutated';
    m0.volume = 0.4242;
    monitorsOf().push({ monitorId: 'DISPLAY-INJECTED', volume: 1, activeSource: { kind: 'none' } });
    expect(monitorsOf(), 'monitors_list nested clone').toEqual(monitorsSnapshot);
    // --- settings_get: mutating the NESTED photoCaptionByMonitor map
    // (and a top-level field) must not poison stored settings.
    backend.handle('settings_update', { settings: { photoCaptionByMonitor: { 'DISPLAY-1': { time: true } } } });
    const settingsOf = () => backend.handle('settings_get') as {
      fpsCap: number; photoCaptionByMonitor: Record<string, { time: boolean; album: boolean; exif: boolean }>;
    };
    const settingsSnapshot = structuredClone(settingsOf());
    const settingsFirst = settingsOf();
    settingsFirst.fpsCap = 999;
    settingsFirst.photoCaptionByMonitor['DISPLAY-1'].time = false;
    settingsFirst.photoCaptionByMonitor['DISPLAY-1'].album = true;
    settingsFirst.photoCaptionByMonitor['DISPLAY-INJECTED'] = { time: true, album: true, exif: true };
    expect(settingsOf(), 'settings_get nested caption clone').toEqual(settingsSnapshot);
    // --- library_list_wallpapers: mutating NESTED userProperties /
    // adjustments blobs must not poison the stored wallpaper.
    const libraryOf = () =>
      (backend.handle('library_list_wallpapers') as Array<{
        wallpaperId: string; userProperties: Record<string, unknown>; adjustments: Record<string, unknown>;
      }>).find((w) => w.wallpaperId === scene)!;
    const librarySnapshot = structuredClone(libraryOf());
    const libFirst = libraryOf();
    libFirst.userProperties.injected_key = 'MUTATED';
    libFirst.adjustments.volume = 0.31337;
    libFirst.adjustments.fitMode = 'MUTATED-FIT';
    expect(libraryOf(), 'library_list nested clone').toEqual(librarySnapshot);
    // --- photo_get_status currentPhotoByMonitor DIRECT: mutating the
    // returned current photo (and injecting a bogus monitor entry)
    // must not poison the live assignment.
    const statusOf = () => backend.handle('photo_get_status') as {
      currentPhotoByMonitor: Record<string, Record<string, unknown> | null>;
    };
    const statusSnapshot = structuredClone(statusOf());
    const statusFirst = statusOf();
    const current = statusFirst.currentPhotoByMonitor['DISPLAY-1']!;
    expect(current, 'precondition: DISPLAY-1 has a current photo').toBeTruthy();
    current.id = 'MUTATED-CURRENT-ID';
    current.albumSlug = 'mutated-album';
    current.filePath = '/mutated.jpg';
    statusFirst.currentPhotoByMonitor['DISPLAY-INJECTED'] = { id: 'injected-photo' };
    expect(statusOf(), 'photo_get_status.currentPhotoByMonitor clone').toEqual(statusSnapshot);
    // --- backend.state(): mutating EVERY nested slice of the returned
    // snapshot must not poison the backend (re-read via state() AND
    // via the handle() reads the slices mirror).
    const stateFirst = backend.state();
    const stateSnapshot = structuredClone(backend.state());
    expect(stateSnapshot.settings.photoCaptionByMonitor!['DISPLAY-1']).toBeTruthy();
    (stateFirst.settings as unknown as { fpsCap: number }).fpsCap = 999;
    stateFirst.settings.photoCaptionByMonitor!['DISPLAY-1']!.time = false;
    stateFirst.monitors[0].volume = 0.777;
    (stateFirst.monitors[0].activeSource as { kind: string }).kind = 'MUTATED-STATE-KIND';
    const stateScene = stateFirst.wallpapers.find((w) => w.wallpaperId === scene)!;
    stateScene.userProperties.injected_state_key = 'MUTATED';
    (stateScene.adjustments as unknown as Record<string, unknown>).volume = 0.111;
    const stateCurrent = stateFirst.photoStatus.currentPhotoByMonitor['DISPLAY-1'];
    if (stateCurrent) stateCurrent.id = 'MUTATED-STATE-PHOTO-ID';
    stateFirst.savedAlbums.push({ albumSlug: 'injected-album' } as never);
    expect(backend.state(), 'backend.state() deep clone').toEqual(stateSnapshot);
    expect(settingsOf().fpsCap, 'state() mutation did not reach settings').toBe(settingsSnapshot.fpsCap);
    expect(monitorsOf(), 'state() mutation did not reach monitors').toEqual(monitorsSnapshot);
  });

  it('round-43 #91: photo_remove_album — list deletion, enabled refill vs disabled no-refill, invalid rejects', () => {
    const setup = () => {
      const events: Array<[string, unknown]> = [];
      const queued: Array<() => void> = [];
      const backend = createMockBackend((e, p) => events.push([e, p]), (fn) => { queued.push(fn); });
      const status = () => backend.handle('photo_get_status') as {
        cachedBytes: number; downloadsToday: number; rateLimitRemaining: number;
        unusedQueue: Array<{ id: string; width: number | null; height: number | null }>; isRefilling: boolean;
      };
      const albums = () => (backend.handle('photo_list_albums') as Array<{ albumSlug: string }>).map((a) => a.albumSlug);
      return { backend, events, queued, status, albums };
    };
    // ENABLED removal: the row leaves the list AND the awaited refill
    // lands inline (queue topped per orientation, counters moved).
    {
      const { backend, events, queued, status, albums } = setup();
      expect(albums()).toContain('bald-mountain-11-1');
      const before = status();
      const orientationOf = (p: { width: number | null; height: number | null }) =>
        (p.width !== null && p.height !== null && p.height > p.width ? 'portrait' : 'landscape');
      const count = (q: typeof before.unusedQueue, o: string) => q.filter((p) => orientationOf(p) === o).length;
      const expectedDownloads = (5 - count(before.unusedQueue, 'landscape')) + (5 - count(before.unusedQueue, 'portrait'));
      expect(expectedDownloads).toBeGreaterThan(0);
      const eventsBefore = events.length;
      expect(backend.handle('photo_remove_album', { albumSlug: 'bald-mountain-11-1' })).toBeNull();
      expect(albums()).not.toContain('bald-mountain-11-1');
      const after = status();
      expect(after.downloadsToday).toBe(before.downloadsToday + expectedDownloads);
      expect(after.rateLimitRemaining).toBe(before.rateLimitRemaining - expectedDownloads);
      expect(after.cachedBytes).toBeGreaterThan(before.cachedBytes);
      expect(count(after.unusedQueue, 'landscape')).toBe(5);
      expect(count(after.unusedQueue, 'portrait')).toBe(5);
      expect(after.isRefilling).toBe(false);
      expect(queued).toHaveLength(0); // refill was awaited inline, nothing scheduled
      // Emits during the remove: post-delete status + refill start/end.
      expect(events.length - eventsBefore).toBe(3);
    }
    // DISABLED removal: the row leaves the list but NO refill runs —
    // counters/queue byte-identical, exactly one status emit.
    {
      const { backend, events, queued, status, albums } = setup();
      backend.handle('photo_toggle_album', { albumSlug: 'bald-mountain-11-1', enabled: false });
      const before = structuredClone(status());
      const eventsBefore = events.length;
      expect(backend.handle('photo_remove_album', { albumSlug: 'bald-mountain-11-1' })).toBeNull();
      expect(albums()).not.toContain('bald-mountain-11-1');
      const after = status();
      expect(after.downloadsToday).toBe(before.downloadsToday);
      expect(after.cachedBytes).toBe(before.cachedBytes);
      expect(after.rateLimitRemaining).toBe(before.rateLimitRemaining);
      expect(after.unusedQueue.map((p) => p.id)).toEqual(before.unusedQueue.map((p) => p.id));
      expect(events.length - eventsBefore).toBe(1);
      expect(queued).toHaveLength(0);
    }
    // INVALID removes reject before any mutation or emit: non-string,
    // blank, unparseable, and valid-but-unsaved slugs.
    {
      const { backend, events, status, albums } = setup();
      const before = structuredClone(status());
      const eventsBefore = events.length;
      for (const bad of [123, null, undefined, {}, '', '   ', 'Bad Slug!', 'cape-horn-11-7']) {
        expect(() => backend.handle('photo_remove_album', { albumSlug: bad as never }), String(bad)).toThrow();
      }
      expect(albums()).toEqual(['bald-mountain-11-1']);
      expect(status().downloadsToday).toBe(before.downloadsToday);
      expect(status().unusedQueue.map((p) => p.id)).toEqual(before.unusedQueue.map((p) => p.id));
      expect(events.length).toBe(eventsBefore);
    }
  });

  it('round-44 #91: photo_remove_album emit payloads — name/order/counter progression (post-delete status, refill-start, refill-end) and the disabled single-emit shape', () => {
    type StatusPayload = {
      isRefilling: boolean; downloadsToday: number; rateLimitRemaining: number; cachedBytes: number;
      unusedQueue: Array<{ width: number | null; height: number | null }>; albumTitles: Record<string, string>;
    };
    const orientationOf = (p: { width: number | null; height: number | null }) =>
      (p.width !== null && p.height !== null && p.height > p.width ? 'portrait' : 'landscape');
    const count = (q: StatusPayload['unusedQueue'], o: string) => q.filter((p) => orientationOf(p) === o).length;
    // ENABLED removal: exactly three photo-queue://updated emits, in
    // order — (1) post-delete status BEFORE the refill moves any
    // counter, (2) refill-start (isRefilling true, counters still
    // pre-refill), (3) refill-end (counters landed, queue topped).
    {
      const events: Array<[string, unknown]> = [];
      const backend = createMockBackend((e, p) => events.push([e, p]), () => {});
      const status = () => backend.handle('photo_get_status') as StatusPayload;
      const before = status();
      const expectedDownloads = (5 - count(before.unusedQueue, 'landscape')) + (5 - count(before.unusedQueue, 'portrait'));
      expect(expectedDownloads).toBeGreaterThan(0);
      const eventsBefore = events.length;
      backend.handle('photo_remove_album', { albumSlug: 'bald-mountain-11-1' });
      const emitted = events.slice(eventsBefore);
      expect(emitted.map(([name]) => name), 'emit names+order').toEqual([
        'photo-queue://updated', 'photo-queue://updated', 'photo-queue://updated',
      ]);
      const [postDelete, refillStart, refillEnd] = emitted.map(([, p]) => p as StatusPayload);
      // (1) post-delete: counters untouched, not refilling yet.
      expect(postDelete.isRefilling).toBe(false);
      expect(postDelete.downloadsToday).toBe(before.downloadsToday);
      expect(postDelete.rateLimitRemaining).toBe(before.rateLimitRemaining);
      expect(postDelete.cachedBytes).toBe(before.cachedBytes);
      // (2) refill-start: same counters, isRefilling flipped on.
      expect(refillStart.isRefilling).toBe(true);
      expect(refillStart.downloadsToday).toBe(before.downloadsToday);
      expect(refillStart.rateLimitRemaining).toBe(before.rateLimitRemaining);
      expect(refillStart.cachedBytes).toBe(before.cachedBytes);
      // (3) refill-end: counters landed exactly the topped-up downloads,
      // queue at 5+5, isRefilling off — and equal to a fresh status read.
      expect(refillEnd.isRefilling).toBe(false);
      expect(refillEnd.downloadsToday).toBe(before.downloadsToday + expectedDownloads);
      expect(refillEnd.rateLimitRemaining).toBe(before.rateLimitRemaining - expectedDownloads);
      expect(refillEnd.cachedBytes).toBeGreaterThan(before.cachedBytes);
      expect(count(refillEnd.unusedQueue, 'landscape')).toBe(5);
      expect(count(refillEnd.unusedQueue, 'portrait')).toBe(5);
      expect(refillEnd).toEqual(status());
    }
    // DISABLED removal: exactly ONE emit (the post-delete status), with
    // counters/queue identical to before and the album title gone.
    {
      const events: Array<[string, unknown]> = [];
      const backend = createMockBackend((e, p) => events.push([e, p]), () => {});
      backend.handle('photo_toggle_album', { albumSlug: 'bald-mountain-11-1', enabled: false });
      const status = () => backend.handle('photo_get_status') as StatusPayload;
      const before = structuredClone(status());
      const eventsBefore = events.length;
      backend.handle('photo_remove_album', { albumSlug: 'bald-mountain-11-1' });
      const emitted = events.slice(eventsBefore);
      expect(emitted.map(([name]) => name)).toEqual(['photo-queue://updated']);
      const only = emitted[0][1] as StatusPayload;
      expect(only.isRefilling).toBe(false);
      expect(only.downloadsToday).toBe(before.downloadsToday);
      expect(only.rateLimitRemaining).toBe(before.rateLimitRemaining);
      expect(only.cachedBytes).toBe(before.cachedBytes);
      expect(only.unusedQueue.map((p) => [p.width, p.height])).toEqual(before.unusedQueue.map((p) => [p.width, p.height]));
    }
  });

  it('round-44 #91: photo_remove_album/photo_toggle_album URL-form positives — canonical slug resolution for URL/padded/uppercase spellings, canonical slug in the not-saved error', () => {
    const albumsOf = (backend: ReturnType<typeof createMockBackend>) =>
      backend.handle('photo_list_albums') as Array<{ albumSlug: string; isEnabled: boolean }>;
    const urlForms = [
      'https://iantruongphotography.com/album/bald-mountain-11-1',
      '  https://IANTRUONGPHOTOGRAPHY.COM/ALBUM/Bald-Mountain-11-1/  ',
      'https://iantruongphotography.com/album/bald-mountain-11-1/?ref=test',
      'BALD-MOUNTAIN-11-1',
    ];
    for (const form of urlForms) {
      const backend = createMockBackend(() => {}, () => {});
      expect(albumsOf(backend).find((a) => a.albumSlug === 'bald-mountain-11-1')?.isEnabled, form).toBe(true);
      expect(backend.handle('photo_toggle_album', { albumSlug: form, enabled: false }), form).toBeNull();
      expect(albumsOf(backend).find((a) => a.albumSlug === 'bald-mountain-11-1')?.isEnabled, form).toBe(false);
      expect(backend.handle('photo_toggle_album', { albumSlug: form, enabled: true }), form).toBeNull();
      expect(albumsOf(backend).find((a) => a.albumSlug === 'bald-mountain-11-1')?.isEnabled, form).toBe(true);
      expect(backend.handle('photo_remove_album', { albumSlug: form }), form).toBeNull();
      expect(albumsOf(backend).map((a) => a.albumSlug), form).not.toContain('bald-mountain-11-1');
    }
    // Not-saved errors name the CANONICAL slug, whatever the spelling.
    const backend = createMockBackend(() => {}, () => {});
    expect(() => backend.handle('photo_remove_album', { albumSlug: 'HTTPS://IANTRUONGPHOTOGRAPHY.COM/album/Cape-Horn-11-7/' }))
      .toThrow(`Album 'cape-horn-11-7' is not saved`);
    expect(() => backend.handle('photo_toggle_album', { albumSlug: 'https://iantruongphotography.com/album/Cape-Horn-11-7', enabled: true }))
      .toThrow(`Album 'cape-horn-11-7' is not saved`);
  });

  it('round-43 #91: monitor_update_property validation — key bounds/types, value bounds/types, unknown wallpaper, precedence', () => {
    const backend = createMockBackend(() => {}, () => {});
    const scene = 'workshop:2841928371';
    const props = () => (backend.handle('library_list_wallpapers') as Array<{ wallpaperId: string; userProperties: Record<string, unknown> }>)
      .find((w) => w.wallpaperId === scene)!.userProperties;
    const before = structuredClone(props());
    const update = (args: Record<string, unknown>) => backend.handle('monitor_update_property', args);
    // Invalid keys: blank (incl. Rust-whitespace-only), >128 code
    // points (astral counts once but 129 is still over), non-strings.
    for (const badKey of ['', '   ', '\t', 'x'.repeat(129), '\u{1F600}'.repeat(129), 123, null, true, {}, []]) {
      expect(() => update({ wallpaperId: scene, propKey: badKey, propValue: 1 }), String(badKey).slice(0, 24))
        .toThrow(/Property key must be 1-128/);
      expect(props(), String(badKey).slice(0, 24)).toEqual(before);
    }
    // Invalid values: >4096-code-point string, non-finite numbers,
    // numbers beyond the f32 range, and non-scalar types.
    for (const badValue of [
      'x'.repeat(4097),
      '\u{1F600}'.repeat(4097),
      Number.NaN,
      Number.POSITIVE_INFINITY,
      Number.NEGATIVE_INFINITY,
      3.5e38,
      -3.5e38,
      {},
      [],
      null,
      undefined,
    ]) {
      expect(() => update({ wallpaperId: scene, propKey: 'rain_speed', propValue: badValue as never }), String(badValue).slice(0, 24))
        .toThrow(/Property value/);
      expect(props(), String(badValue).slice(0, 24)).toEqual(before);
    }
    // Unknown wallpaper (valid key+value): the library error.
    expect(() => update({ wallpaperId: 'workshop:9999999999', propKey: 'rain_speed', propValue: 1 }))
      .toThrow(/not in the library/);
    expect(props()).toEqual(before);
    // Precedence: key validation runs BEFORE the wallpaper lookup.
    expect(() => update({ wallpaperId: 'workshop:9999999999', propKey: '', propValue: 1 }))
      .toThrow(/Property key must be 1-128/);
    expect(() => update({ wallpaperId: 'workshop:9999999999', propKey: 'rain_speed', propValue: null }))
      .toThrow(/Property value/);
    // Boundary-valid writes land: 128-code-point key stored TRIMMED,
    // 4096-char string, f32::MAX number, boolean.
    const key128 = 'k'.repeat(128);
    update({ wallpaperId: scene, propKey: `  ${key128}  `, propValue: 'v'.repeat(4096) });
    expect(props()[key128]).toBe('v'.repeat(4096));
    update({ wallpaperId: scene, propKey: 'wx_max', propValue: 3.4028234663852886e38 });
    expect(props().wx_max).toBe(3.4028234663852886e38);
    update({ wallpaperId: scene, propKey: 'wx_bool', propValue: false });
    expect(props().wx_bool).toBe(false);
    // Round-44 #91: Rust-trim legs for THIS handler — U+0085 (NEL) IS
    // Rust whitespace (trimmed), U+FEFF is NOT (kept verbatim); JS
    // trim() does the exact opposite on both, so a JS-trim mirror
    // fails every leg below.
    update({ wallpaperId: scene, propKey: '\u0085nel_key\u0085', propValue: 'nel-value' });
    expect(props().nel_key, 'NEL-padded key stored trimmed').toBe('nel-value');
    expect(Object.hasOwn(props(), '\u0085nel_key\u0085')).toBe(false);
    update({ wallpaperId: scene, propKey: '\ufefffeff_key', propValue: 'feff-value' });
    expect(props()['\ufefffeff_key'], 'FEFF-padded key stored verbatim').toBe('feff-value');
    expect(props().feff_key, 'FEFF must not be trimmed into the bare key').toBeUndefined();
    // FEFF-only key is one Rust character (valid, stored verbatim);
    // a NEL-only key trims to blank and rejects.
    update({ wallpaperId: scene, propKey: '\ufeff', propValue: 'feff-only' });
    expect(props()['\ufeff']).toBe('feff-only');
    expect(() => update({ wallpaperId: scene, propKey: '\u0085', propValue: 1 }))
      .toThrow(/Property key must be 1-128/);
    // Mixed edges: NEL trims at both ends, the FEFF inside survives.
    update({ wallpaperId: scene, propKey: '\u0085\ufeffmix\u0085', propValue: 'mix-value' });
    expect(props()['\ufeffmix'], 'NEL trimmed, FEFF retained').toBe('mix-value');
    // Round-44 #91: astral EXACT-bound valid legs — 128 code points is
    // a valid key and 4096 code points a valid string value even
    // though their UTF-16 lengths are 256/8192 (a `.length`-based
    // mirror would wrongly reject both). The over-bound astral twins
    // (129/4097) already reject above.
    const astralKey = '\u{1F600}'.repeat(128);
    expect([...astralKey].length).toBe(128);
    expect(astralKey.length).toBe(256);
    update({ wallpaperId: scene, propKey: astralKey, propValue: 'astral-key-value' });
    expect(props()[astralKey]).toBe('astral-key-value');
    const astralValue = '\u{1F600}'.repeat(4096);
    expect([...astralValue].length).toBe(4096);
    expect(astralValue.length).toBe(8192);
    update({ wallpaperId: scene, propKey: 'astral_value_key', propValue: astralValue });
    expect(props().astral_value_key).toBe(astralValue);
    // Astral key at the exact bound, NEL-padded: trims to 128cp, valid.
    update({ wallpaperId: scene, propKey: `\u0085${astralKey}\u0085`, propValue: 'padded-astral' });
    expect(props()[astralKey]).toBe('padded-astral');
  });

  it('round-43 #91: playlist_export >5MiB cap — exactly 5MiB passes, one byte over (and multibyte overruns) reject with the byte count', () => {
    const backend = createMockBackend(() => {}, () => {});
    const withPad = (pad: string) => JSON.stringify({ format: 'truongpaper-playlists', version: 1, playlists: [{ name: pad }] });
    const CAP = 5 * 1024 * 1024;
    const overhead = new TextEncoder().encode(withPad('')).length;
    const exactContents = withPad('x'.repeat(CAP - overhead));
    expect(new TextEncoder().encode(exactContents).length).toBe(CAP);
    expect(backend.handle('playlist_export', { path: '/tmp/playlists.json', contents: exactContents })).toBeNull();
    // One byte over the cap rejects, naming the exact byte count.
    const overContents = withPad('x'.repeat(CAP - overhead + 1));
    expect(new TextEncoder().encode(overContents).length).toBe(CAP + 1);
    expect(() => backend.handle('playlist_export', { path: '/tmp/playlists.json', contents: overContents }))
      .toThrow(`Playlist export is larger than 5 MB (${CAP + 1} bytes)`);
    // The cap counts UTF-8 BYTES, not code units: a 2-byte-char pad at
    // the char-count boundary is byte-over even where a length-based
    // check would pass it.
    const multibyte = withPad('é'.repeat(CAP - overhead));
    const multibyteBytes = new TextEncoder().encode(multibyte).length;
    expect(multibyteBytes).toBeGreaterThan(CAP);
    expect(() => backend.handle('playlist_export', { path: '/tmp/playlists.json', contents: multibyte }))
      .toThrow(`(${multibyteBytes} bytes)`);
  });
});

describe('round-45 #91 save-return mutation + relist legs', () => {
  const NEON = 'workshop:2841928371';
  it('preset save-return: mutating the returned preset (name/properties/adjustments) does not poison the stored row (relist clean)', () => {
    const backend = createMockBackend(() => {}, () => {});
    const saved = backend.handle('wallpaper_save_preset', { wallpaperId: NEON, presetName: 'Mut45' }) as {
      presetId: string; name: string; properties: Record<string, unknown>; adjustments: Record<string, unknown>;
    };
    const snapshot = structuredClone(saved);
    saved.name = 'MUTATED-NAME';
    saved.properties.injected45 = 'MUTATED';
    saved.adjustments.volume = 0.31337;
    const relisted = (backend.handle('wallpaper_list_presets') as Record<string, Array<Record<string, unknown>>>)[NEON]
      .find((p) => p.presetId === snapshot.presetId);
    expect(relisted).toEqual(snapshot);
  });

  it('playlist save-return: mutating the returned playlist (name/items/interval) does not poison the stored row (relist clean)', () => {
    const backend = createMockBackend(() => {}, () => {});
    const saved = backend.handle('playlist_save', {
      playlist: { playlistId: 'mut45-pl', name: 'Mut45 PL', mode: 'mixed', intervalSeconds: 60, items: [{ kind: 'workshop', wallpaperId: NEON }] },
    }) as { playlistId: string; name: string; intervalSeconds: number; items: Array<Record<string, unknown>> };
    const snapshot = structuredClone(saved);
    saved.name = 'MUTATED-PL';
    saved.intervalSeconds = 999;
    saved.items.push({ kind: 'photo_api_draw' });
    (saved.items[0] as Record<string, unknown>).wallpaperId = 'workshop:mutated';
    const relisted = (backend.handle('playlist_list') as Array<Record<string, unknown>>)
      .find((p) => p.playlistId === snapshot.playlistId);
    expect(relisted).toEqual(snapshot);
  });

  it('album add-return: mutating the returned album (name/enabled/count) does not poison the stored row (relist clean)', () => {
    const backend = createMockBackend(() => {}, () => {});
    const saved = backend.handle('photo_add_album', { urlOrSlug: 'cape-horn-11-7' }) as {
      albumSlug: string; displayName: string; isEnabled: boolean; imageCount: unknown;
    };
    const snapshot = structuredClone(saved);
    saved.displayName = 'MUTATED-ALBUM';
    saved.isEnabled = false;
    saved.imageCount = 99999;
    const relisted = (backend.handle('photo_list_albums') as Array<Record<string, unknown>>)
      .find((a) => a.albumSlug === snapshot.albumSlug);
    expect(relisted).toEqual(snapshot);
  });
});

describe('round-45 #91 wallpaper://changed payload clone — other emit sites', () => {
  const NEON = 'workshop:2841928371';
  const changedPayloads = (events: Array<[string, unknown]>) =>
    events.filter(([e]) => e === 'wallpaper://changed').map(([, p]) => p as {
      monitorId: string; source: Record<string, unknown>;
      currentItem: (Record<string, unknown> & { userProperties?: Record<string, unknown>; adjustments?: Record<string, unknown> }) | null;
    });
  it('monitor_apply workshop emit: mutating payload currentItem/source does not poison library or monitors', () => {
    const events: Array<[string, unknown]> = [];
    const backend = createMockBackend((e, p) => events.push([e, p]), () => {});
    backend.handle('monitor_apply_wallpaper', { monitorId: 'DISPLAY-1', source: { kind: 'workshop', wallpaperId: NEON } });
    const payload = changedPayloads(events).at(-1)!;
    expect(payload.currentItem?.wallpaperId).toBe(NEON);
    const libSnapshot = structuredClone(backend.handle('library_list_wallpapers'));
    const monSnapshot = structuredClone(backend.handle('monitors_list'));
    payload.currentItem!.userProperties!.injected45 = 'MUTATED';
    payload.currentItem!.adjustments!.volume = 0.4242;
    payload.currentItem!.title = 'MUTATED TITLE';
    payload.source.kind = 'MUTATED-KIND';
    payload.source.wallpaperId = 'workshop:mutated';
    expect(backend.handle('library_list_wallpapers')).toEqual(libSnapshot);
    expect(backend.handle('monitors_list')).toEqual(monSnapshot);
  });

  it('playlist apply emit: mutating the changed payload does not poison library, monitors, or the stored playlist', () => {
    const events: Array<[string, unknown]> = [];
    const backend = createMockBackend((e, p) => events.push([e, p]), () => {});
    backend.handle('playlist_save', {
      playlist: { playlistId: 'chg45-pl', name: 'Chg45', mode: 'mixed', intervalSeconds: 60, items: [{ kind: 'workshop', wallpaperId: NEON }] },
    });
    const before = events.length;
    backend.handle('monitor_apply_wallpaper', { monitorId: 'DISPLAY-1', source: { kind: 'playlist', playlistId: 'chg45-pl' } });
    const payload = changedPayloads(events.slice(before)).at(-1)!;
    expect(payload).toBeTruthy();
    expect(payload.currentItem?.wallpaperId).toBe(NEON);
    const libSnapshot = structuredClone(backend.handle('library_list_wallpapers'));
    const monSnapshot = structuredClone(backend.handle('monitors_list'));
    const plSnapshot = structuredClone(backend.handle('playlist_list'));
    payload.currentItem!.userProperties!.injected45 = 'MUTATED';
    payload.currentItem!.adjustments!.fitMode = 'MUTATED-FIT';
    payload.source.kind = 'MUTATED-KIND';
    delete payload.source.playlistId;
    expect(backend.handle('library_list_wallpapers')).toEqual(libSnapshot);
    expect(backend.handle('monitors_list')).toEqual(monSnapshot);
    expect(backend.handle('playlist_list')).toEqual(plSnapshot);
  });

  it('none/photo_api apply emit: mutating the changed payload source does not poison monitors', () => {
    const events: Array<[string, unknown]> = [];
    const backend = createMockBackend((e, p) => events.push([e, p]), () => {});
    backend.handle('monitor_apply_wallpaper', { monitorId: 'DISPLAY-1', source: { kind: 'none' } });
    const payload = changedPayloads(events).at(-1)!;
    expect(payload.source.kind).toBe('none');
    expect(payload.currentItem).toBeNull();
    const monSnapshot = structuredClone(backend.handle('monitors_list'));
    payload.source.kind = 'MUTATED-KIND';
    expect(backend.handle('monitors_list')).toEqual(monSnapshot);
  });
});

describe('round-46 #91 wallpaper://changed payload clone — remaining emit sites + sync/tray pins', () => {
  const changedPayloads = (events: Array<[string, unknown]>) =>
    events.filter(([e]) => e === 'wallpaper://changed').map(([, p]) => p as {
      monitorId: string; source: Record<string, unknown>;
      currentItem: (Record<string, unknown>) | null;
    });
  const statusOf = (backend: ReturnType<typeof createMockBackend>) =>
    backend.handle('photo_get_status') as {
      currentPhotoByMonitor: Record<string, Record<string, unknown> | null>;
      favoritePhotos: Array<Record<string, unknown>>;
    };

  it('photo_api apply emit: mutating payload currentItem/source does not poison status or monitors (fall-through reuse, same photo)', () => {
    const events: Array<[string, unknown]> = [];
    const backend = createMockBackend((e, p) => events.push([e, p]), () => {});
    const beforeId = statusOf(backend).currentPhotoByMonitor['DISPLAY-1']!.id;
    backend.handle('monitor_apply_wallpaper', { monitorId: 'DISPLAY-1', source: { kind: 'photo_api' } });
    const payload = changedPayloads(events).at(-1)!;
    // Fall-through leg: the already-current photo is re-emitted, not redrawn.
    expect(payload.currentItem?.id).toBe(beforeId);
    const statusSnapshot = structuredClone(statusOf(backend));
    const monSnapshot = structuredClone(backend.handle('monitors_list'));
    payload.currentItem!.id = 'MUTATED-PAYLOAD-ID';
    payload.currentItem!.albumSlug = 'mutated-album-46';
    payload.currentItem!.filePath = '/mutated/path46.jpg';
    payload.source.kind = 'MUTATED-KIND';
    expect(statusOf(backend)).toEqual(statusSnapshot);
    expect(backend.handle('monitors_list')).toEqual(monSnapshot);
  });

  it('favorite apply emit: mutating payload currentItem/source does not poison status (favorites/current) or monitors', () => {
    const events: Array<[string, unknown]> = [];
    const backend = createMockBackend((e, p) => events.push([e, p]), () => {});
    const favoriteId = statusOf(backend).favoritePhotos[0].id as string;
    backend.handle('photo_rotate_next', { monitorId: 'DISPLAY-1' }); // pool the favorite so it can apply cleanly
    const before = events.length;
    backend.handle('photo_apply_favorite', { monitorId: 'DISPLAY-1', photoId: favoriteId });
    const payload = changedPayloads(events.slice(before)).at(-1)!;
    expect(payload).toBeTruthy();
    expect(payload.currentItem?.id).toBe(favoriteId);
    const statusSnapshot = structuredClone(statusOf(backend));
    const monSnapshot = structuredClone(backend.handle('monitors_list'));
    payload.currentItem!.id = 'MUTATED-FAV-PAYLOAD-ID';
    payload.currentItem!.albumSlug = 'mutated-fav-album-46';
    payload.currentItem!.filePath = '/mutated/fav46.jpg';
    payload.source.kind = 'MUTATED-KIND';
    expect(statusOf(backend)).toEqual(statusSnapshot);
    expect(backend.handle('monitors_list')).toEqual(monSnapshot);
  });

  it('playlist-photo reuse emit: mutating payload currentItem/source does not poison status, monitors, or the stored playlist', () => {
    const events: Array<[string, unknown]> = [];
    const backend = createMockBackend((e, p) => events.push([e, p]), () => {});
    const beforeId = statusOf(backend).currentPhotoByMonitor['DISPLAY-1']!.id;
    backend.handle('playlist_save', {
      playlist: { playlistId: 'chg46-photo-pl', name: 'Chg46 Photo', mode: 'photos_only', intervalSeconds: 60, items: [{ kind: 'photo_api_draw' }] },
    });
    const before = events.length;
    backend.handle('monitor_apply_wallpaper', { monitorId: 'DISPLAY-1', source: { kind: 'playlist', playlistId: 'chg46-photo-pl' } });
    const payload = changedPayloads(events.slice(before)).at(-1)!;
    expect(payload).toBeTruthy();
    // Reuse leg: the on-screen photo becomes the playlist runtime unchanged.
    expect(payload.currentItem?.id).toBe(beforeId);
    expect(payload.source).toEqual({ kind: 'playlist', playlistId: 'chg46-photo-pl' });
    const statusSnapshot = structuredClone(statusOf(backend));
    const monSnapshot = structuredClone(backend.handle('monitors_list'));
    const plSnapshot = structuredClone(backend.handle('playlist_list'));
    payload.currentItem!.id = 'MUTATED-PL-PAYLOAD-ID';
    payload.currentItem!.albumSlug = 'mutated-pl-album-46';
    payload.currentItem!.filePath = '/mutated/pl46.jpg';
    payload.source.kind = 'MUTATED-KIND';
    delete payload.source.playlistId;
    expect(statusOf(backend)).toEqual(statusSnapshot);
    expect(backend.handle('monitors_list')).toEqual(monSnapshot);
    expect(backend.handle('playlist_list')).toEqual(plSnapshot);
  });

  it('blacklist fallback emit: with no replacement drawable, mutating the null-current changed payload source does not poison monitors/status', () => {
    const events: Array<[string, unknown]> = [];
    const backend = createMockBackend((e, p) => events.push([e, p]), () => {});
    const status = () => statusOf(backend) as ReturnType<typeof statusOf> & { unusedQueue: Array<{ id: string }> };
    // Albums-filter matching nothing + no favorites: a blacklist skip draw
    // cannot refill, reuse, or fall back to any photo.
    for (const album of backend.handle('photo_list_albums') as Array<{ albumSlug: string; isEnabled: boolean }>) {
      if (album.isEnabled) backend.handle('photo_toggle_album', { albumSlug: album.albumSlug, enabled: false });
    }
    for (const fav of [...status().favoritePhotos]) {
      backend.handle('photo_set_favorite', { photoId: fav.id as string, favorite: false });
    }
    backend.handle('photo_set_filter', { mode: 'albums', featuredOnly: false });
    const onScreenId = status().currentPhotoByMonitor['DISPLAY-1']!.id as string;
    const before = events.length;
    backend.handle('photo_blacklist_and_skip', { photoId: onScreenId });
    const payload = changedPayloads(events.slice(before)).at(-1)!;
    expect(payload).toBeTruthy();
    expect(payload.currentItem).toBeNull();
    expect(status().currentPhotoByMonitor['DISPLAY-1']).toBeNull();
    const monSnapshot = structuredClone(backend.handle('monitors_list'));
    const statusSnapshot = structuredClone(status());
    payload.source.kind = 'MUTATED-KIND';
    (payload.source as Record<string, unknown>).playlistId = 'mutated-pl-46';
    expect(backend.handle('monitors_list')).toEqual(monSnapshot);
    expect(status()).toEqual(statusSnapshot);
  });

  it('steam_sync_local_folders return pin: equals the library list, clone-isolated; tray_is_reopenable returns strict true', () => {
    const backend = createMockBackend(() => {}, () => {});
    const synced = backend.handle('steam_sync_local_folders') as Array<Record<string, unknown>>;
    const listed = backend.handle('library_list_wallpapers') as Array<Record<string, unknown>>;
    expect(Array.isArray(synced)).toBe(true);
    expect(synced.length).toBeGreaterThan(0);
    expect(synced).toEqual(listed);
    // Clone isolation: mutating the sync result must not poison the library.
    const snapshot = structuredClone(listed);
    (synced[0] as { title?: unknown }).title = 'MUTATED-SYNC-TITLE';
    expect(backend.handle('library_list_wallpapers')).toEqual(snapshot);
    expect(backend.handle('steam_sync_local_folders')).toEqual(snapshot);
    // tray_is_reopenable: the mock's transport pin is the literal `true`
    // (WindowControls hide-vs-quit reads it as a strict boolean).
    expect(backend.handle('tray_is_reopenable')).toBe(true);
    expect(typeof backend.handle('tray_is_reopenable')).toBe('boolean');
  });
});

describe('round-45 #91 padded NEL-resolve / FEFF-no-resolve — findWallpaper callers matrix', () => {
  const NEON = 'workshop:2841928371';
  const ADJ = { volume: 0.2, muted: false, audioSensitivity: 1, playbackSpeed: 1, fitMode: 'fill', zoom: 1, offsetX: 0, offsetY: 0, brightness: 0, contrast: 1, saturation: 1, hueShift: 0 };
  const nel = (id: string) => `\u0085${id}\u0085`;
  const feff = (id: string) => `\uFEFF${id}\uFEFF`;
  const libraryRow = (backend: ReturnType<typeof createMockBackend>, id: string) =>
    (backend.handle('library_list_wallpapers') as Array<{ wallpaperId: string; isFavorite?: boolean; userProperties: Record<string, unknown>; adjustments: Record<string, unknown> }>)
      .find((w) => w.wallpaperId === id);

  it('delete: NEL-padded id deletes the canonical row (+presets cascade); FEFF-padded throws and the row survives', () => {
    const ok = createMockBackend(() => {}, () => {});
    ok.handle('wallpaper_save_preset', { wallpaperId: NEON, presetName: 'Cascade45' });
    expect(ok.handle('library_delete_wallpaper', { wallpaperId: nel(NEON) })).toBeNull();
    expect(libraryRow(ok, NEON)).toBeUndefined();
    expect((ok.handle('wallpaper_list_presets') as Record<string, unknown[]>)[NEON]).toBeUndefined();
    const refused = createMockBackend(() => {}, () => {});
    expect(() => refused.handle('library_delete_wallpaper', { wallpaperId: feff(NEON) })).toThrow(/not in the library/);
    expect(libraryRow(refused, NEON)).toBeTruthy();
  });

  it('favorite: NEL-padded sets AND clears the canonical row; FEFF-padded favorite throws, FEFF-padded unfavorite is a no-op leaving the flag set', () => {
    const backend = createMockBackend(() => {}, () => {});
    expect(backend.handle('library_set_favorite', { wallpaperId: nel(NEON), favorite: true })).toBeNull();
    expect(libraryRow(backend, NEON)?.isFavorite).toBe(true);
    expect(backend.handle('library_set_favorite', { wallpaperId: nel(NEON), favorite: false })).toBeNull();
    expect(libraryRow(backend, NEON)?.isFavorite).toBeFalsy();
    backend.handle('library_set_favorite', { wallpaperId: NEON, favorite: true });
    expect(() => backend.handle('library_set_favorite', { wallpaperId: feff(NEON), favorite: true })).toThrow(/not in the library/);
    // FEFF unfavorite resolves nothing: success-shaped no-op, flag stays set.
    expect(backend.handle('library_set_favorite', { wallpaperId: feff(NEON), favorite: false })).toBeNull();
    expect(libraryRow(backend, NEON)?.isFavorite).toBe(true);
  });

  it('preset save + apply: NEL-padded wallpaperId saves/applies on the canonical row; FEFF-padded refuses both', () => {
    const backend = createMockBackend(() => {}, () => {});
    const saved = backend.handle('wallpaper_save_preset', { wallpaperId: nel(NEON), presetName: 'Pad45' }) as { wallpaperId: string; presetId: string };
    expect(saved.wallpaperId).toBe(NEON);
    expect(() => backend.handle('wallpaper_save_preset', { wallpaperId: feff(NEON), presetName: 'Nope45' })).toThrow(/not in the library/);
    // Change a value, then apply under the NEL-padded spelling: preset wins.
    backend.handle('monitor_update_property', { wallpaperId: NEON, propKey: 'pad45_key', propValue: 'changed' });
    expect(backend.handle('wallpaper_apply_preset', { wallpaperId: nel(NEON), presetId: saved.presetId })).toBeNull();
    expect(libraryRow(backend, NEON)?.userProperties.pad45_key).toBeUndefined();
    expect(() => backend.handle('wallpaper_apply_preset', { wallpaperId: feff(NEON), presetId: saved.presetId })).toThrow(/not in the library/);
  });

  it('property + adjustments: NEL-padded lands on the canonical row; FEFF-padded throws for both writers', () => {
    const backend = createMockBackend(() => {}, () => {});
    expect(backend.handle('monitor_update_property', { wallpaperId: nel(NEON), propKey: 'pad45_prop', propValue: 'nel-value' })).toBeNull();
    expect(libraryRow(backend, NEON)?.userProperties.pad45_prop).toBe('nel-value');
    expect(() => backend.handle('monitor_update_property', { wallpaperId: feff(NEON), propKey: 'pad45_prop', propValue: 'feff-value' })).toThrow(/not in the library/);
    expect(libraryRow(backend, NEON)?.userProperties.pad45_prop).toBe('nel-value');
    expect(backend.handle('monitor_update_adjustments', { wallpaperId: nel(NEON), adjustments: { ...ADJ, volume: 0.45 } })).toBeNull();
    expect(libraryRow(backend, NEON)?.adjustments.volume).toBeCloseTo(0.45);
    expect(() => backend.handle('monitor_update_adjustments', { wallpaperId: feff(NEON), adjustments: { ...ADJ, volume: 0.99 } })).toThrow(/not in the library/);
    expect(libraryRow(backend, NEON)?.adjustments.volume).toBeCloseTo(0.45);
  });

  it('workshop apply: NEL-padded source id applies and persists the CANONICAL source; FEFF-padded throws, monitor untouched', () => {
    const backend = createMockBackend(() => {}, () => {});
    expect(backend.handle('monitor_apply_wallpaper', { monitorId: 'DISPLAY-1', source: { kind: 'workshop', wallpaperId: nel(NEON) } })).toBeNull();
    const monitors = backend.handle('monitors_list') as Array<{ monitorId: string; activeSource: { kind: string; wallpaperId?: string }; activeWallpaperId: string | null }>;
    const d1 = monitors.find((m) => m.monitorId === 'DISPLAY-1')!;
    expect(d1.activeSource).toEqual({ kind: 'workshop', wallpaperId: NEON });
    expect(d1.activeWallpaperId).toBe(NEON);
    const before = structuredClone(monitors);
    expect(() => backend.handle('monitor_apply_wallpaper', { monitorId: 'DISPLAY-1', source: { kind: 'workshop', wallpaperId: feff(NEON) } })).toThrow(/not in the library/);
    expect(backend.handle('monitors_list')).toEqual(before);
  });
});

describe('round-47 #91 changed-emit clone — fallback/empty/forced-next/delete sites + fresh-draw sites', () => {
  const changedPayloads = (events: Array<[string, unknown]>) =>
    events.filter(([e]) => e === 'wallpaper://changed').map(([, p]) => p as {
      monitorId: string; source: Record<string, unknown>;
      currentItem: (Record<string, unknown>) | null;
    });
  const statusOf = (backend: ReturnType<typeof createMockBackend>) =>
    backend.handle('photo_get_status') as {
      currentPhotoByMonitor: Record<string, Record<string, unknown> | null>;
      favoritePhotos: Array<Record<string, unknown>>;
      unusedQueue: Array<Record<string, unknown>>;
    };
  const currentOf = (backend: ReturnType<typeof createMockBackend>, monitorId = 'DISPLAY-1') =>
    statusOf(backend).currentPhotoByMonitor[monitorId];
  // No-drawable recipe (R46 blacklist leg): albums filter with no enabled
  // album + no favorites — refill/rotate cannot draw any photo.
  const makeNoDrawable = (backend: ReturnType<typeof createMockBackend>) => {
    for (const album of backend.handle('photo_list_albums') as Array<{ albumSlug: string; isEnabled: boolean }>) {
      if (album.isEnabled) backend.handle('photo_toggle_album', { albumSlug: album.albumSlug, enabled: false });
    }
    for (const fav of [...statusOf(backend).favoritePhotos]) {
      backend.handle('photo_set_favorite', { photoId: fav.id as string, favorite: false });
    }
    backend.handle('photo_set_filter', { mode: 'albums', featuredOnly: false });
  };
  // Rotate DISPLAY-1 until its current photo is PORTRAIT (mismatched with
  // the landscape display under the default skipMismatchedOrientation):
  // skipping must be OFF for a portrait to draw at all, then restored ON
  // so the mismatch is live for the fallback under test.
  const rotateToPortrait = (backend: ReturnType<typeof createMockBackend>): { id: string; width: number; height: number } => {
    backend.handle('settings_update', { settings: { skipMismatchedOrientation: false } });
    try {
      for (let i = 0; i < 12; i += 1) {
        const cur = currentOf(backend) as { id: string; width: number; height: number } | null;
        if (cur && cur.height > cur.width) return cur;
        backend.handle('photo_rotate_next', { monitorId: 'DISPLAY-1' });
      }
      throw new Error('no portrait drawn within 12 rotations');
    } finally {
      backend.handle('settings_update', { settings: { skipMismatchedOrientation: true } });
    }
  };
  const assertCloneIsolated = (
    backend: ReturnType<typeof createMockBackend>,
    payload: ReturnType<typeof changedPayloads>[number],
    extraSnapshots: Array<() => unknown> = [],
  ) => {
    const statusSnapshot = structuredClone(statusOf(backend));
    const monSnapshot = structuredClone(backend.handle('monitors_list'));
    const extraBefore = extraSnapshots.map((fn) => structuredClone(fn()));
    if (payload.currentItem) {
      payload.currentItem.id = 'MUTATED-47-ID';
      payload.currentItem.albumSlug = 'mutated-album-47';
      payload.currentItem.filePath = '/mutated/path47.jpg';
    }
    payload.source.kind = 'MUTATED-KIND47';
    expect(statusOf(backend)).toEqual(statusSnapshot);
    expect(backend.handle('monitors_list')).toEqual(monSnapshot);
    extraSnapshots.forEach((fn, i) => expect(fn()).toEqual(extraBefore[i]));
  };

  it('rotate fresh-draw emit (1672): mutating the drawn payload poisons neither status nor monitors', () => {
    const events: Array<[string, unknown]> = [];
    const backend = createMockBackend((e, p) => events.push([e, p]), () => {});
    const beforeId = currentOf(backend)!.id;
    const before = events.length;
    backend.handle('photo_rotate_next', { monitorId: 'DISPLAY-1' });
    const payload = changedPayloads(events.slice(before)).at(-1)!;
    expect(payload.currentItem?.id).not.toBe(beforeId); // fresh draw, not reuse
    expect(payload.currentItem?.id).toBe(currentOf(backend)!.id);
    const drawnId = currentOf(backend)!.id;
    assertCloneIsolated(backend, payload);
    expect(currentOf(backend)!.id).toBe(drawnId);
    expect(drawnId).not.toBe('MUTATED-47-ID');
  });

  it('playlist-photo ADVANCE fresh draw (rotate via showPlaylistItem): mutating payload poisons neither status nor the stored playlist', () => {
    const events: Array<[string, unknown]> = [];
    const backend = createMockBackend((e, p) => events.push([e, p]), () => {});
    backend.handle('playlist_save', {
      playlist: { playlistId: 'chg47-photo-pl', name: 'Chg47 Photo', mode: 'photos_only', intervalSeconds: 60, items: [{ kind: 'photo_api_draw' }, { kind: 'photo_api_draw' }] },
    });
    backend.handle('monitor_apply_wallpaper', { monitorId: 'DISPLAY-1', source: { kind: 'playlist', playlistId: 'chg47-photo-pl' } });
    const appliedId = currentOf(backend)!.id;
    const before = events.length;
    backend.handle('playback_next', { monitorId: 'DISPLAY-1' }); // advance: fresh draw
    const payload = changedPayloads(events.slice(before)).at(-1)!;
    expect(payload.source).toEqual({ kind: 'playlist', playlistId: 'chg47-photo-pl' });
    expect(payload.currentItem?.id).not.toBe(appliedId);
    expect(payload.currentItem?.id).toBe(currentOf(backend)!.id);
    assertCloneIsolated(backend, payload, [() => backend.handle('playlist_list')]);
  });

  it('blacklist drawable-replacement emit (rotate in blacklist_and_skip): mutating payload does not resurrect/mutate the replacement in status', () => {
    const events: Array<[string, unknown]> = [];
    const backend = createMockBackend((e, p) => events.push([e, p]), () => {});
    const onScreenId = currentOf(backend)!.id as string;
    const before = events.length;
    backend.handle('photo_blacklist_and_skip', { photoId: onScreenId });
    const payload = changedPayloads(events.slice(before)).at(-1)!;
    expect(payload.currentItem).not.toBeNull();
    expect(payload.currentItem!.id).not.toBe(onScreenId); // a replacement was drawn
    expect(payload.currentItem!.id).toBe(currentOf(backend)!.id);
    assertCloneIsolated(backend, payload);
  });

  it('drawPhotoForMonitor FALLBACK emit (playlist re-apply, mismatched current + no drawable): mutating payload poisons neither status, monitors, nor playlist', () => {
    const events: Array<[string, unknown]> = [];
    const backend = createMockBackend((e, p) => events.push([e, p]), () => {});
    const portrait = rotateToPortrait(backend);
    backend.handle('playlist_save', {
      playlist: { playlistId: 'chg47-fb-pl', name: 'Chg47 Fallback', mode: 'photos_only', intervalSeconds: 60, items: [{ kind: 'photo_api_draw' }] },
    });
    makeNoDrawable(backend);
    const before = events.length;
    backend.handle('monitor_apply_wallpaper', { monitorId: 'DISPLAY-1', source: { kind: 'playlist', playlistId: 'chg47-fb-pl' } });
    const payload = changedPayloads(events.slice(before)).at(-1)!;
    expect(payload).toBeTruthy();
    // Fallback re-shows the mismatched current photo (any orientation).
    expect(payload.currentItem?.id).toBe(portrait.id);
    expect(payload.source).toEqual({ kind: 'playlist', playlistId: 'chg47-fb-pl' });
    assertCloneIsolated(backend, payload, [() => backend.handle('playlist_list')]);
  });

  it('drawPhotoForMonitor EMPTY emit (playlist re-apply, no current + no drawable): null-current payload source mutation poisons neither monitors nor playlist', () => {
    const events: Array<[string, unknown]> = [];
    const backend = createMockBackend((e, p) => events.push([e, p]), () => {});
    backend.handle('playlist_save', {
      playlist: { playlistId: 'chg47-empty-pl', name: 'Chg47 Empty', mode: 'photos_only', intervalSeconds: 60, items: [{ kind: 'photo_api_draw' }] },
    });
    // Clear DISPLAY-1's current photo (none apply), then make drawing impossible.
    backend.handle('monitor_apply_wallpaper', { monitorId: 'DISPLAY-1', source: { kind: 'none' } });
    expect(currentOf(backend)).toBeNull();
    makeNoDrawable(backend);
    const before = events.length;
    backend.handle('monitor_apply_wallpaper', { monitorId: 'DISPLAY-1', source: { kind: 'playlist', playlistId: 'chg47-empty-pl' } });
    const payload = changedPayloads(events.slice(before)).at(-1)!;
    expect(payload).toBeTruthy();
    expect(payload.currentItem).toBeNull(); // empty Photo{None} change
    expect(payload.source).toEqual({ kind: 'playlist', playlistId: 'chg47-empty-pl' });
    assertCloneIsolated(backend, payload, [() => backend.handle('playlist_list')]);
  });

  it('photo_api FALLBACK emit (apply, mismatched current + no drawable): mutating payload poisons neither status nor monitors', () => {
    const events: Array<[string, unknown]> = [];
    const backend = createMockBackend((e, p) => events.push([e, p]), () => {});
    const portrait = rotateToPortrait(backend);
    makeNoDrawable(backend);
    const before = events.length;
    backend.handle('monitor_apply_wallpaper', { monitorId: 'DISPLAY-1', source: { kind: 'photo_api' } });
    const payload = changedPayloads(events.slice(before)).at(-1)!;
    expect(payload).toBeTruthy();
    expect(payload.currentItem?.id).toBe(portrait.id); // current_any fallback re-show
    expect(payload.source).toEqual({ kind: 'photo_api' });
    assertCloneIsolated(backend, payload);
  });

  it('photo_api EMPTY emit (apply, no current + no drawable + no previous runtime): null-current payload source mutation poisons neither monitors nor status', () => {
    const events: Array<[string, unknown]> = [];
    const backend = createMockBackend((e, p) => events.push([e, p]), () => {});
    backend.handle('monitor_apply_wallpaper', { monitorId: 'DISPLAY-1', source: { kind: 'none' } });
    expect(currentOf(backend)).toBeNull();
    makeNoDrawable(backend);
    const before = events.length;
    backend.handle('monitor_apply_wallpaper', { monitorId: 'DISPLAY-1', source: { kind: 'photo_api' } });
    const payload = changedPayloads(events.slice(before)).at(-1)!;
    expect(payload).toBeTruthy();
    expect(payload.currentItem).toBeNull();
    expect(payload.source).toEqual({ kind: 'photo_api' });
    assertCloneIsolated(backend, payload);
  });

  it('playlist FORCED-NEXT fallback emit (advance draw fails, previous photo stands): mutating payload poisons neither status, monitors, nor playlist', () => {
    const events: Array<[string, unknown]> = [];
    const backend = createMockBackend((e, p) => events.push([e, p]), () => {});
    backend.handle('playlist_save', {
      playlist: { playlistId: 'chg47-next-pl', name: 'Chg47 Next', mode: 'photos_only', intervalSeconds: 60, items: [{ kind: 'photo_api_draw' }, { kind: 'photo_api_draw' }] },
    });
    backend.handle('monitor_apply_wallpaper', { monitorId: 'DISPLAY-1', source: { kind: 'playlist', playlistId: 'chg47-next-pl' } });
    const shownId = currentOf(backend)!.id as string;
    makeNoDrawable(backend);
    const before = events.length;
    // Forced Next never throws: the advance's draw fails silently and the
    // fallback emits the previous photo.
    expect(() => backend.handle('playback_next', { monitorId: 'DISPLAY-1' })).not.toThrow();
    const payload = changedPayloads(events.slice(before)).at(-1)!;
    expect(payload).toBeTruthy();
    expect(payload.currentItem?.id).toBe(shownId);
    expect(payload.source).toEqual({ kind: 'playlist', playlistId: 'chg47-next-pl' });
    assertCloneIsolated(backend, payload, [() => backend.handle('playlist_list')]);
  });

  it('playlist_delete fallback emit (delete refresh draw fails over mismatched current): mutating payload poisons neither status nor monitors (playlist gone)', () => {
    const events: Array<[string, unknown]> = [];
    const backend = createMockBackend((e, p) => events.push([e, p]), () => {});
    backend.handle('playlist_save', {
      playlist: { playlistId: 'chg47-del-pl', name: 'Chg47 Delete', mode: 'photos_only', intervalSeconds: 60, items: [{ kind: 'photo_api_draw' }] },
    });
    backend.handle('monitor_apply_wallpaper', { monitorId: 'DISPLAY-1', source: { kind: 'playlist', playlistId: 'chg47-del-pl' } });
    const portrait = rotateToPortrait(backend); // mismatched current under the playlist source
    makeNoDrawable(backend);
    const before = events.length;
    backend.handle('playlist_delete', { playlistId: 'chg47-del-pl' });
    const payload = changedPayloads(events.slice(before)).at(-1)!;
    expect(payload).toBeTruthy();
    expect(payload.currentItem?.id).toBe(portrait.id);
    expect(payload.source).toEqual({ kind: 'photo_api' }); // delete refresh falls back to Photos
    expect((backend.handle('playlist_list') as Array<{ playlistId: string }>).some((p) => p.playlistId === 'chg47-del-pl')).toBe(false);
    assertCloneIsolated(backend, payload);
  });

  it('steam_sync_local_folders + tray_is_reopenable return pins (post-mutation): sync equals the mutated library clone; tray is strict true', () => {
    const backend = createMockBackend(() => {}, () => {});
    const imported = backend.handle('library_import_local', { path: '/Users/me/Videos/sync47.mp4' }) as unknown as Record<string, unknown> | null;
    const synced = backend.handle('steam_sync_local_folders') as Array<Record<string, unknown>>;
    const listed = backend.handle('library_list_wallpapers') as Array<Record<string, unknown>>;
    expect(synced).toEqual(listed);
    expect(synced.length).toBe(listed.length);
    if (imported && typeof imported.wallpaperId === 'string') {
      expect(synced.some((w) => w.wallpaperId === imported.wallpaperId)).toBe(true);
    }
    const snapshot = structuredClone(listed);
    (synced[0] as { title?: unknown }).title = 'MUTATED-SYNC47-TITLE';
    expect(backend.handle('library_list_wallpapers')).toEqual(snapshot);
    expect(backend.handle('steam_sync_local_folders')).toEqual(snapshot);
    // Strict boolean identity survives unrelated backend mutations.
    backend.handle('playlist_delete', { playlistId: 'demo-playlist-1' });
    expect(backend.handle('tray_is_reopenable')).toBe(true);
    expect(backend.handle('tray_is_reopenable', {})).toBe(true);
  });
});

describe('round-48 #91 mockTauri legs (shell|open + verbatim trust)', () => {
  it('plugin:shell|open scope legs: http(s)/www/mailto/steam-CommunityFilePage shapes land (null); every off-scope shape rejects with the scoped-validation error', () => {
    const backend = createMockBackend(() => {}, () => {});
    const accepted = [
      'https://example.com/page?a=1',
      'http://example.com',
      'HTTPS://EXAMPLE.COM/X',
      'www.example.com/page',
      'Www.Example.Com',
      'mailto:someone@example.com',
      'MAILTO:someone@example.com',
      'steam://url/CommunityFilePage/2841928371',
      'STEAM://URL/COMMUNITYFILEPAGE/123456',
      'steam://url/communityfilepage/0002841928371',
    ];
    for (const path of accepted) {
      expect(backend.handle('plugin:shell|open', { path }), path).toBeNull();
    }
    const rejected = [
      'file:///etc/passwd',
      'javascript:alert(1)',
      'https://exa mple.com',
      'https://',
      'ftp://example.com/file',
      'steam://open/games',
      'steam://url/CommunityFilePage/abc',
      'steam://url/CommunityFilePage/123/extra',
      'steam://url/CommunityFilePage/',
      'mailto:not-an-email',
      'mailto:@example.com',
      '',
      '   ',
    ];
    for (const path of rejected) {
      expect(() => backend.handle('plugin:shell|open', { path }), JSON.stringify(path))
        .toThrow(/failed regex validation/);
    }
  });

  it('plugin:shell|open path/with validation legs: non-string/missing path rejects as must-be-string; known programs (any case) and null/absent land; unknown/non-string programs reject by name; `with` beats the openWith alias; inherited props are dropped by the own-only snapshot', () => {
    const backend = createMockBackend(() => {}, () => {});
    const ok = 'https://example.com/page';
    for (const args of [
      { path: 42 },
      { path: null },
      { path: ['https://example.com'] },
      { path: { toString: () => ok } },
      {},
    ]) {
      expect(() => backend.handle('plugin:shell|open', args), JSON.stringify(args))
        .toThrow(/path must be a string/);
    }
    // Known programs: exact, case-folded, the full fixed list shapes.
    for (const args of [
      { path: ok },
      { path: ok, with: undefined },
      { path: ok, with: null },
      { path: ok, with: 'firefox' },
      { path: ok, with: 'Firefox' },
      { path: ok, with: 'xdg-open' },
      { path: ok, with: 'google chrome' },
      { path: ok, openWith: 'chrome' },
      // `with` wins over the alias when both are present.
      { path: ok, with: 'firefox', openWith: 'bogus-program' },
    ]) {
      expect(backend.handle('plugin:shell|open', args), JSON.stringify(args)).toBeNull();
    }
    // Unknown / wrong-typed programs reject (serde fixed-list parity).
    expect(() => backend.handle('plugin:shell|open', { path: ok, with: 'evil-program' }))
      .toThrow(/unknown program evil-program/);
    expect(() => backend.handle('plugin:shell|open', { path: ok, with: 42 }))
      .toThrow(/unknown program \(number\)/);
    expect(() => backend.handle('plugin:shell|open', { path: ok, with: '' }))
      .toThrow(/unknown program/);
    expect(() => backend.handle('plugin:shell|open', { path: ok, openWith: 'bogus-program' }))
      .toThrow(/unknown program bogus-program/);
    // Prototype-inherited `with` never reaches the handler (own-only
    // snapshot in handle()): an inherited bogus program is ignored.
    const inherited: Record<string, unknown> = Object.create({ with: 'bogus-program' });
    inherited.path = ok;
    expect(backend.handle('plugin:shell|open', inherited)).toBeNull();
    // Scope is checked even with a valid program (validation order:
    // program list first, then the path scope regex).
    expect(() => backend.handle('plugin:shell|open', { path: 'file:///etc/passwd', with: 'firefox' }))
      .toThrow(/failed regex validation/);
  });

  it('verbatim trust cross-spelling legs: padded set reads trusted ONLY under the identical padded spelling (bare/other-padded miss); bare set reads trusted only bare; fingerprint lookup still trim-resolves', () => {
    const id = 'workshop:1100550912';
    // Padded write → verbatim reads.
    {
      const backend = createMockBackend(() => {}, () => {});
      const fp = backend.handle('application_fingerprint', { wallpaperId: id }) as string;
      const padded = `  ${id}  `;
      expect(backend.handle('application_set_trusted', { wallpaperId: padded, expectedFingerprint: fp })).toBeNull();
      expect(backend.handle('application_is_trusted', { wallpaperId: padded })).toBe(true);
      expect(backend.handle('application_is_trusted', { wallpaperId: id }), 'bare read after padded write misses').toBe(false);
      expect(backend.handle('application_is_trusted', { wallpaperId: `\t${id}` }), 'other padding misses').toBe(false);
      expect(backend.handle('application_is_trusted', { wallpaperId: `${id}\n` })).toBe(false);
      expect(backend.handle('application_is_trusted', { wallpaperId: ` ${id}` })).toBe(false);
      // The fingerprint LOOKUP still trim-resolves to the stored row.
      expect(backend.handle('application_fingerprint', { wallpaperId: id })).toBe(fp);
      expect(backend.handle('application_fingerprint', { wallpaperId: padded })).toBe(fp);
    }
    // Bare write → padded reads miss.
    {
      const backend = createMockBackend(() => {}, () => {});
      const fp = backend.handle('application_fingerprint', { wallpaperId: id }) as string;
      expect(backend.handle('application_set_trusted', { wallpaperId: id, expectedFingerprint: fp })).toBeNull();
      expect(backend.handle('application_is_trusted', { wallpaperId: id })).toBe(true);
      expect(backend.handle('application_is_trusted', { wallpaperId: `  ${id}  ` }), 'padded read after bare write misses').toBe(false);
      expect(backend.handle('application_is_trusted', { wallpaperId: `\u0085${id}\u0085` })).toBe(false);
    }
    // NEL-padded write → only the identical NEL spelling reads true.
    {
      const backend = createMockBackend(() => {}, () => {});
      const fp = backend.handle('application_fingerprint', { wallpaperId: id }) as string;
      const nel = `\u0085${id}\u0085`;
      expect(backend.handle('application_set_trusted', { wallpaperId: nel, expectedFingerprint: fp })).toBeNull();
      expect(backend.handle('application_is_trusted', { wallpaperId: nel })).toBe(true);
      expect(backend.handle('application_is_trusted', { wallpaperId: id })).toBe(false);
      expect(backend.handle('application_is_trusted', { wallpaperId: ` ${id} ` })).toBe(false);
    }
  });
});

describe('round-49 #91 mockTauri legs (playlist_save seq-form + svgThumb escape)', () => {
  it('playlist_save SEQ-form: full seq (playlist + items + transition) normalizes to map form and stores; truncated seq takes defaults; over-long/holey/empty-items seqs reject without storing', () => {
    const backend = createMockBackend(() => {}, () => {});
    // Full seq form: [id, name, mode, interval, items(seq), transition(seq)].
    const saved = backend.handle('playlist_save', {
      playlist: [
        'pl-seq49', 'Seq49', 'mixed', 120,
        [['workshop', ' workshop:2841928371 '], ['photo_api_draw']],
        ['crossfade', 1.5],
      ],
    }) as { playlistId: string; name: string; mode: string; intervalSeconds: number; items: unknown[]; transition: unknown };
    expect(saved.playlistId).toBe('pl-seq49');
    expect(saved.name).toBe('Seq49');
    expect(saved.mode).toBe('mixed');
    expect(saved.intervalSeconds).toBe(120);
    expect(saved.items).toEqual([
      { kind: 'workshop', wallpaperId: 'workshop:2841928371' },
      { kind: 'photo_api_draw' },
    ]);
    expect(saved.transition).toEqual({ type: 'crossfade', durationSeconds: 1.5 });
    const listed = backend.handle('playlist_list', {}) as Array<{ playlistId: string }>;
    expect(listed.some((p) => p.playlistId === 'pl-seq49')).toBe(true);
    // Truncated seq (no transition element): defaults apply.
    const truncated = backend.handle('playlist_save', {
      playlist: ['pl-trunc49', 'Trunc49', 'photos_only', 60, [['photo_api_draw']]],
    }) as { playlistId: string; intervalSeconds: number; items: unknown[]; transition?: unknown };
    expect(truncated.playlistId).toBe('pl-trunc49');
    expect(truncated.intervalSeconds).toBe(60);
    expect(truncated.items).toEqual([{ kind: 'photo_api_draw' }]);
    expect(truncated.transition).toBeUndefined();
    // Over-long seq (>6 fields) rejects and stores nothing.
    expect(() => backend.handle('playlist_save', {
      playlist: ['pl-long49', 'Long49', 'mixed', 60, [['photo_api_draw']], null, 'extra'],
    })).toThrow(/at most 6 fields/);
    // Seq with a HOLE at the items index (serializes as null) rejects.
    const holey: unknown[] = ['pl-hole49', 'Hole49', 'mixed', 60];
    holey.length = 5; // index 4 is a hole
    expect(() => backend.handle('playlist_save', { playlist: holey })).toThrow(/items must be an array/);
    // Truncated seq missing items entirely: empty-items rejection.
    expect(() => backend.handle('playlist_save', {
      playlist: ['pl-noitems49', 'NoItems49'],
    })).toThrow(/at least one item/);
    const after = backend.handle('playlist_list', {}) as Array<{ playlistId: string }>;
    expect(after.some((p) => p.playlistId === 'pl-long49')).toBe(false);
    expect(after.some((p) => p.playlistId === 'pl-hole49')).toBe(false);
    expect(after.some((p) => p.playlistId === 'pl-noitems49')).toBe(false);
  });

  it('playlist_save SEQ-form single-read elements: a per-read-varying element getter is read ONCE (first value wins, read count 1); a throwing element getter surfaces without storing', () => {
    const backend = createMockBackend(() => {}, () => {});
    const seq: unknown[] = ['pl-vary49', '', 'photos_only', 60, [['photo_api_draw']]];
    let nameReads = 0;
    Object.defineProperty(seq, '1', {
      configurable: true, enumerable: true,
      get() {
        nameReads += 1;
        return nameReads === 1 ? 'First49' : 'Second49-EVIL';
      },
    });
    const saved = backend.handle('playlist_save', { playlist: seq }) as { playlistId: string; name: string };
    expect(saved.name).toBe('First49');
    expect(nameReads).toBe(1);
    // Throwing element getter: handle throws, nothing stored.
    const badSeq: unknown[] = ['pl-throw49', 'Throw49', 'mixed', 60, [['photo_api_draw']]];
    Object.defineProperty(badSeq, '2', {
      configurable: true, enumerable: true,
      get() { throw new Error('seq element getter exploded49'); },
    });
    expect(() => backend.handle('playlist_save', { playlist: badSeq })).toThrow(/seq element getter exploded49/);
    const listed = backend.handle('playlist_list', {}) as Array<{ playlistId: string }>;
    expect(listed.some((p) => p.playlistId === 'pl-throw49')).toBe(false);
  });

  it('svgThumb previewPath XML-escape: a local-import file stem carrying XML metacharacters is escaped in the decoded SVG (no raw tag injection, & and " entity-escaped)', () => {
    const backend = createMockBackend(() => {}, () => {});
    const imported = backend.handle('library_import_local', {
      path: '/tmp/<script>&"x.mp4',
    }) as { previewPath?: string; title?: string };
    expect(typeof imported.previewPath).toBe('string');
    const prefix = 'data:image/svg+xml;charset=utf-8,';
    expect(imported.previewPath!.startsWith(prefix)).toBe(true);
    const decoded = decodeURIComponent(imported.previewPath!.slice(prefix.length));
    // The label is the first 12 code points of the stem: `<script>&"x`
    // must arrive ENTITY-escaped, never as raw markup.
    expect(decoded).not.toContain('<script>');
    expect(decoded).toContain('&lt;script&gt;&amp;&quot;x');
    // `&` in the stem escapes to &amp; (ampersand-first ordering: a
    // late-escape mutant would double-escape the &lt; sequences).
    expect(decoded).toContain('&amp;');
    expect(decoded).not.toContain('&amp;lt;');
  });
});

describe('round-50 #91 mockTauri legs', () => {
  it('steam_browse_workshop validation MATRIX: page bounds, sort enum (string + map forms), days set, search code-point/control/type rules, tags count/length/control/type/sparse rules — each rejects with its own error; boundaries accepted', () => {
    const backend = createMockBackend(() => {}, () => {});
    const browse = (query: unknown) => backend.handle('steam_browse_workshop', { query });
    const base = { search: '', sort: 'trending', page: 1, days: 7, tags: [] as string[] };
    // page: integer 1..1000 only.
    for (const page of [0, -1, 1001, 1.5, '2', null, true]) {
      expect(() => browse({ ...base, page }), `page=${String(page)}`).toThrow('Workshop page must be between 1 and 1000');
    }
    expect((browse({ ...base, page: 1000 }) as { page: number }).page).toBe(1000);
    // sort: bare string or single-key map form of a known variant only.
    for (const sort of ['bogus', 'Trending', ['trending'], { bogus: null }, { trending: 1 }, 42, null]) {
      expect(() => browse({ ...base, sort }), `sort=${JSON.stringify(sort)}`).toThrow(/Unknown Workshop sort/);
    }
    for (const sort of ['trending', 'most_subscribed', 'newest', 'top_rated', { newest: null }, { most_subscribed: null }]) {
      expect(() => browse({ ...base, sort }), `sort ok=${JSON.stringify(sort)}`).not.toThrow();
    }
    // days: the trending-period set only.
    for (const days of [0, 8, 14, '7', null]) {
      expect(() => browse({ ...base, days }), `days=${String(days)}`).toThrow('Invalid trending period');
    }
    for (const days of [7, 30, 90, 365, -1]) {
      expect(() => browse({ ...base, days }), `days ok=${days}`).not.toThrow();
    }
    // search: string, ≤200 CODE POINTS (astral counts once), no controls.
    const sparseSearch = '𝄞'.repeat(201);
    for (const search of [42, null, 'x'.repeat(201), sparseSearch, 'a\nb', 'a\u0000b', 'a\u007fb']) {
      expect(() => browse({ ...base, search }), `search bad=${String(search).slice(0, 12)}`).toThrow('Search is too long or contains control characters');
    }
    expect(() => browse({ ...base, search: '𝄞'.repeat(200) })).not.toThrow();
    // tags: array ≤16 of non-empty strings ≤80 code points, no controls; holes reject.
    const holeyTags: string[] = [];
    holeyTags.length = 2;
    holeyTags[1] = 'Scene';
    for (const tags of ['Scene', Array.from({ length: 17 }, () => 'Scene'), [''], ['x'.repeat(81)], ['a\tb'], [42], [null], holeyTags]) {
      expect(() => browse({ ...base, tags }), `tags bad=${JSON.stringify(tags)?.slice(0, 24)}`).toThrow('Invalid Workshop filters');
    }
    expect(() => browse({ ...base, tags: Array.from({ length: 16 }, () => 'Scene') })).not.toThrow();
    // Precedence: sort (serde enum deserialization) → page → days →
    // search → tags (first bad field in that order wins).
    expect(() => browse({ ...base, page: 0, sort: 'bogus', days: 0, search: 42, tags: 'x' })).toThrow(/Unknown Workshop sort/);
    expect(() => browse({ ...base, page: 0, days: 0, search: 42 })).toThrow('Workshop page must be between 1 and 1000');
    expect(() => browse({ ...base, days: 0, search: 42, tags: 'x' })).toThrow('Invalid trending period');
    expect(() => browse({ ...base, search: 42, tags: 'x' })).toThrow('Search is too long or contains control characters');
    // Query itself must be an object; a function-valued map field JSON-drops to missing.
    for (const query of [null, 'x', 42]) {
      expect(() => browse(query), `query=${String(query)}`).toThrow('Workshop browse query must be an object');
    }
    expect(() => browse({ ...base, search: () => '' })).not.toThrow();
  });

  it('steam_browse_workshop SEQ query form: [] is all-defaults, positional fields map in struct order (search/sort/page/days/tags), trailing fields default, >5 elements reject, in-length null/hole elements reject like wrong-typed fields', () => {
    const backend = createMockBackend(() => {}, () => {});
    const browse = (query: unknown) => backend.handle('steam_browse_workshop', { query }) as {
      items: Array<{ title: string }>; page: number; totalPages: number; totalItems: number;
    };
    const all = browse([]);
    expect(all.page).toBe(1);
    expect(all.items).toHaveLength(3);
    expect(browse(['mountain']).items.map((i) => i.title)).toEqual(['Quiet mountain lake']);
    const page2 = browse(['', 'newest', 2, 30]);
    expect(page2.page).toBe(2);
    expect(page2.items.map((i) => i.title)).toEqual(['Minimal orbit', 'City after dark', 'Quiet mountain lake']);
    expect(browse(['', 'trending', 1, 7, ['Scene']]).items.map((i) => i.title)).toEqual(['Quiet mountain lake']);
    expect(() => browse(['', 'trending', 1, 7, [], 'extra'])).toThrow('Workshop browse query must have at most 5 fields');
    expect(() => browse([null])).toThrow('Search is too long or contains control characters');
    expect(() => browse(['', null])).toThrow(/Unknown Workshop sort/);
    expect(() => browse(['', 'trending', null])).toThrow('Workshop page must be between 1 and 1000');
    const holeySeq: unknown[] = new Array(3);
    holeySeq[1] = 'trending';
    holeySeq[2] = 1;
    expect(() => browse(holeySeq)).toThrow('Search is too long or contains control characters');
  });

  it('monitor_update_adjustments SEQ form: full 12-field seq stores sanitized in struct order, truncated seq defaults trailing fields, [] is all-defaults, fitMode map-form element accepted; >12 elements, in-length holes and wrong-typed elements reject without storing', () => {
    const backend = createMockBackend(() => {}, () => {});
    const scene = 'workshop:2841928371';
    const stored = () => backend.state().wallpapers.find((w) => w.wallpaperId === scene)!.adjustments as unknown as Record<string, unknown>;
    const defaults = {
      volume: 1, muted: false, audioSensitivity: 1, playbackSpeed: 1, fitMode: 'fill', zoom: 1,
      offsetX: 0, offsetY: 0, brightness: 0, contrast: 1, saturation: 1, hueShift: 0,
    };
    backend.handle('monitor_update_adjustments', {
      wallpaperId: scene,
      adjustments: [0.25, true, 2.5, 1.5, 'fit_blur', 1.25, 0.5, -0.5, 0.25, 1.5, 0.5, 1],
    });
    expect(stored()).toEqual({
      volume: 0.25, muted: true, audioSensitivity: 2.5, playbackSpeed: 1.5, fitMode: 'fit_blur', zoom: 1.25,
      offsetX: 0.5, offsetY: -0.5, brightness: 0.25, contrast: 1.5, saturation: 0.5, hueShift: 1,
    });
    backend.handle('monitor_update_adjustments', { wallpaperId: scene, adjustments: [0.5] });
    expect(stored()).toEqual({ ...defaults, volume: 0.5 });
    backend.handle('monitor_update_adjustments', { wallpaperId: scene, adjustments: [] });
    expect(stored()).toEqual(defaults);
    backend.handle('monitor_update_adjustments', { wallpaperId: scene, adjustments: [0.5, false, 1, 1, { fit_blur: null }] });
    expect(stored()).toEqual({ ...defaults, volume: 0.5, fitMode: 'fit_blur' });
    const before = structuredClone(stored());
    expect(() => backend.handle('monitor_update_adjustments', {
      wallpaperId: scene,
      adjustments: [0.5, false, 1, 1, 'fill', 1, 0, 0, 0, 1, 1, 0, 'extra'],
    })).toThrow(/at most 12 fields/);
    const holey: unknown[] = [0.5];
    holey.length = 3;
    expect(() => backend.handle('monitor_update_adjustments', { wallpaperId: scene, adjustments: holey })).toThrow(/Invalid adjustments/);
    expect(() => backend.handle('monitor_update_adjustments', { wallpaperId: scene, adjustments: ['0.5'] })).toThrow(/volume must be a number/);
    expect(() => backend.handle('monitor_update_adjustments', { wallpaperId: scene, adjustments: [0.5, 'yes'] })).toThrow(/muted must be a boolean/);
    expect(() => backend.handle('monitor_update_adjustments', { wallpaperId: scene, adjustments: [0.5, false, 1, 1, 'bogus'] })).toThrow(/unknown fitMode/);
    expect(stored()).toEqual(before);
  });

  it('steam_download_workshop_item admission gates: signed-out Steam source (explicit, defaulted and map-form) rejects PRE-register with ZERO events/scheduled steps (a later GGNetwork retry of the same id succeeds, proving nothing registered); duplicate-active beats the sign-in gate and the first record survives (cancel still reports it; zero-padded spelling is the same id)', async () => {
    const events: Array<[string, unknown]> = [];
    const pending: Array<() => void> = [];
    const backend = createMockBackend((e, p) => events.push([e, p]), (fn) => { pending.push(fn); });
    const download = (args: Record<string, unknown>) => backend.handle('steam_download_workshop_item', args);
    // Signed out: every Steam-source spelling refuses before registering.
    for (const args of [
      { urlOrId: '3100000001', source: 'steam' },
      { urlOrId: '3100000001' },
      { urlOrId: '3100000001', source: { steam: null } },
    ]) {
      expect(() => download(args), JSON.stringify(args)).toThrow('Sign in to Steam first (QR code or username/password)');
    }
    expect(events).toEqual([]);
    expect(pending).toEqual([]);
    // GGNetwork (guest) source is exempt signed-out.
    expect(download({ urlOrId: '3100000001', source: 'ggnetwork' })).toBe('workshop:3100000001');
    expect(pending.length).toBeGreaterThan(0);
    // Duplicate active: same id (either source, canonical or zero-padded
    // spelling) rejects as already-downloading — the duplicate check
    // precedes the sign-in gate, so even the Steam source signed-out
    // reports the duplicate, and the first record is untouched.
    expect(() => download({ urlOrId: '3100000001', source: 'steam' })).toThrow('This wallpaper is already downloading.');
    expect(() => download({ urlOrId: '03100000001', source: 'ggnetwork' })).toThrow('This wallpaper is already downloading.');
    expect(backend.handle('steam_cancel_download', { urlOrId: '3100000001' })).toBe(true);
    for (const fn of pending.splice(0)) fn();
    expect(events.some(([, p]) => (p as { state?: string }).state === 'completed')).toBe(false);
    // Signed in: the Steam source admits normally.
    const signedIn = createMockBackend((e, p) => events.push([e, p]), (fn) => fn());
    const login = signedIn.handle('steam_login_credentials', { username: 'ian', password: 'secret' }) as Promise<string>;
    signedIn.handle('steam_submit_2fa_code', { code: '12345' });
    await login;
    expect(signedIn.handle('steam_account')).toBe('ian');
    expect(signedIn.handle('steam_download_workshop_item', { urlOrId: '3100000002', source: 'steam' })).toBe('workshop:3100000002');
  });

  it('single-read snapshots: guest ids (per-read-varying length + entries read once, map keyed by FIRST reads), playlist items length (captured once; a later 1001 read cannot trip the cap), caption seq parts (first-read booleans stored, element read count 1), browse tags (first-read tag filters, element read count 1)', () => {
    const backend = createMockBackend(() => {}, () => {});
    // Guest ids via a varying proxy array.
    const guestReads = { length: 0, '0': 0, '1': 0 } as Record<string, number>;
    const guestTarget = ['3800000001', '3800000002'];
    const guestIds = new Proxy(guestTarget, {
      get(t, prop, receiver) {
        if (prop === 'length') { guestReads.length += 1; return guestReads.length === 1 ? 2 : 99; }
        if (prop === '0' || prop === '1') {
          guestReads[prop] += 1;
          return guestReads[prop] === 1 ? t[prop as '0'] : '999999999';
        }
        return Reflect.get(t, prop, receiver);
      },
    });
    const guest = backend.handle('steam_guest_availability', { workshopIds: guestIds }) as Record<string, string>;
    expect(guest).toEqual({ '3800000001': 'available', '3800000002': 'unavailable' });
    expect(guestReads).toEqual({ length: 1, '0': 1, '1': 1 });
    // Playlist items length captured once.
    const itemReads = { length: 0 };
    const itemsTarget = [{ kind: 'photo_api_draw' }, { kind: 'workshop', wallpaperId: 'workshop:2841928371' }];
    const varyingItems = new Proxy(itemsTarget, {
      get(t, prop, receiver) {
        if (prop === 'length') { itemReads.length += 1; return itemReads.length === 1 ? 2 : 1001; }
        return Reflect.get(t, prop, receiver);
      },
    });
    const saved = backend.handle('playlist_save', {
      playlist: { playlistId: 'pl-sr50', name: 'SR50', mode: 'mixed', intervalSeconds: 60, items: varyingItems },
    }) as { items: unknown[] };
    expect(saved.items).toHaveLength(2);
    expect(itemReads.length).toBe(1);
    // Caption seq parts: element 0 varies true→false; first read wins.
    const partsTarget: unknown[] = [true, false, true];
    let part0Reads = 0;
    const captionParts = new Proxy(partsTarget, {
      get(t, prop, receiver) {
        if (prop === '0') { part0Reads += 1; return part0Reads === 1; }
        return Reflect.get(t, prop, receiver);
      },
    });
    backend.handle('settings_update', { settings: { photoCaptionByMonitor: { 'DISPLAY-1': captionParts } } });
    const settings = backend.handle('settings_get') as { photoCaptionByMonitor: Record<string, { time: boolean; album: boolean; exif: boolean }> };
    expect(settings.photoCaptionByMonitor['DISPLAY-1']).toEqual({ time: true, album: false, exif: true });
    expect(part0Reads).toBe(1);
    // Browse tags: element 0 varies Scene→Bogus; first read filters.
    const tagReads = { '0': 0 };
    const tagsTarget = ['Scene'];
    const varyingTags = new Proxy(tagsTarget, {
      get(t, prop, receiver) {
        if (prop === '0') { tagReads['0'] += 1; return tagReads['0'] === 1 ? 'Scene' : 'BogusTag50'; }
        return Reflect.get(t, prop, receiver);
      },
    });
    const browsed = backend.handle('steam_browse_workshop', {
      query: { search: '', sort: 'trending', page: 1, days: 7, tags: varyingTags },
    }) as { items: Array<{ title: string }> };
    expect(browsed.items.map((i) => i.title)).toEqual(['Quiet mountain lake']);
    expect(tagReads['0']).toBe(1);
  });
});

describe('round-51 #91 mockTauri legs', () => {
  const NEON51 = 'workshop:2841928371';
  const ADJ51 = { volume: 0.2, muted: false, audioSensitivity: 1, playbackSpeed: 1, fitMode: 'fill', zoom: 1, offsetX: 0, offsetY: 0, brightness: 0, contrast: 1, saturation: 1, hueShift: 0 };
  const libraryRow51 = (backend: ReturnType<typeof createMockBackend>, id: string) =>
    (backend.handle('library_list_wallpapers') as Array<{ wallpaperId: string; userProperties: Record<string, unknown>; adjustments: Record<string, unknown> }>)
      .find((w) => w.wallpaperId === id);

  it('canonical numeric TWIN resolver (round-56 Rust parity): zero-padded lowercase-prefix spelling resolves to the stored NEON row (property + adjustments land on it, preset save returns the canonical id); bare-digit and uppercase-prefix spellings the Rust resolver rejects miss; a different numeric id still misses', () => {
    const backend = createMockBackend(() => {}, () => {});
    expect(backend.handle('monitor_update_property', { wallpaperId: 'workshop:02841928371', propKey: 'twin51_a', propValue: 'padded-prefix' })).toBeNull();
    expect(libraryRow51(backend, NEON51)?.userProperties.twin51_a).toBe('padded-prefix');
    expect(() => backend.handle('monitor_update_adjustments', { wallpaperId: '02841928371', adjustments: { ...ADJ51, volume: 0.45 } }))
      .toThrow(/not in the library/);
    expect(libraryRow51(backend, NEON51)?.adjustments.volume).not.toBeCloseTo(0.45);
    expect(backend.handle('monitor_update_adjustments', { wallpaperId: 'workshop:0002841928371', adjustments: { ...ADJ51, volume: 0.45 } })).toBeNull();
    expect(libraryRow51(backend, NEON51)?.adjustments.volume).toBeCloseTo(0.45);
    expect(() => backend.handle('monitor_update_property', { wallpaperId: '2841928371', propKey: 'twin51_b', propValue: 7 }))
      .toThrow(/not in the library/);
    expect(libraryRow51(backend, NEON51)?.userProperties.twin51_b).toBeUndefined();
    expect(() => backend.handle('wallpaper_save_preset', { wallpaperId: 'WORKSHOP:02841928371', presetName: 'Twin51' }))
      .toThrow(/not in the library/);
    const saved = backend.handle('wallpaper_save_preset', { wallpaperId: 'workshop:02841928371', presetName: 'Twin51' }) as { wallpaperId: string };
    expect(saved.wallpaperId).toBe(NEON51);
    // A DIFFERENT numeric id (…372) is not a twin: throws, row untouched.
    expect(() => backend.handle('monitor_update_property', { wallpaperId: 'workshop:02841928372', propKey: 'twin51_a', propValue: 'nope' }))
      .toThrow(/not in the library/);
    expect(libraryRow51(backend, NEON51)?.userProperties.twin51_a).toBe('padded-prefix');
    expect(() => backend.handle('monitor_update_adjustments', { wallpaperId: '2841928372', adjustments: { ...ADJ51, volume: 0.99 } }))
      .toThrow(/not in the library/);
    expect(libraryRow51(backend, NEON51)?.adjustments.volume).toBeCloseTo(0.45);
  });

  it('canonical numeric TWIN playable: a playlist whose FIRST workshop item is an unresolvable padded id skips to the zero-padded NEON item (playable via the canonical resolver) and lands the canonical id', () => {
    const backend = createMockBackend(() => {}, () => {});
    backend.handle('playlist_save', {
      playlist: {
        playlistId: 'pl-twin51', name: 'Twin51', mode: 'mixed', intervalSeconds: 60,
        items: [
          { kind: 'workshop', wallpaperId: 'workshop:0999999999' },
          { kind: 'workshop', wallpaperId: 'workshop:02841928371' },
        ],
      },
    });
    expect(backend.handle('monitor_apply_wallpaper', { monitorId: 'DISPLAY-1', source: { kind: 'playlist', playlistId: 'pl-twin51' } })).toBeNull();
    const d1 = (backend.handle('monitors_list') as Array<{ monitorId: string; activeSource: unknown; activeWallpaperId: string | null }>)
      .find((m) => m.monitorId === 'DISPLAY-1')!;
    expect(d1.activeSource).toEqual({ kind: 'playlist', playlistId: 'pl-twin51' });
    expect(d1.activeWallpaperId).toBe(NEON51);
  });

  it('canonical numeric TWIN delete-scrub: deleting by the zero-padded spelling removes the row + presets, scrubs the padded-spelling playlist item (playlist survives on its photo draw and its display advances), and falls the direct display back to Photos; a wrong-twin delete first throws with everything intact', () => {
    const backend = createMockBackend(() => {}, () => {});
    backend.handle('playlist_save', {
      playlist: {
        playlistId: 'pl-del51', name: 'Del51', mode: 'mixed', intervalSeconds: 60,
        items: [
          { kind: 'workshop', wallpaperId: 'workshop:02841928371' },
          { kind: 'photo_api_draw' },
        ],
      },
    });
    backend.handle('wallpaper_save_preset', { wallpaperId: NEON51, presetName: 'Del51' });
    backend.handle('monitor_apply_wallpaper', { monitorId: 'DISPLAY-1', source: { kind: 'workshop', wallpaperId: NEON51 } });
    backend.handle('monitor_apply_wallpaper', { monitorId: 'DISPLAY-2', source: { kind: 'playlist', playlistId: 'pl-del51' } });
    const monitorsOf = () => backend.handle('monitors_list') as Array<{ monitorId: string; activeSource: { kind: string; playlistId?: string }; activeWallpaperId: string | null }>;
    expect(monitorsOf().find((m) => m.monitorId === 'DISPLAY-2')?.activeWallpaperId).toBe(NEON51);
    // Wrong twin first: throws, nothing changes.
    expect(() => backend.handle('library_delete_wallpaper', { wallpaperId: 'workshop:02841928372' })).toThrow(/not in the library/);
    expect(libraryRow51(backend, NEON51)).toBeTruthy();
    expect((backend.handle('playlist_list') as Array<{ playlistId: string; items: unknown[] }>).find((p) => p.playlistId === 'pl-del51')?.items).toHaveLength(2);
    // The padded delete lands on the canonical row and scrubs by equivalence.
    expect(backend.handle('library_delete_wallpaper', { wallpaperId: 'workshop:02841928371' })).toBeNull();
    expect(libraryRow51(backend, NEON51)).toBeUndefined();
    expect((backend.handle('wallpaper_list_presets') as Record<string, unknown[]>)[NEON51]).toBeUndefined();
    expect((backend.handle('playlist_list') as Array<{ playlistId: string; items: unknown[] }>).find((p) => p.playlistId === 'pl-del51')?.items)
      .toEqual([{ kind: 'photo_api_draw' }]);
    const d1 = monitorsOf().find((m) => m.monitorId === 'DISPLAY-1')!;
    expect(d1.activeSource).toEqual({ kind: 'photo_api' });
    expect(d1.activeWallpaperId).toBeNull();
    const d2 = monitorsOf().find((m) => m.monitorId === 'DISPLAY-2')!;
    expect(d2.activeSource).toEqual({ kind: 'playlist', playlistId: 'pl-del51' });
    expect(d2.activeWallpaperId).toBeNull();
    const status = backend.handle('photo_get_status') as { currentPhotoByMonitor: Record<string, { id: string } | null> };
    expect(status.currentPhotoByMonitor['DISPLAY-2']?.id).toBeTruthy();
  });

  it('photo_apply_favorite REFUSALS: unknown favorite (no state change, no events), blank monitor beats unknown (validate first), pinned web/video target refuses (lookup precedes pinned), already-showing-elsewhere refuses naming the holder, and a format-valid UNCONNECTED monitor ACCEPTS (assignment persisted, no monitor row invented)', () => {
    const statusOf = (backend: ReturnType<typeof createMockBackend>) => backend.handle('photo_get_status') as {
      currentPhotoByMonitor: Record<string, { id: string } | null>;
      favoritePhotos: Array<{ id: string }>;
    };
    const monitorsOf = (backend: ReturnType<typeof createMockBackend>) => backend.handle('monitors_list');
    // Unknown + blank-monitor precedence, on a fresh backend.
    {
      const events: Array<[string, unknown]> = [];
      const backend = createMockBackend((e, p) => events.push([e, p]), () => {});
      const beforeStatus = structuredClone(statusOf(backend));
      const beforeMonitors = structuredClone(monitorsOf(backend));
      expect(() => backend.handle('photo_apply_favorite', { monitorId: 'DISPLAY-1', photoId: 'demo-photo-9999' }))
        .toThrow('This favorite is no longer available on disk');
      expect(statusOf(backend)).toEqual(beforeStatus);
      expect(monitorsOf(backend)).toEqual(beforeMonitors);
      expect(events).toEqual([]);
      // Blank monitor id is validated BEFORE the favorite lookup.
      expect(() => backend.handle('photo_apply_favorite', { monitorId: '   ', photoId: 'demo-photo-9999' }))
        .toThrow('Invalid monitor id');
      expect(events).toEqual([]);
    }
    // Pinned target: DISPLAY-1 showing the seeded VIDEO wallpaper.
    {
      const events: Array<[string, unknown]> = [];
      const backend = createMockBackend((e, p) => events.push([e, p]), () => {});
      const favoriteId = statusOf(backend).favoritePhotos[0].id;
      backend.handle('monitor_apply_wallpaper', { monitorId: 'DISPLAY-1', source: { kind: 'workshop', wallpaperId: 'workshop:1966389027' } });
      const currentBefore = structuredClone(statusOf(backend).currentPhotoByMonitor['DISPLAY-1']);
      const changedBefore = events.filter(([e]) => e === 'wallpaper://changed').length;
      expect(() => backend.handle('photo_apply_favorite', { monitorId: 'DISPLAY-1', photoId: favoriteId }))
        .toThrow(/Display DISPLAY-1 is showing a Web, video or application wallpaper/);
      expect(statusOf(backend).currentPhotoByMonitor['DISPLAY-1']).toEqual(currentBefore);
      expect(events.filter(([e]) => e === 'wallpaper://changed')).toHaveLength(changedBefore);
      // Unknown favorite on the pinned target: the lookup error wins.
      expect(() => backend.handle('photo_apply_favorite', { monitorId: 'DISPLAY-1', photoId: 'demo-photo-9999' }))
        .toThrow('This favorite is no longer available on disk');
      // Web pinned twin.
      const web = createMockBackend(() => {}, () => {});
      const webFav = statusOf(web).favoritePhotos[0].id;
      web.handle('monitor_apply_wallpaper', { monitorId: 'DISPLAY-1', source: { kind: 'workshop', wallpaperId: 'workshop:2504133121' } });
      expect(() => web.handle('photo_apply_favorite', { monitorId: 'DISPLAY-1', photoId: webFav }))
        .toThrow(/Display DISPLAY-1 is showing a Web, video or application wallpaper/);
    }
    // Already showing elsewhere + unconnected accept.
    {
      const events: Array<[string, unknown]> = [];
      const backend = createMockBackend((e, p) => events.push([e, p]), () => {});
      const favoriteId = statusOf(backend).favoritePhotos[0].id;
      expect(backend.handle('photo_apply_favorite', { monitorId: 'DISPLAY-1', photoId: favoriteId })).toBeNull();
      expect(statusOf(backend).currentPhotoByMonitor['DISPLAY-1']?.id).toBe(favoriteId);
      const d2Before = structuredClone(statusOf(backend).currentPhotoByMonitor['DISPLAY-2'] ?? null);
      expect(() => backend.handle('photo_apply_favorite', { monitorId: 'DISPLAY-2', photoId: favoriteId }))
        .toThrow('This favorite is already showing on another display (DISPLAY-1)');
      expect(statusOf(backend).currentPhotoByMonitor['DISPLAY-2'] ?? null).toEqual(d2Before);
      expect(statusOf(backend).currentPhotoByMonitor['DISPLAY-1']?.id).toBe(favoriteId);
      // Pool it (rotate D1 away), then an unconnected monitor accepts.
      backend.handle('photo_rotate_next', { monitorId: 'DISPLAY-1' });
      expect(Object.values(statusOf(backend).currentPhotoByMonitor).some((p) => p?.id === favoriteId)).toBe(false);
      expect(backend.handle('photo_apply_favorite', { monitorId: 'DISPLAY-99', photoId: favoriteId })).toBeNull();
      expect(statusOf(backend).currentPhotoByMonitor['DISPLAY-99']?.id).toBe(favoriteId);
      const changed99 = events.filter(([e]) => e === 'wallpaper://changed')
        .map(([, p]) => p as { monitorId: string })
        .filter((p) => p.monitorId === 'DISPLAY-99');
      expect(changed99).toHaveLength(1);
      expect((monitorsOf(backend) as Array<{ monitorId: string }>).some((m) => m.monitorId === 'DISPLAY-99')).toBe(false);
    }
  });

  it('playlist_save COMBINED-INVALID precedence: seq arity → name/id TYPE → mode → interval → transition (serde, whole-struct) → name/id LENGTH → items array → items count → per-item (index order) → empty → mode-allowed (body); nothing is ever stored on a refusal', () => {
    const backend = createMockBackend(() => {}, () => {});
    const base = { playlistId: 'pl-x51', name: 'X51', mode: 'mixed', intervalSeconds: 60, items: [{ kind: 'photo_api_draw' }] };
    backend.handle('playlist_save', { playlist: { ...base, playlistId: 'pl-base51' } });
    const storedIds = () => (backend.handle('playlist_list') as Array<{ playlistId: string }>).map((p) => p.playlistId);
    expect(storedIds()).toEqual(['demo-playlist-1', 'pl-base51']);
    const allBad = { mode: 'bogus', intervalSeconds: -1, transition: { type: 42, durationSeconds: 'x' } };
    // Correct precedence (serde whole-struct deserialization BEFORE the
    // db::save_playlist body checks): seq arity → name TYPE → id TYPE →
    // mode → interval → transition → name LENGTH → id length → items
    // array → items count → per-item (index order) → empty → allowed.
    const cases: Array<{ label: string; playlist: unknown; expected: string }> = [
      { label: 'seq arity beats every field', playlist: ['pl-x51', 42, 'bogus', -1, 'nope', {}, 'extra'], expected: 'Playlist must have at most 6 fields' },
      { label: 'name type beats id type and every serde field after it', playlist: { ...base, name: 42, playlistId: 42, items: 'nope', ...allBad }, expected: 'Playlist name must be a string' },
      { label: 'id type beats mode/interval/transition (and the later name-length body check)', playlist: { ...base, name: '   ', playlistId: 42, items: 'nope', ...allBad }, expected: 'Playlist id must be a string' },
      { label: 'mode (serde) beats name length (body)', playlist: { ...base, name: '   ', mode: 'bogus', intervalSeconds: -1 }, expected: 'Unknown playlist mode: bogus' },
      { label: 'transition (serde) beats name length (body)', playlist: { ...base, name: '   ', transition: { type: 42, durationSeconds: 'x' } }, expected: 'Playlist transition type must be a string' },
      { label: 'name length (body) beats id length and items array', playlist: { ...base, name: '   ', playlistId: 'x'.repeat(513), items: 'nope' }, expected: 'Playlist name must be 1-128 characters' },
      { label: 'id length (body) beats items array', playlist: { ...base, playlistId: 'x'.repeat(513), items: 'nope' }, expected: 'Playlist id is too long' },
      { label: 'mode (serde) beats items array and id length', playlist: { ...base, playlistId: 'x'.repeat(513), items: 'nope', mode: 'bogus' }, expected: 'Unknown playlist mode: bogus' },
      { label: 'items array beats per-item/empty (all body, valid serde)', playlist: { ...base, items: 'nope' }, expected: 'Playlist items must be an array' },
      { label: 'mode (serde) beats items count', playlist: { ...base, items: Array.from({ length: 1001 }, () => ({ kind: 'bogus' })), mode: 'bogus' }, expected: 'Unknown playlist mode: bogus' },
      { label: 'items count beats per-item kinds', playlist: { ...base, items: Array.from({ length: 1001 }, () => ({ kind: 'bogus' })) }, expected: 'Playlist has too many items (1001 > 1000)' },
      { label: 'transition (serde) beats per-item errors', playlist: { ...base, items: [{ kind: 'workshop' }], transition: { type: 42, durationSeconds: 'x' } }, expected: 'Playlist transition type must be a string' },
      { label: 'per-item index order: item0 bogus kind beats item1 missing id', playlist: { ...base, items: [{ kind: 'bogus' }, { kind: 'workshop' }] }, expected: 'Unknown playlist item kind: bogus' },
      { label: 'per-item missing-id error (valid serde elsewhere)', playlist: { ...base, items: [{ kind: 'photo_api_draw' }, { kind: 'workshop' }] }, expected: 'Playlist Workshop items need a wallpaper id' },
      { label: 'mode beats interval and transition', playlist: { ...base, ...allBad }, expected: 'Unknown playlist mode: bogus' },
      { label: 'interval beats transition', playlist: { ...base, intervalSeconds: -1, transition: { type: 42, durationSeconds: 'x' } }, expected: 'Playlist intervalSeconds must be a non-negative integer' },
      { label: 'transition type beats duration and the empty body check', playlist: { ...base, items: [], transition: { type: 42, durationSeconds: 'x' } }, expected: 'Playlist transition type must be a string' },
      { label: 'transition missing duration beats the empty body check', playlist: { ...base, items: [], transition: { type: 'crossfade' } }, expected: 'Playlist transition durationSeconds must be a number' },
      { label: 'transition NaN duration beats the empty body check', playlist: { ...base, items: [], transition: { type: 'crossfade', durationSeconds: Number.NaN } }, expected: 'Playlist transition durationSeconds must be a number' },
      { label: 'empty items beats mode-allowed', playlist: { ...base, items: [], mode: 'workshop_only' }, expected: 'Playlist must contain at least one item' },
      { label: 'mode-allowed is last (valid transition present)', playlist: { ...base, mode: 'photos_only', items: [{ kind: 'workshop', wallpaperId: NEON51 }], transition: { type: 'crossfade', durationSeconds: 1.5 } }, expected: 'Playlist has no items its mode allows' },
    ];
    for (const { label, playlist, expected } of cases) {
      expect(() => backend.handle('playlist_save', { playlist }), label).toThrow(expected);
      expect(storedIds(), label).toEqual(['demo-playlist-1', 'pl-base51']);
    }
  });

  it('seq CAPTURED-LENGTH legs: apply source (first-read length gates arity: 2 accepts, 3/hole reject), playlist item seqs (workshop 2 / photo 1 captured), transition seq (2 accepts, 3 rejects storing nothing), and the top-level playlist seq (6 accepts, 7 rejects) — a later-length read never pairs with the first verdict', () => {
    const varyingLength = (target: unknown[], first: number, later: number) => {
      let reads = 0;
      const proxy = new Proxy(target, {
        get(t, prop, receiver) {
          if (prop === 'length') { reads += 1; return reads === 1 ? first : later; }
          return Reflect.get(t, prop, receiver);
        },
      });
      return { proxy, reads: () => reads };
    };
    // Apply source: captured 2 accepts and lands; length read exactly once.
    {
      const backend = createMockBackend(() => {}, () => {});
      const seq = varyingLength(['workshop', NEON51], 2, 99);
      expect(backend.handle('monitor_apply_wallpaper', { monitorId: 'DISPLAY-1', source: seq.proxy })).toBeNull();
      expect(seq.reads()).toBe(1);
      const d1 = (backend.handle('monitors_list') as Array<{ monitorId: string; activeSource: unknown }>)
        .find((m) => m.monitorId === 'DISPLAY-1')!;
      expect(d1.activeSource).toEqual({ kind: 'workshop', wallpaperId: NEON51 });
    }
    // Apply source: captured 3 rejects (later read says 2 — never consulted).
    {
      const backend = createMockBackend(() => {}, () => {});
      const seq = varyingLength(['workshop', NEON51], 3, 2);
      expect(() => backend.handle('monitor_apply_wallpaper', { monitorId: 'DISPLAY-1', source: seq.proxy })).toThrow('Invalid wallpaper source');
      expect(seq.reads()).toBe(1);
      const d1 = (backend.handle('monitors_list') as Array<{ monitorId: string; activeSource: unknown }>)
        .find((m) => m.monitorId === 'DISPLAY-1')!;
      expect(d1.activeSource).toEqual({ kind: 'photo_api' });
    }
    // Apply source: hole at index 1 rejects like a wrong-typed id.
    {
      const backend = createMockBackend(() => {}, () => {});
      const holey: unknown[] = new Array(2);
      holey[0] = 'workshop';
      expect(() => backend.handle('monitor_apply_wallpaper', { monitorId: 'DISPLAY-1', source: holey })).toThrow('Invalid wallpaper source');
    }
    // Playlist ITEM seqs: workshop captured-2 and photo captured-1 stored.
    {
      const backend = createMockBackend(() => {}, () => {});
      const wSeq = varyingLength(['workshop', NEON51], 2, 99);
      const pSeq = varyingLength(['photo_api_draw'], 1, 99);
      const saved = backend.handle('playlist_save', {
        playlist: { playlistId: 'pl-seqitems51', name: 'SeqItems51', mode: 'mixed', intervalSeconds: 60, items: [wSeq.proxy, pSeq.proxy] },
      }) as { items: unknown[] };
      expect(saved.items).toEqual([
        { kind: 'workshop', wallpaperId: NEON51 },
        { kind: 'photo_api_draw' },
      ]);
      expect(wSeq.reads()).toBe(1);
      expect(pSeq.reads()).toBe(1);
    }
    // Transition seq: captured-2 accepts; captured-3 rejects storing nothing.
    {
      const backend = createMockBackend(() => {}, () => {});
      const tSeq = varyingLength(['crossfade', 1.5], 2, 99);
      const saved = backend.handle('playlist_save', {
        playlist: { playlistId: 'pl-seqtr51', name: 'SeqTr51', mode: 'mixed', intervalSeconds: 60, items: [{ kind: 'photo_api_draw' }], transition: tSeq.proxy },
      }) as { transition?: unknown };
      expect(saved.transition).toEqual({ type: 'crossfade', durationSeconds: 1.5 });
      expect(tSeq.reads()).toBe(1);
      const badSeq = varyingLength(['crossfade', 1.5], 3, 2);
      expect(() => backend.handle('playlist_save', {
        playlist: { playlistId: 'pl-seqtr51-bad', name: 'Bad51', mode: 'mixed', intervalSeconds: 60, items: [{ kind: 'photo_api_draw' }], transition: badSeq.proxy },
      })).toThrow('Playlist transition must have at most 2 fields');
      expect((backend.handle('playlist_list') as Array<{ playlistId: string }>).map((p) => p.playlistId)).not.toContain('pl-seqtr51-bad');
    }
    // Top-level playlist seq: captured-6 accepts; captured-7 rejects.
    {
      const backend = createMockBackend(() => {}, () => {});
      const top = varyingLength(['pl-seqtop51', 'SeqTop51', 'mixed', 60, [{ kind: 'photo_api_draw' }], ['blur_dissolve', 2]], 6, 99);
      const saved = backend.handle('playlist_save', { playlist: top.proxy }) as { playlistId: string; name: string; transition?: unknown };
      expect(saved.playlistId).toBe('pl-seqtop51');
      expect(saved.name).toBe('SeqTop51');
      expect(saved.transition).toEqual({ type: 'blur_dissolve', durationSeconds: 2 });
      expect(top.reads()).toBe(1);
      const badTop = varyingLength(['pl-seqtop51-bad', 'Bad51', 'mixed', 60, [{ kind: 'photo_api_draw' }], null, 'extra'], 7, 6);
      expect(() => backend.handle('playlist_save', { playlist: badTop.proxy })).toThrow('Playlist must have at most 6 fields');
      expect((backend.handle('playlist_list') as Array<{ playlistId: string }>).map((p) => p.playlistId)).not.toContain('pl-seqtop51-bad');
    }
  });
});

describe('round-52 #91 mockTauri legs', () => {
  // Deterministic scheduler: queued steps fire only when pumped, unless
  // `fireNow` is flipped for login-finish steps.
  const makeBackend = () => {
    const events: Array<[string, unknown]> = [];
    const queue: Array<() => void> = [];
    let fireNow = false;
    const backend = createMockBackend(
      (e, p) => events.push([e, p]),
      (fn) => { if (fireNow) fn(); else queue.push(fn); },
    );
    const pump = () => { for (const fn of queue.splice(0)) fn(); };
    const setFireNow = (v: boolean) => { fireNow = v; };
    return { backend, events, queue, pump, setFireNow };
  };
  const track = (p: unknown) => {
    const outcome: { settled: boolean; value: unknown; error: unknown } = { settled: false, value: undefined, error: undefined };
    void Promise.resolve(p as Promise<unknown>).then(
      (v) => { outcome.settled = true; outcome.value = v; },
      (e) => { outcome.settled = true; outcome.error = e; },
    );
    return outcome;
  };
  const flushMicro = async () => { await Promise.resolve(); await Promise.resolve(); await Promise.resolve(); };
  const signIn = async (h: ReturnType<typeof makeBackend>, username: string) => {
    const p = h.backend.handle('steam_login_credentials', { username, password: 'pw52' });
    const outcome = track(p);
    h.setFireNow(true);
    expect(() => h.backend.handle('steam_submit_2fa_code', { code: 'AB12C' })).not.toThrow();
    h.setFireNow(false);
    await flushMicro();
    expect(outcome.value).toBe(username);
    expect(h.backend.handle('steam_account')).toBe(username);
    return outcome;
  };
  const progressOf = (h: ReturnType<typeof makeBackend>) =>
    h.events.filter(([e]) => e === 'steam-download://progress').map(([, p]) => p as Record<string, unknown>);

  it('steam_login_credentials VALIDATION matrix: empty/CRLF/non-string password, password-before-username precedence, trimmed username, leading -, internal whitespace incl NEL, control/format/bidi — all throw the backend texts; spaces-only password is VALID', async () => {
    const cases: Array<{ label: string; args: Record<string, unknown>; expected: string }> = [
      { label: 'empty password', args: { username: 'ian52', password: '' }, expected: 'Steam password must not be empty' },
      { label: 'non-string password (number)', args: { username: 'ian52', password: 42 }, expected: 'Steam password must not be empty' },
      { label: 'non-string password (null)', args: { username: 'ian52', password: null }, expected: 'Steam password must not be empty' },
      { label: 'missing password', args: { username: 'ian52' }, expected: 'Steam password must not be empty' },
      { label: 'CRLF password', args: { username: 'ian52', password: 'a\r\nb' }, expected: 'Steam password must not contain line breaks' },
      { label: 'CR-only password', args: { username: 'ian52', password: 'a\rb' }, expected: 'Steam password must not contain line breaks' },
      { label: 'LF-only password', args: { username: 'ian52', password: 'a\nb' }, expected: 'Steam password must not contain line breaks' },
      { label: 'newline-only password (non-empty: line-break error, not empty)', args: { username: 'ian52', password: '\n' }, expected: 'Steam password must not contain line breaks' },
      { label: 'password precedence: empty pw beats bad username', args: { username: '-bad', password: '' }, expected: 'Steam password must not be empty' },
      { label: 'password precedence: CRLF pw beats bad username', args: { username: '-bad', password: 'a\nb' }, expected: 'Steam password must not contain line breaks' },
      { label: 'empty username', args: { username: '', password: 'pw' }, expected: 'Invalid Steam account name' },
      { label: 'whitespace-only username', args: { username: '   ', password: 'pw' }, expected: 'Invalid Steam account name' },
      { label: 'non-string username', args: { username: 42, password: 'pw' }, expected: 'Invalid Steam account name' },
      { label: 'missing username', args: { password: 'pw' }, expected: 'Invalid Steam account name' },
      { label: 'leading dash', args: { username: '-ian52', password: 'pw' }, expected: 'Invalid Steam account name' },
      { label: 'leading dash after trim', args: { username: '  -ian52  ', password: 'pw' }, expected: 'Invalid Steam account name' },
      { label: 'internal space', args: { username: 'ia n52', password: 'pw' }, expected: 'Invalid Steam account name' },
      { label: 'internal tab', args: { username: 'ia\tn52', password: 'pw' }, expected: 'Invalid Steam account name' },
      { label: 'internal NEL (U+0085 is Rust whitespace)', args: { username: 'ia\u0085n52', password: 'pw' }, expected: 'Invalid Steam account name' },
      { label: 'internal NBSP', args: { username: 'ia\u00a0n52', password: 'pw' }, expected: 'Invalid Steam account name' },
      { label: 'C0 control', args: { username: 'ia\u0001n52', password: 'pw' }, expected: 'Invalid Steam account name' },
      { label: 'DEL control', args: { username: 'ia\u007fn52', password: 'pw' }, expected: 'Invalid Steam account name' },
      { label: 'C1 control', args: { username: 'ia\u0080n52', password: 'pw' }, expected: 'Invalid Steam account name' },
      { label: 'ZWSP format', args: { username: 'ia\u200bn52', password: 'pw' }, expected: 'Invalid Steam account name' },
      { label: 'word joiner format', args: { username: 'ia\u2060n52', password: 'pw' }, expected: 'Invalid Steam account name' },
      { label: 'BOM/ZWNBSP format (not trimmed by Rust trim)', args: { username: '\ufeffian52', password: 'pw' }, expected: 'Invalid Steam account name' },
      { label: 'bidi override RLO', args: { username: 'ia\u202en52', password: 'pw' }, expected: 'Invalid Steam account name' },
      { label: 'bidi isolate LRI', args: { username: 'ia\u2066n52', password: 'pw' }, expected: 'Invalid Steam account name' },
      { label: 'Arabic letter mark', args: { username: 'ia\u061cn52', password: 'pw' }, expected: 'Invalid Steam account name' },
      { label: 'Mongolian vowel separator', args: { username: 'ia\u180en52', password: 'pw' }, expected: 'Invalid Steam account name' },
    ];
    for (const { label, args, expected } of cases) {
      const h = makeBackend();
      expect(() => h.backend.handle('steam_login_credentials', args), label).toThrow(expected);
      expect(h.backend.handle('steam_account'), label).toBeNull();
    }
    // Spaces-only password is VALID (non-empty, no line breaks): the
    // login starts and finishes; the username is Rust-trimmed
    // (surrounding spaces AND NEL) before it becomes the account.
    {
      const h = makeBackend();
      const p = h.backend.handle('steam_login_credentials', { username: '\u0085  trim52\t', password: '   ' });
      const outcome = track(p);
      h.setFireNow(true);
      h.backend.handle('steam_submit_2fa_code', { code: 'AB12C' });
      h.setFireNow(false);
      await flushMicro();
      expect(outcome.value).toBe('trim52');
      expect(h.backend.handle('steam_account')).toBe('trim52');
    }
    // Tab/newline INSIDE the password edges is line-break territory,
    // but a tab-only password has no CR/LF: valid.
    {
      const h = makeBackend();
      const outcome = track(h.backend.handle('steam_login_credentials', { username: 'tabpw52', password: '\t' }));
      h.setFireNow(true);
      h.backend.handle('steam_submit_2fa_code', { code: 'AB12C' });
      h.setFireNow(false);
      await flushMicro();
      expect(outcome.value).toBe('tabpw52');
    }
  });

  it('invalid credentials attempt does NOT supersede a pending login; VALID attempts supersede across QR/credentials in both directions', async () => {
    const h = makeBackend();
    // Credentials pending → invalid attempt (bad password shape) throws
    // and the original is untouched (still finishable).
    const first = track(h.backend.handle('steam_login_credentials', { username: 'first52', password: 'pw' }));
    expect(() => h.backend.handle('steam_login_credentials', { username: '-bad', password: '' }))
      .toThrow('Steam password must not be empty');
    expect(() => h.backend.handle('steam_login_credentials', { username: 'ia n', password: 'pw' }))
      .toThrow('Invalid Steam account name');
    await flushMicro();
    expect(first.settled).toBe(false); // not superseded by either invalid attempt
    // Valid QR supersedes the pending credentials login.
    const qr = track(h.backend.handle('steam_login_qr'));
    await flushMicro();
    expect(first.settled).toBe(true);
    expect((first.error as Error).message).toBe('Steam sign-in was cancelled.');
    expect(qr.settled).toBe(false);
    // Valid credentials supersedes the pending QR.
    const second = track(h.backend.handle('steam_login_credentials', { username: 'second52', password: 'pw' }));
    await flushMicro();
    expect(qr.settled).toBe(true);
    expect((qr.error as Error).message).toBe('Steam sign-in was cancelled.');
    expect(second.settled).toBe(false);
    // Valid credentials supersedes valid credentials.
    const third = track(h.backend.handle('steam_login_credentials', { username: 'third52', password: 'pw' }));
    await flushMicro();
    expect(second.settled).toBe(true);
    expect((second.error as Error).message).toBe('Steam sign-in was cancelled.');
    // The survivor finishes normally.
    h.setFireNow(true);
    h.backend.handle('steam_submit_2fa_code', { code: 'AB12C' });
    h.setFireNow(false);
    await flushMicro();
    expect(third.value).toBe('third52');
    expect(h.backend.handle('steam_account')).toBe('third52');
    // QR → QR: the first QR rejects cancelled, the second stays pending
    // until cancelled explicitly.
    const qr1 = track(h.backend.handle('steam_login_qr'));
    const qr2 = track(h.backend.handle('steam_login_qr'));
    await flushMicro();
    expect((qr1.error as Error).message).toBe('Steam sign-in was cancelled.');
    expect(qr2.settled).toBe(false);
    h.backend.handle('steam_cancel_login');
    await flushMicro();
    expect((qr2.error as Error).message).toBe('Steam sign-in was cancelled.');
  });

  it('credentials account-switch QUIESCE: a different account cancels in-flight downloads at login start AND at finish (during-switch starts quiesced at finish); same-account (ASCII case-insensitive) never quiesces; first sign-in never quiesces', async () => {
    const h = makeBackend();
    await signIn(h, 'alice52');
    // (a) Different account at login START cancels pre-existing flights.
    h.backend.handle('steam_download_workshop_item', { urlOrId: '3000000001', source: 'ggnetwork' });
    const cancelBefore = progressOf(h).length;
    const bobLogin = track(h.backend.handle('steam_login_credentials', { username: 'bob52', password: 'pw' }));
    const atStart = progressOf(h).slice(cancelBefore);
    expect(atStart).toEqual([expect.objectContaining({ workshopId: '3000000001', progressPercent: 0, state: 'cancelled' })]);
    expect('error' in (atStart[0] as Record<string, unknown>)).toBe(false);
    h.pump(); // queued steps of the cancelled download: silent, no row
    expect(progressOf(h).some((p) => p.state === 'completed')).toBe(false);
    expect((h.backend.handle('library_list_wallpapers') as Array<{ workshopId?: string }>).some((w) => w.workshopId === '3000000001')).toBe(false);
    // (b) During-switch: a download STARTED while bob's login is pending
    // (still authenticated as alice) is quiesced at FINISH.
    h.backend.handle('steam_download_workshop_item', { urlOrId: '3000000002', source: 'ggnetwork' });
    const beforeFinish = progressOf(h).length;
    h.setFireNow(true);
    h.backend.handle('steam_submit_2fa_code', { code: 'AB12C' });
    h.setFireNow(false);
    await flushMicro();
    expect(bobLogin.value).toBe('bob52');
    const atFinish = progressOf(h).slice(beforeFinish);
    expect(atFinish).toEqual([expect.objectContaining({ workshopId: '3000000002', progressPercent: 0, state: 'cancelled' })]);
    h.pump();
    expect(progressOf(h).some((p) => p.workshopId === '3000000002' && p.state === 'completed')).toBe(false);
    expect((h.backend.handle('library_list_wallpapers') as Array<{ workshopId?: string }>).some((w) => w.workshopId === '3000000002')).toBe(false);
    // (c) Same account (case-insensitive) at start AND finish: no quiesce.
    h.backend.handle('steam_download_workshop_item', { urlOrId: '3000000003', source: 'ggnetwork' });
    const beforeSame = progressOf(h).length;
    const sameLogin = track(h.backend.handle('steam_login_credentials', { username: 'BOB52', password: 'pw' }));
    expect(progressOf(h).slice(beforeSame)).toEqual([]);
    h.backend.handle('steam_download_workshop_item', { urlOrId: '3000000004', source: 'ggnetwork' });
    h.setFireNow(true);
    h.backend.handle('steam_submit_2fa_code', { code: 'AB12C' });
    h.setFireNow(false);
    await flushMicro();
    expect(sameLogin.value).toBe('BOB52');
    const sameWindow = progressOf(h).slice(beforeSame);
    expect(sameWindow.some((p) => p.state === 'cancelled')).toBe(false);
    h.pump();
    expect(progressOf(h).some((p) => p.workshopId === '3000000003' && p.state === 'completed')).toBe(true);
    expect(progressOf(h).some((p) => p.workshopId === '3000000004' && p.state === 'completed')).toBe(true);
    expect((h.backend.handle('library_list_wallpapers') as Array<{ workshopId?: string }>).filter((w) => w.workshopId === '3000000003')).toHaveLength(1);
  });

  it('first sign-in (no previous account) does NOT quiesce downloads started during the pending attempt', async () => {
    const h = makeBackend();
    const login = track(h.backend.handle('steam_login_credentials', { username: 'first52', password: 'pw' }));
    h.backend.handle('steam_download_workshop_item', { urlOrId: '3000000009', source: 'ggnetwork' });
    h.setFireNow(true);
    h.backend.handle('steam_submit_2fa_code', { code: 'AB12C' });
    h.setFireNow(false);
    await flushMicro();
    expect(login.value).toBe('first52');
    expect(progressOf(h).some((p) => p.state === 'cancelled')).toBe(false);
    h.pump();
    expect(progressOf(h).some((p) => p.workshopId === '3000000009' && p.state === 'completed')).toBe(true);
  });

  it('library_import_local PARITY matrix: canonical aliasing, uppercase ext, dotfile stem/ext, Kelvin ext rejection, slugify (no dash-collapse + 40-cap), re-import preservation, clone isolation', () => {
    const h = makeBackend();
    const rowFor = (id: string) => (h.backend.handle('library_list_wallpapers') as Array<Record<string, unknown>>)
      .filter((w) => w.wallpaperId === id)[0];
    const importLocal = (path: string) => h.backend.handle('library_import_local', { path }) as Record<string, unknown>;
    // Canonical aliasing: dup separators, dot segments, trailing slash
    // all hash to the SAME wallpaperId.
    const a = importLocal('/Users/me/Videos/clip.mp4');
    const b = importLocal('/Users/me//Videos/./clip.mp4');
    const c = importLocal('/Users/me/Videos/sub/../clip.mp4');
    const d = importLocal('/Users/me/Videos/clip.mp4/');
    expect(b.wallpaperId).toBe(a.wallpaperId);
    expect(c.wallpaperId).toBe(a.wallpaperId);
    expect(d.wallpaperId).toBe(a.wallpaperId);
    expect(String(a.wallpaperId)).toMatch(/^local:clip-[0-9a-f]+$/);
    // Uppercase extension: video with the LOWERCASED canonical file name.
    const upper = importLocal('/Users/me/Videos/CLIPUP.MP4');
    expect(upper.type).toBe('video');
    expect((upper.projectJson as { file: string }).file).toBe('clipup.mp4');
    expect(String(upper.wallpaperId).startsWith('local:clipup-')).toBe(true);
    // Dotfile folder: leading dot is NOT an extension separator —
    // stem '.hidden', title '.hidden', slug 'hidden', scene type.
    const dot = importLocal('/Users/me/.hidden');
    expect(dot.type).toBe('scene');
    expect(dot.title).toBe('.hidden');
    expect(String(dot.wallpaperId).startsWith('local:hidden-')).toBe(true);
    // Dotfile video-looking name: Rust extension() is null → reject.
    expect(() => importLocal('/Users/me/.mp4')).toThrow('Choose a folder with project.json or a .mp4, .webm, .mov or .mkv video.');
    // Kelvin-sign extension: folds to 'mkv' only under UNICODE folding
    // (Rust ascii-fold rejects) → reject, and no row is added.
    const rowsBeforeKelvin = (h.backend.handle('library_list_wallpapers') as unknown[]).length;
    expect(() => importLocal('/Users/me/clip.m\u212Av')).toThrow('Choose a folder with project.json or a .mp4, .webm, .mov or .mkv video.');
    expect((h.backend.handle('library_list_wallpapers') as unknown[]).length).toBe(rowsBeforeKelvin);
    // Slugify: per-char mapping, NO dash-run collapsing, THEN trim.
    const spaced = importLocal('/Users/me/My Cool  Wallpaper!!.mp4');
    expect(String(spaced.wallpaperId).startsWith('local:my-cool--wallpaper-')).toBe(true);
    // Slugify 40-char cap after mapping (then trailing-dash trim).
    const longStem = importLocal(`/Users/me/${'a'.repeat(45)}.mp4`);
    expect(String(longStem.wallpaperId)).toMatch(/^local:a{40}-[0-9a-f]+$/);
    // Non-ASCII stem char maps to '-' then trims away at the edge.
    const cafe = importLocal('/Users/me/café.mp4');
    expect(String(cafe.wallpaperId).startsWith('local:caf-')).toBe(true);
    expect(String(cafe.wallpaperId)).not.toContain('café');
    // Re-import preservation: user edits + favorite survive a re-import
    // of the same canonical path (ON CONFLICT metadata-only refresh).
    const targetId = a.wallpaperId as string;
    h.backend.handle('monitor_update_property', { wallpaperId: targetId, propKey: 'rain52', propValue: 'kept' });
    h.backend.handle('monitor_update_adjustments', {
      wallpaperId: targetId,
      adjustments: { volume: 0.52, muted: true, audioSensitivity: 1, playbackSpeed: 1, fitMode: 'fill', zoom: 1, offsetX: 0, offsetY: 0, brightness: 0, contrast: 1, saturation: 1, hueShift: 0 },
    });
    h.backend.handle('library_set_favorite', { wallpaperId: targetId, favorite: true });
    const re = importLocal('/Users/me//Videos/./clip.mp4');
    expect(re.wallpaperId).toBe(targetId);
    const row = rowFor(targetId)!;
    expect((row.userProperties as Record<string, unknown>).rain52).toBe('kept');
    expect((row.adjustments as Record<string, unknown>).volume).toBeCloseTo(0.52);
    expect(row.isFavorite).toBe(true);
    expect((h.backend.handle('library_list_wallpapers') as Array<Record<string, unknown>>).filter((w) => w.wallpaperId === targetId)).toHaveLength(1);
    // Clone isolation: mutating the returned item never reaches the row.
    const ret = importLocal('/Users/me/clone52.mp4');
    (ret.userProperties as Record<string, unknown>).polluted = 'x';
    (ret.projectJson as Record<string, unknown>).title = 'POLLUTED52';
    ret.title = 'POLLUTED52';
    const cloneRow = rowFor(ret.wallpaperId as string)!;
    expect((cloneRow.userProperties as Record<string, unknown>).polluted).toBeUndefined();
    expect((cloneRow.projectJson as Record<string, unknown>).title).not.toBe('POLLUTED52');
    expect(cloneRow.title).not.toBe('POLLUTED52');
  });

  it('restart_app_after_update IN-FLIGHT ABORT: steam download errors terminally, GG download cancels, pending logins reject cancelled, registry deregisters (queued steps silent, no completion, no rows), session refuses new Steam work', async () => {
    const h = makeBackend();
    await signIn(h, 'alice52');
    // Both sources in flight, plus a pending QR login.
    h.backend.handle('steam_download_workshop_item', { urlOrId: '3000000011' }); // steam (signed in)
    h.backend.handle('steam_download_workshop_item', { urlOrId: '3000000012', source: 'ggnetwork' });
    const qr = track(h.backend.handle('steam_login_qr'));
    const before = progressOf(h).length;
    expect(h.backend.handle('restart_app_after_update')).toBeNull();
    const abortEvents = progressOf(h).slice(before);
    expect(abortEvents).toEqual([
      expect.objectContaining({ workshopId: '3000000011', progressPercent: 0, state: 'error', error: 'Steam task was cancelled' }),
      expect.objectContaining({ workshopId: '3000000012', progressPercent: 0, state: 'cancelled' }),
    ]);
    expect('error' in (abortEvents[1] as Record<string, unknown>)).toBe(false); // GG cancel carries no error detail
    await flushMicro();
    expect((qr.error as Error).message).toBe('Steam sign-in was cancelled.'); // login settles, never hangs
    // Deregistration: queued steps now pump to NOTHING (no completion
    // emit, no row), and cancel finds no record.
    h.pump();
    expect(progressOf(h).some((p) => p.state === 'completed' || p.progressPercent === 100)).toBe(false);
    expect((h.backend.handle('library_list_wallpapers') as Array<{ workshopId?: string }>).some((w) => w.workshopId === '3000000011' || w.workshopId === '3000000012')).toBe(false);
    expect(h.backend.handle('steam_cancel_download', { urlOrId: '3000000011' })).toBe(false);
    // New Steam work refuses with the shutdown texts (no re-register).
    expect(() => h.backend.handle('steam_download_workshop_item', { urlOrId: '3000000013', source: 'ggnetwork' }))
      .toThrow('Downloads are unavailable while TruongPaper is shutting down');
    expect(() => h.backend.handle('steam_login_credentials', { username: 'bob52', password: 'pw' }))
      .toThrow('Steam session is shutting down');
    expect(() => h.backend.handle('steam_login_qr')).toThrow('Steam session is shutting down');
    // The signed-in account itself is NOT wiped by the restart abort.
    expect(h.backend.handle('steam_account')).toBe('alice52');
    // Credentials-pending twin: restart settles it cancelled and a late
    // 2FA submit finds no waiting sign-in.
    const h2 = makeBackend();
    const cred = track(h2.backend.handle('steam_login_credentials', { username: 'carol52', password: 'pw' }));
    expect(h2.backend.handle('restart_app_after_update')).toBeNull();
    await flushMicro();
    expect((cred.error as Error).message).toBe('Steam sign-in was cancelled.');
    expect(() => h2.backend.handle('steam_submit_2fa_code', { code: 'AB12C' }))
      .toThrow('No Steam sign-in is waiting for a code');
    expect(h2.backend.handle('steam_account')).toBeNull();
    // Invalid credentials still validate BEFORE the shutdown gate.
    expect(() => h2.backend.handle('steam_login_credentials', { username: '-bad', password: '' }))
      .toThrow('Steam password must not be empty');
  });

  it('round-53 #91 runtime_shutdown_for_update ABORT: steam download errors terminally, GG download cancels, pending QR AND credentials logins reject cancelled (pre-shutdown flights), registry deregisters (pumped steps silent, no completion, no rows), new Steam work refuses, account survives', async () => {
    const h = makeBackend();
    await signIn(h, 'alice53');
    h.backend.handle('steam_download_workshop_item', { urlOrId: '3000001011' }); // steam (signed in)
    h.backend.handle('steam_download_workshop_item', { urlOrId: '3000001012', source: 'ggnetwork' });
    const qr = track(h.backend.handle('steam_login_qr'));
    const before = progressOf(h).length;
    expect(h.backend.handle('runtime_shutdown_for_update')).toBeNull();
    const abortEvents = progressOf(h).slice(before);
    expect(abortEvents).toEqual([
      expect.objectContaining({ workshopId: '3000001011', progressPercent: 0, state: 'error', error: 'Steam task was cancelled' }),
      expect.objectContaining({ workshopId: '3000001012', progressPercent: 0, state: 'cancelled' }),
    ]);
    expect('error' in (abortEvents[1] as Record<string, unknown>)).toBe(false);
    await flushMicro();
    expect((qr.error as Error).message).toBe('Steam sign-in was cancelled.');
    h.pump();
    expect(progressOf(h).some((p) => p.state === 'completed' || p.progressPercent === 100)).toBe(false);
    expect((h.backend.handle('library_list_wallpapers') as Array<{ workshopId?: string }>).some((w) => w.workshopId === '3000001011' || w.workshopId === '3000001012')).toBe(false);
    expect(h.backend.handle('steam_cancel_download', { urlOrId: '3000001011' })).toBe(false);
    expect(() => h.backend.handle('steam_download_workshop_item', { urlOrId: '3000001013', source: 'ggnetwork' }))
      .toThrow('Downloads are unavailable while TruongPaper is shutting down');
    expect(() => h.backend.handle('steam_login_credentials', { username: 'bob53', password: 'pw' }))
      .toThrow('Steam session is shutting down');
    expect(() => h.backend.handle('steam_login_qr')).toThrow('Steam session is shutting down');
    expect(h.backend.handle('steam_account')).toBe('alice53');
    // Credentials-pending twin via the shutdown command (not restart).
    const h2 = makeBackend();
    const cred = track(h2.backend.handle('steam_login_credentials', { username: 'carol53', password: 'pw' }));
    h2.backend.handle('steam_download_workshop_item', { urlOrId: '3000001014', source: 'ggnetwork' });
    expect(h2.backend.handle('runtime_shutdown_for_update')).toBeNull();
    await flushMicro();
    expect((cred.error as Error).message).toBe('Steam sign-in was cancelled.');
    expect(() => h2.backend.handle('steam_submit_2fa_code', { code: 'AB12C' }))
      .toThrow('No Steam sign-in is waiting for a code');
    expect(h2.backend.handle('steam_account')).toBeNull();
    expect(() => h2.backend.handle('steam_login_credentials', { username: '-bad', password: '' }))
      .toThrow('Steam password must not be empty');
    h2.pump();
    expect(progressOf(h2).some((p) => p.state === 'completed')).toBe(false);
  });

  it('round-53 #91 account-switch STEAM-SOURCE download quiesce: a steam-source flight is cancelled (no error detail) at login START and a during-switch steam-source flight at FINISH; pumped steps stay silent, no rows', async () => {
    const h = makeBackend();
    await signIn(h, 'alice53b');
    h.backend.handle('steam_download_workshop_item', { urlOrId: '3000001021', source: 'steam' });
    const beforeStart = progressOf(h).length;
    const bob = track(h.backend.handle('steam_login_credentials', { username: 'bob53', password: 'pw' }));
    const atStart = progressOf(h).slice(beforeStart);
    expect(atStart).toEqual([expect.objectContaining({ workshopId: '3000001021', progressPercent: 0, state: 'cancelled' })]);
    expect('error' in (atStart[0] as Record<string, unknown>)).toBe(false);
    h.pump();
    expect(progressOf(h).some((p) => p.workshopId === '3000001021' && p.state === 'completed')).toBe(false);
    // During-switch steam-source flight quiesces at finish.
    h.backend.handle('steam_download_workshop_item', { urlOrId: '3000001022', source: 'steam' });
    const beforeFinish = progressOf(h).length;
    h.setFireNow(true);
    h.backend.handle('steam_submit_2fa_code', { code: 'AB12C' });
    h.setFireNow(false);
    await flushMicro();
    expect(bob.value).toBe('bob53');
    const atFinish = progressOf(h).slice(beforeFinish);
    expect(atFinish).toEqual([expect.objectContaining({ workshopId: '3000001022', progressPercent: 0, state: 'cancelled' })]);
    expect('error' in (atFinish[0] as Record<string, unknown>)).toBe(false);
    h.pump();
    expect(progressOf(h).some((p) => p.workshopId === '3000001022' && p.state === 'completed')).toBe(false);
    expect((h.backend.handle('library_list_wallpapers') as Array<{ workshopId?: string }>).some((w) => w.workshopId === '3000001021' || w.workshopId === '3000001022')).toBe(false);
    expect(h.backend.handle('steam_account')).toBe('bob53');
  });

  it('round-53 #91 library_import_local MULTI-DOT stem + EXT-LIST: only the LAST dot splits stem/ext (my.clip.final.MP4, clip.mp4.mp4, .hidden.mp4, folder-ish my.clip.final / clip.mp4.bak); every listed video ext (mixed case) imports as video with slug.ext; media exts outside the list (avi/m4v/wmv, any case) reject as files with no row', () => {
    const h = makeBackend();
    const importLocal = (path: string) => h.backend.handle('library_import_local', { path }) as Record<string, unknown>;
    const pj = (row: Record<string, unknown>) => row.projectJson as { title: string; type: string; file: string };
    // Multi-dot video: stem keeps the inner dots, slug maps them to dashes.
    const multi = importLocal('/Users/me/Videos/my.clip.final.MP4');
    expect(multi.type).toBe('video');
    expect(multi.title).toBe('my.clip.final');
    expect(String(multi.wallpaperId)).toMatch(/^local:my-clip-final-[0-9a-f]+$/);
    expect(pj(multi)).toEqual(expect.objectContaining({ title: 'my.clip.final', type: 'video', file: 'my-clip-final.mp4' }));
    // Double extension: stem is everything before the LAST dot only.
    const dbl = importLocal('/Users/me/Videos/clip.mp4.mp4');
    expect(dbl.type).toBe('video');
    expect(dbl.title).toBe('clip.mp4');
    expect(String(dbl.wallpaperId)).toMatch(/^local:clip-mp4-[0-9a-f]+$/);
    expect(pj(dbl).file).toBe('clip-mp4.mp4');
    // Leading-dot multi-dot video: stem '.hidden' (leading dot is not the separator).
    const hidden = importLocal('/Users/me/Videos/.hidden.mp4');
    expect(hidden.type).toBe('video');
    expect(hidden.title).toBe('.hidden');
    expect(String(hidden.wallpaperId).startsWith('local:hidden-')).toBe(true);
    expect(pj(hidden).file).toBe('hidden.mp4');
    // Every listed ext, mixed case: video named `<slug>.<lowercase ext>`.
    const extCases: Array<[string, string]> = [
      ['/v/alpha.webm', 'alpha.webm'],
      ['/v/bravo.WEBM', 'bravo.webm'],
      ['/v/charlie.Mov', 'charlie.mov'],
      ['/v/delta.MKV', 'delta.mkv'],
      ['/v/echo.mp4', 'echo.mp4'],
    ];
    for (const [path, file] of extCases) {
      const row = importLocal(path);
      expect(row.type, path).toBe('video');
      expect(pj(row).file, path).toBe(file);
    }
    // Multi-dot folder-ish names: a non-video last ext is a scene folder
    // whose stem still cuts only at the last dot.
    const folderish = importLocal('/Users/me/Videos/my.clip.final');
    expect(folderish.type).toBe('scene');
    expect(folderish.title).toBe('my.clip');
    expect(String(folderish.wallpaperId)).toMatch(/^local:my-clip-[0-9a-f]+$/);
    expect(pj(folderish).file).toBe('scene.json');
    const bak = importLocal('/Users/me/Videos/clip.mp4.bak');
    expect(bak.type).toBe('scene');
    expect(bak.title).toBe('clip.mp4');
    expect(pj(bak).file).toBe('scene.json');
    // Media files outside the ext list reject (Rust file branch) and add no row.
    for (const name of ['clip.avi', 'clip.AVI', 'clip.m4v', 'clip.M4V', 'clip.wmv']) {
      const rowsBefore = (h.backend.handle('library_list_wallpapers') as unknown[]).length;
      expect(() => importLocal(`/Users/me/Videos/${name}`), name)
        .toThrow('Choose a folder with project.json or a .mp4, .webm, .mov or .mkv video.');
      expect((h.backend.handle('library_list_wallpapers') as unknown[]).length, name).toBe(rowsBefore);
    }
  });

  it('round-54 #91 mock media EXT FULL ENUMERATION: every listed video ext in lower/UPPER/Capitalized casing imports as video (12 cases), and EVERY known non-listed media ext in lower AND upper casing rejects with the exact message and adds no row (full 17-ext outside list)', () => {
    const h = makeBackend();
    const importLocal = (path: string) => h.backend.handle('library_import_local', { path }) as Record<string, unknown>;
    const fileOf = (row: Record<string, unknown>) => (row.projectJson as { file: string }).file;
    for (const ext of ['mp4', 'webm', 'mov', 'mkv']) {
      for (const cased of [ext, ext.toUpperCase(), ext[0]!.toUpperCase() + ext.slice(1)]) {
        const row = importLocal(`/v/full-enum-${ext}-${cased}.${cased}`);
        expect(row.type, cased).toBe('video');
        expect(fileOf(row), cased).toBe(`full-enum-${ext}-${cased.toLowerCase()}.${ext}`);
      }
    }
    const outside = ['avi', 'm4v', 'wmv', 'flv', 'mpg', 'mpeg', '3gp', '3gpp', 'ogv', 'ts', 'm2ts', 'rm', 'rmvb', 'asf', 'divx', 'f4v', 'vob'];
    for (const ext of outside) {
      for (const cased of [ext, ext.toUpperCase()]) {
        const rowsBefore = (h.backend.handle('library_list_wallpapers') as unknown[]).length;
        expect(() => importLocal(`/v/reject-enum.${cased}`), cased)
          .toThrow('Choose a folder with project.json or a .mp4, .webm, .mov or .mkv video.');
        expect((h.backend.handle('library_list_wallpapers') as unknown[]).length, cased).toBe(rowsBefore);
      }
    }
  });

  it('round-53 #91 invalid-credentials attempt leaves the pending login STILL FINISHABLE: after empty-password and bad-username throws, the ORIGINAL credentials attempt completes via 2FA and lands its account', async () => {
    const h = makeBackend();
    const first = track(h.backend.handle('steam_login_credentials', { username: 'first53', password: 'pw' }));
    expect(() => h.backend.handle('steam_login_credentials', { username: 'other53', password: '' }))
      .toThrow('Steam password must not be empty');
    expect(() => h.backend.handle('steam_login_credentials', { username: '-bad53', password: 'pw' }))
      .toThrow('Invalid Steam account name');
    await flushMicro();
    expect(first.settled).toBe(false);
    h.setFireNow(true);
    h.backend.handle('steam_submit_2fa_code', { code: 'AB12C' });
    h.setFireNow(false);
    await flushMicro();
    expect(first.value).toBe('first53');
    expect(h.backend.handle('steam_account')).toBe('first53');
  });

  it('round-53 #91 post-supersede PUMP: queued steps of a superseded login stay silent when pumped (no need-2fa from the dead credentials attempt, no qr-matrix from the dead QR attempt); the survivor emits and finishes', async () => {
    const h = makeBackend();
    const need2faCount = () => h.events.filter(([e]) => e === 'steam-auth://need-2fa').length;
    const alpha = track(h.backend.handle('steam_login_credentials', { username: 'alpha53', password: 'pw' }));
    const beta = track(h.backend.handle('steam_login_credentials', { username: 'beta53', password: 'pw' }));
    await flushMicro();
    expect((alpha.error as Error).message).toBe('Steam sign-in was cancelled.');
    expect(beta.settled).toBe(false);
    expect(need2faCount()).toBe(0); // both need-2fa steps still queued
    h.pump(); // alpha's queued step must be generation-silent; beta's emits once
    await flushMicro();
    expect(need2faCount()).toBe(1);
    expect(beta.settled).toBe(false);
    expect(h.backend.handle('steam_account')).toBeNull();
    h.setFireNow(true);
    h.backend.handle('steam_submit_2fa_code', { code: 'AB12C' });
    h.setFireNow(false);
    await flushMicro();
    expect(beta.value).toBe('beta53');
    expect(h.backend.handle('steam_account')).toBe('beta53');
    // QR superseded by credentials: pumping emits no qr-matrix for the dead attempt.
    const h2 = makeBackend();
    const qrMatrixCount = () => h2.events.filter(([e]) => e === 'steam-auth://qr-matrix').length;
    const qr = track(h2.backend.handle('steam_login_qr'));
    const cred = track(h2.backend.handle('steam_login_credentials', { username: 'gamma53', password: 'pw' }));
    await flushMicro();
    expect((qr.error as Error).message).toBe('Steam sign-in was cancelled.');
    expect(cred.settled).toBe(false);
    h2.pump();
    await flushMicro();
    expect(qrMatrixCount()).toBe(0);
    expect(cred.settled).toBe(false);
    expect(h2.backend.handle('steam_account')).toBeNull();
    h2.setFireNow(true);
    h2.backend.handle('steam_submit_2fa_code', { code: 'AB12C' });
    h2.setFireNow(false);
    await flushMicro();
    expect(cred.value).toBe('gamma53');
  });
});

describe('round-55 #91 mockTauri legs (span delete-scrub twin + failed-draw index restore)', () => {
  const NEON = 'workshop:2841928371';
  const LOFI = 'workshop:1966389027';
  const ORB = 'workshop:2504133121';
  const monitorsOf = (backend: ReturnType<typeof createMockBackend>) =>
    backend.handle('monitors_list') as Array<Record<string, unknown>>;
  const monitorOf = (backend: ReturnType<typeof createMockBackend>, id: string) =>
    monitorsOf(backend).find((m) => m.monitorId === id)!;
  const currentOf = (backend: ReturnType<typeof createMockBackend>, monitorId = 'DISPLAY-1') =>
    (backend.handle('photo_get_status') as { currentPhotoByMonitor: Record<string, Record<string, unknown> | null> })
      .currentPhotoByMonitor[monitorId];
  // No-drawable recipe (albums filter, no enabled album, no favorites).
  const makeNoDrawable = (backend: ReturnType<typeof createMockBackend>) => {
    for (const album of backend.handle('photo_list_albums') as Array<{ albumSlug: string; isEnabled: boolean }>) {
      if (album.isEnabled) backend.handle('photo_toggle_album', { albumSlug: album.albumSlug, enabled: false });
    }
    const favs = (backend.handle('photo_get_status') as { favoritePhotos: Array<{ id: string }> }).favoritePhotos;
    for (const fav of [...favs]) backend.handle('photo_set_favorite', { photoId: fav.id, favorite: false });
    backend.handle('photo_set_filter', { mode: 'albums', featuredOnly: false });
  };

  it('round-55 #91 mock SPAN delete-scrub twin: deleting the span-routed playlist wallpaper scrubs the playlist item and advances BOTH entries (the span-shadowed secondary mirrors the drawn entry — no NEON left on either row)', () => {
    const backend = createMockBackend(() => {}, () => {});
    backend.handle('playlist_save', {
      playlist: { playlistId: 'pl-span55', name: 'Span55', mode: 'mixed', intervalSeconds: 60, items: [{ kind: 'workshop', wallpaperId: NEON }, { kind: 'photo_api_draw' }] },
    });
    backend.handle('settings_update', { settings: { multiMonitorMode: 'span' } });
    // Apply on the SECONDARY: the Scene installs on the span source and
    // both entries record the playlist source + NEON.
    backend.handle('monitor_apply_wallpaper', { monitorId: 'DISPLAY-2', source: { kind: 'playlist', playlistId: 'pl-span55' } });
    expect(monitorOf(backend, 'DISPLAY-1').activeWallpaperId).toBe(NEON);
    expect(monitorOf(backend, 'DISPLAY-2').activeWallpaperId).toBe(NEON);
    // Delete NEON: playlist item scrubbed (photo item survives), the drawn
    // entry advances to the photo item, and the shadowed secondary mirrors
    // that advance instead of stranding NEON in its row.
    expect(backend.handle('library_delete_wallpaper', { wallpaperId: NEON })).toBeNull();
    const playlists = backend.handle('playlist_list') as Array<{ playlistId: string; items: Array<Record<string, unknown>> }>;
    expect(playlists.find((p) => p.playlistId === 'pl-span55')?.items).toEqual([{ kind: 'photo_api_draw' }]);
    for (const id of ['DISPLAY-1', 'DISPLAY-2']) {
      expect(monitorOf(backend, id).activeWallpaperId, id).not.toBe(NEON);
      expect(monitorOf(backend, id).activeSource, id).toEqual({ kind: 'playlist', playlistId: 'pl-span55' });
      expect(monitorOf(backend, id).activeWallpaperId, id).toBeNull();
    }
    expect(currentOf(backend, 'DISPLAY-1')).not.toBeNull(); // advanced photo actually drawn on the source
  });

  it('round-55 #91 failed-draw index-restore THROW witness (apply path): a playlist re-apply whose photo draw fails over the still-showing NEON runtime (no drawable photo, carrier retired by the workshop show) THROWS and restores the pre-show stored position (index 2) — the healed retry advances from the restored index, not the failed show index (0)', () => {
    const backend = createMockBackend(() => {}, () => {});
    const save55 = (items: Array<Record<string, unknown>>) => backend.handle('playlist_save', {
      playlist: { playlistId: 'pl-idx55a', name: 'Idx55a', mode: 'mixed', intervalSeconds: 60, items },
    });
    save55([{ kind: 'photo_api_draw' }, { kind: 'photo_api_draw' }, { kind: 'workshop', wallpaperId: NEON }]);
    backend.handle('monitor_apply_wallpaper', { monitorId: 'DISPLAY-1', source: { kind: 'playlist', playlistId: 'pl-idx55a' } });
    backend.handle('playback_next', { monitorId: 'DISPLAY-1' }); // index 1 (photo)
    backend.handle('playback_next', { monitorId: 'DISPLAY-1' }); // index 2 (NEON; carrier retired)
    expect(monitorOf(backend, 'DISPLAY-1').activeWallpaperId).toBe(NEON);
    expect(currentOf(backend)).toBeNull();
    // Re-apply targets firstPlayable (index 0, a photo item): the draw fails
    // over the NEON runtime (no drawable, no current fallback) → entries
    // restored, stored position restored to index 2, error surfaces.
    makeNoDrawable(backend);
    expect(() => backend.handle('monitor_apply_wallpaper', { monitorId: 'DISPLAY-1', source: { kind: 'playlist', playlistId: 'pl-idx55a' } })).toThrow();
    expect(monitorOf(backend, 'DISPLAY-1').activeWallpaperId).toBe(NEON); // previous runtime kept
    expect(monitorOf(backend, 'DISPLAY-1').activeSource).toEqual({ kind: 'playlist', playlistId: 'pl-idx55a' });
    // Heal + swap the slots for distinct workshop ids: from the RESTORED
    // index 2 the advance wraps to index 0 (LOFI); from an unrestored
    // failed-show index 0 it would land on index 1 (ORB) instead.
    backend.handle('photo_set_filter', { mode: 'all', featuredOnly: false });
    save55([{ kind: 'workshop', wallpaperId: LOFI }, { kind: 'workshop', wallpaperId: ORB }, { kind: 'workshop', wallpaperId: NEON }]);
    backend.handle('playback_next', { monitorId: 'DISPLAY-1' });
    expect(monitorOf(backend, 'DISPLAY-1').activeWallpaperId).toBe(LOFI);
  });

  it('round-55 #91 failed-draw index-restore witness (photo draw fails over a previous runtime): the advance silently keeps the previous wallpaper AND its playlist position — the healed retry draws the photo item instead of wrapping to the workshop item', () => {
    const backend = createMockBackend(() => {}, () => {});
    backend.handle('playlist_save', {
      playlist: { playlistId: 'pl-idx55b', name: 'Idx55b', mode: 'mixed', intervalSeconds: 60, items: [{ kind: 'workshop', wallpaperId: NEON }, { kind: 'photo_api_draw' }] },
    });
    backend.handle('monitor_apply_wallpaper', { monitorId: 'DISPLAY-1', source: { kind: 'playlist', playlistId: 'pl-idx55b' } });
    expect(monitorOf(backend, 'DISPLAY-1').activeWallpaperId).toBe(NEON); // index 0
    makeNoDrawable(backend);
    // Advance: the photo draw fails over the still-showing NEON runtime —
    // forced-Next never throws, entries + position are restored.
    expect(() => backend.handle('playback_next', { monitorId: 'DISPLAY-1' })).not.toThrow();
    expect(monitorOf(backend, 'DISPLAY-1').activeWallpaperId).toBe(NEON); // previous wallpaper kept
    expect(monitorOf(backend, 'DISPLAY-1').activeSource).toEqual({ kind: 'playlist', playlistId: 'pl-idx55b' });
    // Heal the pool: the retry draws the photo item at index 1. An
    // unrestored position (stuck at 1) would wrap back to NEON at index 0.
    backend.handle('photo_set_filter', { mode: 'all', featuredOnly: false });
    backend.handle('playback_next', { monitorId: 'DISPLAY-1' });
    expect(monitorOf(backend, 'DISPLAY-1').activeWallpaperId).not.toBe(NEON);
    expect(currentOf(backend)).not.toBeNull();
  });
});

describe('round-56 #91 mockTauri legs (playlist name malformed + photo_api failed-apply restore + span index mirror)', () => {
  const NEON56 = 'workshop:2841928371';
  const ORB56 = 'workshop:2504133121';
  const mons56 = (backend: ReturnType<typeof createMockBackend>) =>
    backend.handle('monitors_list') as Array<Record<string, unknown>>;
  const mon56 = (backend: ReturnType<typeof createMockBackend>, id: string) =>
    mons56(backend).find((m) => m.monitorId === id)!;
  const status56 = (backend: ReturnType<typeof createMockBackend>) =>
    backend.handle('photo_get_status') as {
      currentPhotoByMonitor: Record<string, { id: string } | null>;
      unusedQueue?: Array<{ id: string }>;
    };
  const makeNoDrawable56 = (backend: ReturnType<typeof createMockBackend>) => {
    for (const album of backend.handle('photo_list_albums') as Array<{ albumSlug: string; isEnabled: boolean }>) {
      if (album.isEnabled) backend.handle('photo_toggle_album', { albumSlug: album.albumSlug, enabled: false });
    }
    const favs = (backend.handle('photo_get_status') as { favoritePhotos: Array<{ id: string }> }).favoritePhotos;
    for (const fav of [...favs]) backend.handle('photo_set_favorite', { photoId: fav.id, favorite: false });
    backend.handle('photo_set_filter', { mode: 'albums', featuredOnly: false });
  };

  it('round-56 #91 resolved-malformed playlist NAME leg: map-form missing/null/number/array/object/function names and seq-form null/missing name elements all throw "Playlist name must be a string" with NOTHING stored; empty-after-trim name throws the length body error; a padded valid name saves trimmed', () => {
    const backend = createMockBackend(() => {}, () => {});
    const save = (playlist: unknown) => backend.handle('playlist_save', { playlist });
    const base = { playlistId: 'pl-name56', mode: 'mixed', intervalSeconds: 60, items: [{ kind: 'photo_api_draw' }] };
    const before = (backend.handle('playlist_list') as unknown[]).length;
    const badNames: Array<[string, unknown]> = [
      ['missing', undefined],
      ['null', null],
      ['number', 42],
      ['array', ['Name56']],
      ['object', { toString: () => 'Name56' }],
      ['function', () => 'Name56'],
    ];
    for (const [label, name] of badNames) {
      expect(() => save({ ...base, name }), label).toThrow('Playlist name must be a string');
    }
    // Seq-form: [id, name, ...] with null / number / missing name element.
    expect(() => backend.handle('playlist_save', { playlist: ['pl-name56', null, 'mixed', 60, [['photo_api_draw']]] })).toThrow('Playlist name must be a string');
    expect(() => backend.handle('playlist_save', { playlist: ['pl-name56', 42, 'mixed', 60, [['photo_api_draw']]] })).toThrow('Playlist name must be a string');
    expect(() => backend.handle('playlist_save', { playlist: ['pl-name56'] })).toThrow('Playlist name must be a string');
    // Nothing stored by any malformed save.
    expect((backend.handle('playlist_list') as unknown[]).length).toBe(before);
    // Empty-after-trim is a string (passes the type arm) but fails length.
    expect(() => save({ ...base, name: '   ' })).toThrow('Playlist name must be 1-128 characters');
    expect((backend.handle('playlist_list') as unknown[]).length).toBe(before);
    // Padded valid name saves trimmed (Rust-trim), returned + listed.
    const saved = save({ ...base, name: '  Trimmed56  ' }) as { name: string; playlistId: string };
    expect(saved.name).toBe('Trimmed56');
    const listed = backend.handle('playlist_list') as Array<{ playlistId: string; name: string }>;
    expect(listed.find((p) => p.playlistId === 'pl-name56')?.name).toBe('Trimmed56');
  });

  it('round-56 #91 mock photo_api failed-apply index-restore leg: a photo_api apply whose draw fails (no drawable photo over the still-showing NEON runtime) THROWS, restores the pre-apply source, and consumes NOTHING from the queue — the healed retry draws the same queue head recorded before the failed attempt', () => {
    const backend = createMockBackend(() => {}, () => {});
    backend.handle('monitor_apply_wallpaper', { monitorId: 'DISPLAY-1', source: { kind: 'workshop', wallpaperId: NEON56 } });
    expect(mon56(backend, 'DISPLAY-1').activeWallpaperId).toBe(NEON56);
    // Record the queue head under the DEFAULT (all) filter BEFORE making
    // the pool undrawable (the albums-filtered status queue reads empty).
    const queueHeadBefore = status56(backend).unusedQueue?.[0]?.id;
    expect(queueHeadBefore).toBeTruthy();
    makeNoDrawable56(backend);
    expect(() => backend.handle('monitor_apply_wallpaper', { monitorId: 'DISPLAY-1', source: { kind: 'photo_api' } })).toThrow();
    // Source rollback: still on the workshop runtime, nothing drawn.
    expect(mon56(backend, 'DISPLAY-1').activeSource).toEqual({ kind: 'workshop', wallpaperId: NEON56 });
    expect(mon56(backend, 'DISPLAY-1').activeWallpaperId).toBe(NEON56);
    expect(status56(backend).currentPhotoByMonitor['DISPLAY-1']).toBeNull();
    // Heal the filter: the (unfiltered) queue head is untouched by the
    // failed draw — it consumed no index.
    backend.handle('photo_set_filter', { mode: 'all', featuredOnly: false });
    expect(status56(backend).unusedQueue?.[0]?.id).toBe(queueHeadBefore);
    // Retry: draws exactly the pre-failure queue head.
    backend.handle('monitor_apply_wallpaper', { monitorId: 'DISPLAY-1', source: { kind: 'photo_api' } });
    expect(status56(backend).currentPhotoByMonitor['DISPLAY-1']?.id).toBe(queueHeadBefore);
    expect(mon56(backend, 'DISPLAY-1').activeSource).toEqual({ kind: 'photo_api' });
  });

  it('round-56 #91 mock span scrub SECONDARY index-mirror + healed next leg: deleting the span-routed playlist wallpaper scrubs the item and mirrors the drawn entry AND its index onto the shadowed secondary — a healed playback_next issued from the SECONDARY advances from the MIRRORED index to ORB, never from the stale pre-delete index', () => {
    const backend = createMockBackend(() => {}, () => {});
    backend.handle('playlist_save', {
      playlist: {
        playlistId: 'pl-spanidx56', name: 'SpanIdx56', mode: 'mixed', intervalSeconds: 60,
        items: [
          { kind: 'photo_api_draw' },
          { kind: 'workshop', wallpaperId: NEON56 },
          { kind: 'workshop', wallpaperId: ORB56 },
          { kind: 'photo_api_draw' },
        ],
      },
    });
    backend.handle('settings_update', { settings: { multiMonitorMode: 'span' } });
    backend.handle('monitor_apply_wallpaper', { monitorId: 'DISPLAY-2', source: { kind: 'playlist', playlistId: 'pl-spanidx56' } });
    // Photo item drawn on both span entries; NEON is next.
    for (const id of ['DISPLAY-1', 'DISPLAY-2']) {
      expect(mon56(backend, id).activeWallpaperId, id).toBeNull();
      expect(mon56(backend, id).activeSource, id).toEqual({ kind: 'playlist', playlistId: 'pl-spanidx56' });
    }
    // Advance FROM THE SECONDARY to NEON (scene routes onto both entries),
    // leaving the secondary's stored index at 1 (NEON's pre-delete slot).
    backend.handle('playback_next', { monitorId: 'DISPLAY-2' });
    expect(mon56(backend, 'DISPLAY-1').activeWallpaperId).toBe(NEON56);
    expect(mon56(backend, 'DISPLAY-2').activeWallpaperId).toBe(NEON56);
    // Delete NEON: scrubbed; the drawn entry advances to the first
    // playable survivor (photo at post-scrub index 0) and the shadowed
    // secondary mirrors that entry AND its index (0, not the stale 1).
    backend.handle('library_delete_wallpaper', { wallpaperId: NEON56 });
    const playlists = backend.handle('playlist_list') as Array<{ playlistId: string; items: Array<Record<string, unknown>> }>;
    expect(playlists.find((p) => p.playlistId === 'pl-spanidx56')?.items).toEqual([
      { kind: 'photo_api_draw' },
      { kind: 'workshop', wallpaperId: ORB56 },
      { kind: 'photo_api_draw' },
    ]);
    for (const id of ['DISPLAY-1', 'DISPLAY-2']) {
      expect(mon56(backend, id).activeWallpaperId, id).toBeNull(); // photo item drawn
      expect(mon56(backend, id).activeSource, id).toEqual({ kind: 'playlist', playlistId: 'pl-spanidx56' });
    }
    expect(status56(backend).currentPhotoByMonitor['DISPLAY-1']).not.toBeNull();
    // Healed next FROM THE SECONDARY: from the MIRRORED index (0) it lands
    // on ORB (1); from the stale pre-delete index (1) it would land on the
    // trailing photo item instead. ORB is web, so scene-only span routing
    // installs it on the requested entry alone — primary keeps the photo.
    backend.handle('playback_next', { monitorId: 'DISPLAY-2' });
    expect(mon56(backend, 'DISPLAY-2').activeWallpaperId).toBe(ORB56);
    expect(mon56(backend, 'DISPLAY-1').activeWallpaperId).toBeNull();
  });
});
