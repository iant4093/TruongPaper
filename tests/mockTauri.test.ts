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
  steam_browse_workshop: {query: {search:'',sort:'trending',page:1,days:7,tags:[]}},
  steam_guest_availability: { workshopIds: ['3800000001', '3800000002'] },
  library_import_local: { path: '/Users/me/Videos/clip.mp4' },
  steam_inspect_url: { urlOrId: 'https://steamcommunity.com/sharedfiles/filedetails/?id=2841928371' },
  steam_download_workshop_item: { urlOrId: '3000000001' },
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

  it('applies a saved preset and rejects missing or foreign preset ids (Rust errors)', () => {
    const backend = createMockBackend(() => {}, () => {});
    const scene = 'workshop:2841928371';
    // Give the scene a distinctive adjustments blob BEFORE saving, so the
    // preset must snapshot/restore BOTH blobs (properties AND adjustments),
    // not only the property the old assertion happened to check.
    const savedAdjustments = { volume: 0.11, muted: true, audioSensitivity: 0.5, playbackSpeed: 1.5, fitMode: 'fit_blur', zoom: 1.75, offsetX: 0.25, offsetY: -0.25, brightness: 0.3, contrast: 1.2, saturation: 0.7, hueShift: 1.5 };
    backend.handle('monitor_update_adjustments', { wallpaperId: scene, adjustments: savedAdjustments });
    const beforeSave = backend.state().wallpapers.find((w) => w.wallpaperId === scene)!;
    const saved = backend.handle('wallpaper_save_preset', { wallpaperId: scene, presetName: 'Night' }) as { presetId: string; properties: Record<string, unknown>; adjustments: Record<string, unknown> };
    expect(saved.properties).toEqual(beforeSave.userProperties);
    expect(saved.properties.rain_speed).toBe(1.2);
    expect(saved.adjustments).toEqual(savedAdjustments);
    expect(saved.adjustments).toEqual(beforeSave.adjustments);
    // Mutate BOTH blobs away from the snapshot, then apply: both must restore.
    backend.handle('monitor_update_property', { wallpaperId: scene, propKey: 'rain_speed', propValue: 0.1 });
    backend.handle('monitor_update_adjustments', { wallpaperId: scene, adjustments: { ...savedAdjustments, volume: 0.99, zoom: 9 } });
    backend.handle('wallpaper_apply_preset', { wallpaperId: scene, presetId: saved.presetId });
    const restored = backend.state().wallpapers.find((w) => w.wallpaperId === scene)!;
    expect(restored.userProperties).toEqual(beforeSave.userProperties);
    expect(restored.adjustments).toEqual(savedAdjustments);
    // The Rust db::apply_preset errors on an unknown id (and on another wallpaper's preset).
    expect(() => backend.handle('wallpaper_apply_preset', { wallpaperId: scene, presetId: 'missing' })).toThrow(/preset/i);
    expect(() => backend.handle('wallpaper_apply_preset', { wallpaperId: 'workshop:1966389027', presetId: saved.presetId })).toThrow(/preset/i);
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

  it('parses steam_cancel_download ids and reports whether a download was running', () => {
    const backend = createMockBackend(() => {}, () => {});
    // Valid id, nothing running: Rust returns false (no download registered).
    expect(backend.handle('steam_cancel_download', { urlOrId: '2841928371' })).toBe(false);
    // A download that has started (its progress steps are still pending on timers)
    // is found: Rust returns true.
    backend.handle('steam_download_workshop_item', { urlOrId: '3000000002' });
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

  it('rejects a valid Steam Guard code after the waiting sign-in is cancelled', () => {
    const backend = createMockBackend(() => {}, () => {});
    const login = backend.handle('steam_login_credentials', { username: 'ian', password: 'secret' }) as Promise<unknown>;
    // The caller awaits the login promise; attach its rejection handler up
    // front so cancelling it below is an observed outcome, not unhandled.
    void login.catch(() => {});
    // Cancelling the sign-in clears the waiting finish callback, so a
    // afterwards-submitted valid code has nothing waiting for it.
    backend.handle('steam_cancel_login');
    expect(() => backend.handle('steam_submit_2fa_code', { code: 'AB12C' })).toThrow(/No Steam sign-in is waiting/);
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
    backend.handle('steam_download_workshop_item', { urlOrId: '3000000003' });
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

    // No slug at all (None): every album resets, on-screen entries preserved (1+1).
    backend = createMockBackend(() => {}, () => {});
    backend.handle('photo_reset_history', {});
    expect(history(backend)).toBe(2);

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
    const backend = createMockBackend((e) => events.push(e), (fn) => fn());
    const before = (backend.handle('photo_get_status') as { unusedQueue: Array<{ id: string }> }).unusedQueue[0].id;
    const shown = backend.handle('photo_rotate_next', { monitorId: 'DISPLAY-1' }) as { id: string };
    expect(shown.id).toBe(before);
    expect(events).toContain('wallpaper://changed');
    expect(events).toContain('photo-queue://updated');
  });

  it('simulates download progress and adds the item to the library', async () => {
    const progress: Array<{ progressPercent: number; state: string }> = [];
    const backend = createMockBackend(
      (e, p) => e === 'steam-download://progress' && progress.push(p as never),
      (fn) => fn()
    );
    const id = await backend.handle('steam_download_workshop_item', { urlOrId: '3000000001' });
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
    const fingerprint = backend.handle('application_fingerprint', { wallpaperId: id }) as string;
    expect(fingerprint).toMatch(/^[0-9a-f]{64}$/);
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

  it('accepts the full "<exe>|sha256:<hex>" fingerprint form as well as the bare hex (Rust)', () => {
    // Rust application_set_trusted accepts expected == current full stored
    // fingerprint (`<exe path>|sha256:<hex>`) OR expected == the bare hex;
    // the mock mirrors that equality.
    const backend = createMockBackend();
    const id = 'workshop:1100550912';
    const hex = backend.handle('application_fingerprint', { wallpaperId: id }) as string;
    expect(hex).toMatch(/^[0-9a-f]{64}$/);
    expect(backend.handle('application_set_trusted', { wallpaperId: id, expectedFingerprint: hex })).toBeNull();
    expect(backend.handle('application_is_trusted', { wallpaperId: id })).toBe(true);
    const fullForm = `/mock/TruongPaper/workshop/1100550912/aquarium.exe|sha256:${hex}`;
    const fresh = createMockBackend();
    expect(fresh.handle('application_set_trusted', { wallpaperId: id, expectedFingerprint: fullForm })).toBeNull();
    expect(fresh.handle('application_is_trusted', { wallpaperId: id })).toBe(true);
    // Wrong-path full form (correct hex, different exe path) is neither the
    // bare hex nor the current full fingerprint: Rust rejects it and records
    // no trust — the hex alone inside a fabricated path must not pass.
    const wrongPath = createMockBackend();
    const wrongPathForm = `/mock/TruongPaper/workshop/1100550912/evil.exe|sha256:${hex}`;
    expect(() => wrongPath.handle('application_set_trusted', { wallpaperId: id, expectedFingerprint: wrongPathForm }))
      .toThrow(/changed since it was reviewed/);
    expect(wrongPath.handle('application_is_trusted', { wallpaperId: id })).toBe(false);
    // Right path, wrong hex: equally rejected, nothing recorded.
    const wrongHexForm = `/mock/TruongPaper/workshop/1100550912/aquarium.exe|sha256:${'0'.repeat(64)}`;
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
});
