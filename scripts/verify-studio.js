// Runs inside Studio via the Rust CI example. This file never enters the frontend bundle.
async function verifyStudio(files) {
  const ipc = (name, args = {}) => window.__TAURI_INTERNALS__.invoke(name, args);
  const emit = (event, payload) => ipc('plugin:event|emit', { event, payload });
  const report = (detail, status = 'step') => emit('creator-test', { detail, status });
  const sleep = (ms) => new Promise((resolve) => setTimeout(resolve, ms));
  const next = () => sleep(45);
  const $ = (s, el = document) => el.querySelector(s);
  const all = (s, el = document) => Array.from(el.querySelectorAll(s));
  const label = (s, el = document) =>
    all('[aria-label]', el).find((x) => x.getAttribute('aria-label') === s);
  const name = (b) => b.getAttribute('aria-label') ?? b.textContent.trim();
  const button = (s, el = document) =>
    all('button,[role="menuitem"]', el).find((b) => name(b) === s);
  const assert = (ok, msg) => {
    if (!ok) throw Error(msg);
  };
  let step = 'boot';
  const mark = async (s) => {
    step = s;
    await report(s);
  };
  const wait = async (fn, msg, timeout = 9000) => {
    const deadline = Date.now() + timeout;
    do {
      const v = await fn();
      if (v) return v;
      await sleep(50);
    } while (Date.now() < deadline);
    throw Error('Timed out waiting for ' + msg);
  };
  const fixtureStep = async (mode) => {
    window.__fixtureStep = null;
    await report('Fixture ' + mode, mode);
    await wait(() => window.__fixtureStep === mode, mode, 22000);
  };
  const click = async (s, el = document, mods = {}) => {
    const b = await wait(() => {
      const b = typeof s === 'string' ? button(s, el) : s;
      return b && !b.disabled && b;
    }, s + ' button');
    b.scrollIntoView({ block: 'nearest' });
    b.focus({ preventScroll: true });
    b.dispatchEvent(new MouseEvent('click', { bubbles: true, cancelable: true, ...mods }));
    await next();
  };
  const field = (s, el = document) => {
    const e = label(s, el);
    assert(e, 'Missing ' + s);
    return e;
  };
  const change = (el, v) => {
    const proto =
      el.tagName === 'TEXTAREA' ? HTMLTextAreaElement.prototype : HTMLInputElement.prototype;
    Object.getOwnPropertyDescriptor(proto, 'value').set.call(el, String(v));
    el.dispatchEvent(new Event('input', { bubbles: true }));
    el.dispatchEvent(new Event('change', { bubbles: true }));
  };
  const fill = async (s, v, scope = document) => {
    const el = typeof s === 'string' ? field(s, scope) : s;
    assert(!el.matches(':disabled'), 'Field disabled ' + s);
    el.focus();
    change(el, v);
    await next();
    el.blur();
    await next();
  };
  const key = async (k, mods = {}, el = document.body) => {
    for (const type of ['keydown', 'keyup'])
      el.dispatchEvent(
        new KeyboardEvent(type, {
          key: k,
          code: k === ' ' ? 'Space' : k,
          bubbles: true,
          cancelable: true,
          ...mods,
        }),
      );
    await next();
  };
  const saved = async () => {
    await next();
    await wait(() => $('.cr-status')?.textContent.trim() === 'Saved', 'autosave', 15000);
  };
  const project = async (title) => {
    const item = (await ipc('library_list_wallpapers')).find((w) => w.title === title);
    assert(item, 'Project not in Library ' + title);
    return ipc('creator_open', { wallpaperId: item.wallpaperId, copy: false });
  };
  const color = () => {
    const c = $('.cr-art canvas');
    return c?.getContext('2d').getImageData(Math.floor(c.width / 2), Math.floor(c.height / 2), 1, 1)
      .data;
  };
  const fixture = 'Recovery fixture';
  const restored = 'Recovered paint';
  try {
    await mark('Native ' + files.phase + ' started in ' + navigator.userAgent);
    await wait(() => button('Creator'), 'Studio');
    if (files.phase.startsWith('library')) {
      await library();
      return report('Native Library checks complete', 'done');
    }
    if (files.phase.startsWith('photos')) {
      await photography();
      return report('Native Photography checks complete', 'done');
    }
    if (!$('.cr-gallery')) await click('Creator');
    await wait(() => $('.cr-gallery'), 'Creator');
    if (files.phase === 'edit') {
      await click('New wallpaper');
      await wait(() => label('Project title'), 'new project');
      await fill('Project title', fixture);
      await click('Add image');
      await wait(() => button('Hide Blue field'), 'image picker');
      await wait(() => color()?.[2] > 170, 'image decode');
      await click('Duplicate layer');
      await saved();
      const { project: p } = await project(fixture);
      assert(
        p.layers.length === 2 && p.layers[0].asset === p.layers[1].asset,
        'Duplicated layers must share media',
      );
      await click('Add image');
      await wait(() => all('[data-layer]').length === 3, 'another image for undo');
      await saved();
      await click('Delete layer');
      await saved();
      await fixtureStep('creator-undo-retained');
      await mark('Saved with one shared asset and another still available to Undo');
      change(field('Project title'), restored);
      assert(
        JSON.parse(localStorage.getItem('truongpaper.creator.draft.v1'))?.project.title ===
          restored,
        'Latest edit missing from backup',
      );
      return report('Draft written, interrupting process before autosave', 'interrupt');
    }
    await wait(() => button('Recover project'), 'crash recovery');
    assert($('.cr-recover').textContent.includes(restored), 'Recovery banner shows old title');
    await click('Recover project');
    await wait(() => button('Relink'), 'missing asset after crash');
    assert(
      button('Export project').disabled && button('Set wallpaper').disabled,
      'Blocked actions',
    );
    await click('Relink');
    await wait(() => !$('.cr-missing') && color()?.[0] > 183, 'replacement file decoded');
    await saved();
    const { project: p, wallpaperId: recoveryId } = await project(restored);
    assert(
      p.layers.length === 2 && p.layers[0].asset === p.layers[1].asset,
      'Relink did not fix both copies',
    );
    assert(
      !localStorage.getItem('truongpaper.creator.draft.v1'),
      'Recovery still pending after save',
    );
    await click('Undo');
    await wait(() => button('Relink'), 'undo relink');
    await click('Redo');
    await saved();
    await click('Export project');
    await wait(() => !$('.cr-editor [inert]'), 'folder export');
    await click('Back to projects');
    await fixtureStep('creator-quit-cleaned');
    await mark('Recovery, missing media, relink, undo, redo and portable export passed');
    await click('Import');
    await click('Open folder');
    await click('Open a copy');
    await wait(() => color()?.[0] === 205, 'reimported media');
    assert(all('[data-layer]').length === 2, 'Export lost shared layers');
    await fill('Project title', 'Independent portable copy');
    await click('Hide Blue field');
    await saved();
    const independent = await project('Independent portable copy');
    const original = await ipc('creator_open', { wallpaperId: recoveryId, copy: false });
    assert(
      independent.wallpaperId !== recoveryId &&
        independent.installDir !== original.installDir &&
        independent.project.layers[0].asset === independent.project.layers[1].asset &&
        independent.missing.length === 0 &&
        independent.project.layers[0].hidden &&
        !original.project.layers[0].hidden &&
        original.project.title === restored,
      'Import overwrote the source project',
    );
    await click('Hide Blue field copy', document, { altKey: true });
    await click('Hide Blue field copy');
    await saved();
    await fixtureStep('creator-solo-thumbnail');
    await click('Exit solo');
    await click('Undo');
    await saved();
    await mark('Full-project thumbnail saved while soloing an image');
    await mark('Forcing a failed disk save after importing a new copy');
    await fixtureStep('block-save');
    await click('Add image');
    await wait(() => all('[data-layer]').length === 3, 'extra image layer');
    await wait(() => button('Retry'), 'failed autosave');
    await click('Back to projects');
    await wait(() => $('.confirm-dialog'), 'discard prompt');
    await click('Cancel', $('.confirm-dialog'));
    assert(all('[data-layer]').length === 3, 'Cancel lost an edit');
    await fixtureStep('check-cancel');
    await click('Back to projects');
    await wait(() => $('.confirm-dialog'), 'second discard prompt');
    await fixtureStep('creator-unblock');
    window.dispatchEvent(new Event('pagehide'));
    await sleep(800);
    const duringDiscard = await ipc('creator_open', {
      wallpaperId: independent.wallpaperId,
      copy: false,
    });
    assert(duringDiscard.project.layers.length === 2, 'Save retried while awaiting discard');
    await click('Discard changes');
    await wait(() => $('.cr-gallery'), 'projects after round trip');
    await fixtureStep('check-discard');
    const reopened = await project('Independent portable copy');
    assert(reopened.project.layers.length === 2 && !reopened.missing.length, 'Lost saved copy');
    assert(!localStorage.getItem('truongpaper.creator.draft.v1'), 'Discard left a draft');
    await mark('Cancel kept both files, discard removed only the unused copy');
    await fixtureStep('creator-empty-media');
    await click('Independent portable copy');
    await wait(() => button('Relink'), 'empty file offered for repair');
    assert(button('Export project').disabled, 'Empty-file project allowed export');
    await click('Relink');
    await wait(() => !$('.cr-missing'), 'empty file replaced');
    await saved();
    await click('Back to projects');
    assert(
      (await project('Independent portable copy')).missing.length === 0,
      'Empty file not repaired',
    );
    await mark('Reopened a portable folder, decoded its media and edited a separate copy');
    await exercises();
    await report('Native editor checks complete', 'done');
  } catch (e) {
    await report(
      step +
        ' | ' +
        String(e) +
        ' | ' +
        (e?.stack ?? '') +
        ' | ' +
        document.body.innerText.slice(-1400) +
        ' | ' +
        all('button').map(name).filter(Boolean).slice(-40).join(', '),
      'fail',
    );
  }
  async function library() {
    const paths = files.paths;
    const wallpaperId = 'workshop:' + paths.id;
    const list = () => ipc('library_list_wallpapers');
    const scan = () => ipc('steam_sync_local_folders');
    const current = async () => (await ipc('monitors_list'))[0];
    const { monitorId } = await current();
    const set = (source) => ipc('monitor_apply_wallpaper', { monitorId, source });
    const apply = (id) => set({ kind: 'workshop', wallpaperId: id });
    const remove = (id) => ipc('library_delete_wallpaper', { wallpaperId: id });
    const prop = (propKey, propValue) =>
      ipc('monitor_update_property', { wallpaperId, propKey, propValue });
    const playlistName = 'Restart fixture';
    const draftName = 'Unfinished playlist edit';
    const savedPlaylist = async () =>
      (await ipc('playlist_list')).find((p) => p.name === playlistName);
    const expectFailure = async (work, why) => {
      try {
        await work;
      } catch {
        return;
      }
      throw Error(why);
    };
    const verifyRestored = async () => {
      const item = (await list()).find((w) => w.wallpaperId === wallpaperId);
      assert(
        item?.isFavorite && item.userProperties.speed === 3 && item.adjustments.zoom === 1.5,
        'Lost customization',
      );
      const presets = (await ipc('wallpaper_list_presets'))[wallpaperId];
      assert(presets?.length === 1 && presets[0].name === 'Initial', 'Lost or duplicated preset');
    };
    if (files.phase === 'library-login') {
      const card = await wait(() => $('.load-error-card'), 'failure before Studio opened');
      const failed = await current();
      assert(failed.loadError && card.textContent.includes('Original clip'), 'Wrong startup error');
      assert(
        $('.now-playing-meta').textContent.includes('Load failed'),
        'Player showed Playing on failure',
      );
      await click('Try again', card);
      await fixtureStep('library-clip');
      await wait(() => !$('.load-error-card'), 'startup error cleared after retry');
      const retried = await current();
      assert(
        !retried.loadError && retried.activeWallpaperId === failed.activeWallpaperId,
        'Retry lost the clip or its error persisted',
      );
      await mark(
        'Login with Studio closed, video failure in background and successful Retry on first open',
      );
      await fixtureStep('library-break-player');
      await click(
        'Dismiss',
        await wait(() => $('.load-error-card'), 'second player failure', 15000),
      );
      assert(
        !$('.load-error-card') && $('.now-playing-meta').textContent.includes('Load failed'),
        'Dismiss reported a false recovery',
      );
      await apply(retried.activeWallpaperId);
      await fixtureStep('library-clip');
      await wait(
        () => !$('.now-playing-meta').textContent.includes('Load failed'),
        'player recovered after dismissal',
      );
      if (!paths.windows) {
        await click('Library');
        const program = await wait(
          () => button('Set as wallpaper: Windows fixture'),
          'Windows-only install',
        );
        assert(program.disabled, 'macOS offered a program for playback');
        await click('Details for Windows fixture');
        await wait(() => button('Windows only')?.disabled, 'program availability in details');
        await click('Close wallpaper details');
      }
      await click('Playlists');
      await click('Edit Offline rotation');
      await wait(() => button('Remove Original clip'), 'playable entry');
      assert(!button('Add Windows fixture'), 'Playlist offered an unsupported program');
      await click('Remove Workshop #111 from playlist');
      assert(button('Remove Workshop #222 from playlist'), 'Removed both offline items');
      await click('Save playlist');
      await wait(async () => {
        const saved = (await ipc('playlist_list')).find((p) => p.name === 'Offline rotation');
        return (
          saved?.items.length === 2 &&
          saved.items[0].wallpaperId === retried.activeWallpaperId &&
          saved.items[1].wallpaperId === 'workshop:222'
        );
      }, 'only the selected offline entry removed on disk');
      await mark(
        'Unavailable entries stayed out of playback choices and could be removed individually',
      );
      await click('Library');
      await click('Import from computer…');
      await fixtureStep('library-hold-copy');
      try {
        await click('Folder with project.json');
        await wait(() => window.__copyActive && button('Importing…'), 'active native copy');
        const blocked = await ipc('install_native_update').catch((error) => error);
        assert(
          blocked?.hostsStopped === false && blocked.message.includes('being imported'),
          'Update did not protect import',
        );
        await click('Details for Offline rotation');
        await wait(() => label('Wallpaper details'), 'playlist details while importing');
      } finally {
        await emit('finish-import', {});
      }
      await wait(
        () =>
          !button('Importing…') && document.body.textContent.includes('Imported “Original clip”'),
        'import finished',
      );
      const popup = label('Wallpaper details');
      assert(
        popup?.textContent.includes('Offline rotation') && !button('Remove from library…', popup),
        'Finishing an import changed the open playlist',
      );
      await click('Close wallpaper details');
      await mark('Manual update deferred during import and the open playlist kept its own actions');
      await click('Displays');
      const span = await wait(
        () =>
          all('.toggle-row')
            .find((row) => row.textContent.includes('Span one wallpaper'))
            ?.querySelector('input'),
        'Span switch',
      );
      assert(!span.checked, 'Unexpected initial display mode');
      span.click();
      await wait(
        async () => (await ipc('settings_get')).multiMonitorMode === 'span',
        'Span stored',
      );
      await wait(
        () =>
          button('Copy source to all displays')?.disabled &&
          document.body.textContent.includes('Turn off Span to copy'),
        'Span explanation',
      );
      span.click();
      await wait(
        async () => (await ipc('settings_get')).multiMonitorMode === 'independent',
        'independent displays restored',
      );
      await mark('Span disabled copying, explained why and switched back to independent displays');
      return;
    }
    if (files.phase === 'library-reopen') {
      await wait(async () => (await current()).activeSource.kind === 'none', 'stop on restart');
      await wait(() => button('Current wallpaper')?.disabled, 'system wallpaper has no details');
      await fixtureStep('library-stopped');
      await verifyRestored();
      assert(
        !(await list()).some((w) => w.title === 'Original clip' || w.title === 'Legacy preset'),
        'Removed item returned',
      );
      const original = await savedPlaylist();
      assert(original, 'Draft overwrote the saved playlist on restart');
      await click('Playlists');
      await wait(() => label('Playlist name')?.value === draftName, 'restored playlist edit');
      await click('Cancel', $('.playlist-editor').parentElement);
      await wait(() => !label('Playlist name') && button('Edit ' + playlistName), 'cancel draft');
      await click('Library');
      await wait(() => label('Search library'), 'Library after cancellation');
      await click('Playlists');
      await click('Edit ' + playlistName);
      await wait(() => label('Playlist name')?.value === playlistName, 'original playlist');
      assert(
        (await savedPlaylist())?.playlistId === original.playlistId,
        'Cancel replaced playlist',
      );
      await click('Cancel', $('.playlist-editor').parentElement);
      await mark(
        'Restart preserved No wallpaper, customizations, removals and a cancellable playlist edit',
      );
      return;
    }
    await click('Library');
    await wait(() => label('Search library'), 'Library loaded');
    await fill('Search library', 'unsupported');
    await click('Details for Legacy preset');
    const details = await wait(() => label('Wallpaper details'), 'legacy details');
    assert(!button('Set as wallpaper', details), 'Unsupported project offers Apply');
    await expectFailure(apply('local:old-preset'), 'Unsupported project activated');
    await click('Remove from library…', details);
    await click('Remove', await wait(() => $('[role="alertdialog"]'), 'confirm'));
    await wait(
      async () => !(await list()).some((w) => w.title === 'Legacy preset'),
      'legacy removal',
    );
    await mark('Older unsupported project is searchable and removable without activating');

    // Keep a third cached photo queued even after the Windows Next check.
    await ipc('photo_toggle_album', { albumSlug: 'ci-forest', enabled: true });
    await ipc('photo_toggle_album', { albumSlug: 'ci-peaks', enabled: true });
    await set({ kind: 'photo_api' });
    await fixtureStep('photo-presented');
    if (paths.windows) {
      const bad = await ipc('library_import_local', { path: paths.program });
      const args = { wallpaperId: bad.wallpaperId };
      await ipc('wallpaper_approve_application', args);
      assert(await ipc('wallpaper_application_approved', args), 'Approval did not persist');
      const photoId = async () =>
        (await ipc('photo_get_status')).currentPhotoByMonitor[monitorId]?.id;
      const before = await photoId();
      await expectFailure(apply(bad.wallpaperId), 'Invalid executable started');
      assert(
        (await current()).activeSource.kind === 'photo_api' &&
          before &&
          (await photoId()) === before,
        'A failed program launch replaced the photo or its selection',
      );
      await fixtureStep('photo-presented');
      await ipc('photo_rotate_next', { monitorId });
      await wait(async () => (await photoId()) !== before, 'Next after failed application');
      await fixtureStep('photo-presented');
      await remove(bad.wallpaperId);
      await mark(
        'Approved application launch failure preserved the visible photo, saved source and Next',
      );
    }

    const clip = await ipc('library_import_local', { path: paths.video });
    for (const mode of ['library-break-video', 'library-bad-type']) {
      await fixtureStep(mode);
      await expectFailure(
        ipc('library_import_local', { path: paths.video }),
        'Invalid replacement was accepted',
      );
      assert(
        (await list()).find((w) => w.wallpaperId === clip.wallpaperId)?.title === 'Original clip',
        'Reimport lost the working clip',
      );
    }
    await click('Photography');
    await wait(() => button('Show next') && !button('Show next').disabled, 'queued photo action');
    assert(
      document.body.textContent.includes('up to 3 matching photos to get started'),
      'Photography omitted the initial cache exception',
    );
    await apply(clip.wallpaperId);
    await fixtureStep('library-clip');
    await wait(
      () => document.body.textContent.includes('is not showing photos.'),
      'Photography over video',
    );
    assert(!button('Show next'), 'Photography offers Next over a video');
    await click('Library');
    await fixtureStep('library-cycle');
    await fixtureStep('library-clip');
    await mark('Original clip decodes after two bad replacements and three tray reopen cycles');
    const retryClip = async () => {
      await fixtureStep('library-break-player');
      const card = await wait(() => $('.load-error-card'), 'late video load failure', 15000);
      await click('Try again', card);
      await fixtureStep('library-clip');
      await wait(() => !$('.load-error-card'), 'successful Retry dismissed the warning');
      assert((await current()).activeWallpaperId === clip.wallpaperId, 'Retry changed wallpaper');
    };
    await retryClip();
    await mark('Try again replaced a failed video player with a fresh decoded frame');
    await fixtureStep('library-battery');
    await fixtureStep('library-clip');
    await mark(
      'A battery still was presented and the same running video returned on power restore',
    );
    await set({ kind: 'none' });
    await ipc('photo_toggle_album', { albumSlug: 'ci-peaks', enabled: false });
    await ipc('photo_toggle_album', { albumSlug: 'ci-forest', enabled: false });

    assert(
      (await scan()).some((w) => w.wallpaperId === wallpaperId),
      'Workshop scan',
    );
    await ipc('library_set_favorite', { wallpaperId, favorite: true });
    await prop('speed', 3);
    await ipc('monitor_update_adjustments', {
      wallpaperId,
      adjustments: { zoom: 1.5, volume: 0.4 },
    });
    const preset = await ipc('wallpaper_save_preset', { wallpaperId, presetName: 'Initial' });
    await apply(wallpaperId);
    await fixtureStep('library-reset');
    await prop('text', 'Before reset');
    await fixtureStep('library-edited');
    await fixtureStep('library-reload');
    await mark('Web reload kept the live property, zoom, volume and visible document');
    await ipc('wallpaper_apply_preset', { wallpaperId, presetId: preset.presetId });
    await fixtureStep('library-reset');
    await set({ kind: 'none' });
    await mark('A live Web wallpaper reset a property without a default');

    await fixtureStep('library-missing');
    assert(
      !(await scan()).some((w) => w.wallpaperId === wallpaperId),
      'Offline item remained visible',
    );
    await fixtureStep('library-rename');
    assert(
      (await scan()).find((w) => w.wallpaperId === wallpaperId)?.title === 'Returned wallpaper',
      'Stale title',
    );
    await verifyRestored();
    await apply(wallpaperId);
    await fixtureStep('library-reset');
    await ipc('backup_export', { path: paths.backup });
    await remove(wallpaperId);
    await click('Settings');
    await click('Restore from backup…');
    const confirm = await wait(() => $('[role="alertdialog"]'), 'backup confirmation');
    assert(
      confirm.textContent.includes('merges playlists'),
      'Restore did not explain playlist merging',
    );
    await click('Restore', confirm);
    await wait(() => button('Download missing (1)'), 'backup identified the missing wallpaper');
    // The pending export below checks the exact ID, display and preset before the file returns.
    await click('Library');
    await ipc('backup_export', { path: paths.interim });
    await fixtureStep('library-waiting');
    await fixtureStep('library-reinstall');
    await scan();
    await verifyRestored();
    assert((await current()).activeWallpaperId === wallpaperId, 'Delayed restore lost the display');
    await fixtureStep('library-reset');
    await mark(
      'Folder return, pending re-export and delayed restore preserved display, favorite, properties and preset',
    );

    const playlist = await ipc('playlist_save', {
      playlist: {
        playlistId: '',
        name: 'Delete while playing',
        mode: 'workshop_only',
        intervalSeconds: 3600,
        items: [wallpaperId, clip.wallpaperId].map((id) => ({ kind: 'workshop', wallpaperId: id })),
      },
    });
    const selection = { kind: 'playlist', playlistId: playlist.playlistId };
    await set(selection);
    assert((await current()).activeWallpaperId === wallpaperId, 'Wrong playlist start');
    await ipc('playback_next', { monitorId });
    await wait(
      async () => (await current()).activeWallpaperId === clip.wallpaperId,
      'second playlist entry',
    );
    await fixtureStep('library-clip');
    await retryClip();
    assert(
      (await current()).activeSource.playlistId === playlist.playlistId,
      'Retry left playlist',
    );
    await expectFailure(
      ipc('monitor_apply_wallpaper', {
        monitorId,
        source: selection,
        retryWallpaperId: wallpaperId,
      }),
      'An outdated retry replaced the current video',
    );
    await fixtureStep('library-clip');
    await mark('Retry kept the second playlist entry and ignored a stale retry');
    // Submit Stop on the actual release event, even if the temporary fallback
    // is already None. Polling after deletion could test an unrelated later stop.
    const event = 'wallpaper://changed';
    let deleting = false;
    let stop;
    const eventId = await ipc('plugin:event|listen', {
      event,
      target: { kind: 'Any' },
      handler: window.__TAURI_INTERNALS__.transformCallback(({ payload }) => {
        if (!deleting || stop || payload.monitorId !== monitorId) return;
        if (payload.source.kind === 'none' || payload.source.kind === 'photo_api')
          stop = set({ kind: 'none' });
      }),
    });
    try {
      deleting = true;
      await remove(clip.wallpaperId);
      deleting = false;
      assert(stop, 'Deletion completed before Stop was submitted during the handoff');
      await stop;
    } finally {
      window.__TAURI_EVENT_PLUGIN_INTERNALS__.unregisterListener(event, eventId);
      await ipc('plugin:event|unlisten', { event, eventId });
    }
    assert((await current()).activeSource.kind === 'none', 'Older removal undid a newer stop');
    await wait(() => button('Current wallpaper')?.disabled, 'Current wallpaper while stopped');
    await fixtureStep('library-stopped');
    const remaining = (await ipc('playlist_list')).find(
      (p) => p.playlistId === playlist.playlistId,
    );
    assert(
      remaining.items.length === 1 && remaining.items[0].wallpaperId === wallpaperId,
      'Playlist was not repaired',
    );
    await mark('Playlist handoff respected the newer stop and retained its other wallpaper');
    // Use the editor for this fixture. The direct IPC playlist above did not
    // populate Studio's in-memory list.
    await click('Playlists');
    const create = await wait(
      () => button('New playlist') || button('Create your first playlist'),
      'playlist creator',
    );
    await click(create);
    await wait(() => label('Playlist name'), 'new playlist');
    await fill('Playlist name', playlistName);
    await click('Photos');
    await click('Save playlist');
    await click('Edit ' + playlistName);
    await wait(() => label('Playlist name')?.value === playlistName, 'edit saved playlist');
    await fill('Playlist name', draftName);
    await click('Library');
    await wait(() => label('Search library'), 'leave unsaved playlist');
    assert(await savedPlaylist(), 'Unsaved edit changed the original playlist');
    await mark('Saved playlist has an outstanding edit for the restart check');
  }

  async function photography() {
    const status = () => ipc('photo_get_status');
    const monitors = await ipc('monitors_list');
    assert(monitors.length, 'No test display');
    const { monitorId } = monitors[0];
    const current = (s) => s.currentPhotoByMonitor[monitorId];
    if (files.phase === 'photos-resume') {
      // Check the actual cold start. Applying a source here would mask a broken restore.
      const playlist = (await ipc('playlist_list')).find((p) => p.name === 'Album rotation');
      assert(playlist?.intervalSeconds === 1800, 'Timed playlist was not persisted');
      const initial = await status();
      assert(initial.noAlbumsSelected && current(initial)?.id === 'forest', 'Lost saved photo');
      await fixtureStep('photo-presented');
      const display = (await ipc('monitors_list')).find((m) => m.monitorId === monitorId);
      assert(display.activeSource.playlistId === playlist.playlistId, 'Restart lost playlist');
      await ipc('photo_clear_cache');
      assert(current(await status())?.id === 'forest', 'Clear cache removed the restored photo');
      await fixtureStep('photo-presented');
      await ipc('photo_blacklist_and_skip', { photoId: 'forest' });
      await fixtureStep('photo-system');
      assert(!current(await status()), 'Hide left the restored photo attached');
      await mark(
        'Timed startup retained the last photo with no albums and protected it until Hide',
      );
      return;
    }
    for (const m of monitors) {
      await ipc('monitor_apply_wallpaper', {
        monitorId: m.monitorId,
        source: { kind: m.monitorId === monitorId ? 'photo_api' : 'none' },
      });
    }
    await click('Photography');
    await wait(() => button('Manage albums'), 'empty selection notice');
    const toggle = async (title, enabled) => {
      const field = await wait(() => label('Use ' + title), title);
      assert(field.checked !== enabled, 'Unexpected starting state for ' + title);
      await click(field);
      await wait(() => label('Use ' + title)?.checked === enabled, title + ' toggle');
    };
    const waitStatus = async (test, description) =>
      wait(
        async () => {
          const s = await status();
          return test(s) && s;
        },
        description,
        20000,
      );
    const verifyEmpty = async () => {
      await waitStatus((s) => s.noAlbumsSelected && !s.unusedQueue.length, 'empty queue');
      assert(
        (await ipc('photo_list_saved')).length === 0,
        'Public cache leaked through empty albums',
      );
      await wait(() => button('Get new photos')?.disabled, 'refill disabled');
      await click('Manage albums');
      assert(
        document.activeElement === label('Ian Truong Photography album link or slug'),
        'Album shortcut missed its target',
      );
      let blocked = false;
      try {
        await ipc('photo_rotate_next', { monitorId });
      } catch (error) {
        blocked = String(error).includes('enable a saved album');
      }
      assert(blocked, 'Manual rotation escaped an empty selection');
    };
    await verifyEmpty();
    const initial = await status();
    assert(initial.filterMode === 'albums' && !current(initial), 'Unexpected initial source');
    if (files.phase === 'photos') {
      assert(initial.blacklistCount === 1, 'Missing old hidden photo');
      await toggle('CI Peaks', true);
      const first = current(
        await waitStatus((s) => current(s)?.albumSlug === 'ci-peaks', 'first photo'),
      );
      await fixtureStep('photo-presented');
      await toggle('CI Peaks', false);
      await verifyEmpty();
      assert(
        current(await status())?.id === first.id,
        'Deselecting albums replaced the current photo',
      );
      await mark('Empty selection held current photo and blocked public cache, Next and refill');
      await toggle('CI Peaks', true);
      await wait(() => $('.photo-current'), 'current photo');
      await click('Hide', $('.photo-current'));
      await waitStatus(
        (s) =>
          s.blacklistCount === 2 &&
          current(s)?.albumSlug === 'ci-peaks' &&
          current(s).id !== first.id,
        'cached replacement',
      );
      await fixtureStep('photo-presented');
      await mark('Hide immediately replaced a photo from the selected album');
      await click('Hide', $('.photo-current'));
      await waitStatus(
        (s) => s.blacklistCount === 3 && !current(s),
        'empty display after last hide',
      );
      await wait(
        () => document.body.textContent.includes('Showing the system wallpaper'),
        'fallback notice',
      );
      await fixtureStep('photo-system');
      await toggle('CI Peaks', false);
      await verifyEmpty();
      await mark('Hiding last photo detached the deleted files and preserved the source');
    } else {
      assert(initial.blacklistCount === 3, 'Restart lost hidden photos');
      await fixtureStep('photo-system');
      await toggle('CI Forest', true);
      await waitStatus(
        (s) => current(s)?.id === 'forest',
        'automatic recovery from system wallpaper',
      );
      await fixtureStep('photo-presented');
      await mark('Restart retained hidden photos and enabling an album resumed the desktop');
      await click('Show all photos again');
      await waitStatus(
        (s) => s.blacklistCount === 0 && s.historyCount === 1 && current(s)?.id === 'forest',
        'manual reset preserving visible photo',
      );
      await fixtureStep('photo-restore');
      await click('Remove CI Forest');
      const confirm = await wait(() => $('[role="alertdialog"]'), 'remove album confirmation');
      await click('Remove album', confirm);
      await verifyEmpty();
      assert(current(await status())?.id === 'forest', 'Last album removal replaced wallpaper');
      await toggle('CI Peaks', true);
      await click('Next photo', $('.photo-current'));
      await waitStatus((s) => current(s)?.id === 'peak-a', 'previously hidden photo');
      await fixtureStep('photo-presented');
      await mark(
        'Manual reset restored hidden IDs and an unplugged display did not reserve the only photo',
      );

      await click('Playlists');
      await click('Create your first playlist');
      await wait(() => label('Playlist name'), 'new playlist editor');
      await fill('Playlist name', 'Album rotation');
      await click('Photos');
      await click('Library');
      await wait(() => !label('Playlist name'), 'left the editor');
      await click('Playlists');
      await wait(
        () => label('Playlist name')?.value === 'Album rotation',
        'restored playlist draft',
      );
      await click(field('Change every'));
      const manual = await wait(
        () => all('[role="option"]').find((o) => o.textContent.includes('Never (manual only)')),
        'manual playlist option',
      );
      await click(manual);
      await click('Save playlist');
      await wait(() => button('Edit Album rotation'), 'saved photo playlist');
      const saved = (await ipc('playlist_list')).find((p) => p.name === 'Album rotation');
      assert(saved?.intervalSeconds === 0, 'Manual playlist was clamped to a timed interval');
      const bundle = {
        format: 'truongpaper-playlists',
        version: 1,
        playlists: [
          { ...saved, playlistId: 'pending-copy' },
          { ...saved, name: 'Overwritten original' },
        ],
      };
      let rejected = false;
      try {
        await ipc('playlist_import', { bundle });
      } catch (error) {
        rejected = String(error).includes('already exists');
      }
      const after = await ipc('playlist_list');
      assert(
        rejected && after.length === 1 && after[0].name === saved.name,
        'A failed playlist import changed the library',
      );
      await mark(
        'Playlist draft survived navigation, manual rotation saved and failed import rolled back',
      );
      await click('Library');
      await click('Set as wallpaper: Album rotation');
      await wait(() => button('Currently using Album rotation'), 'active playlist');
      const display = async () =>
        (await ipc('monitors_list')).find((m) => m.monitorId === monitorId);
      const source = (await display()).activeSource;
      assert(source.kind === 'playlist' && source.playlistId, 'Missing active playlist');
      await click('Pause', $('.playback-bar'));
      await wait(async () => (await display()).userPaused, 'paused playlist');
      await click('Resume', $('.playback-bar'));
      await wait(async () => !(await display()).userPaused, 'resumed playlist');
      await click('Photography');
      const card = await wait(() => $('.photo-current'), 'current playlist photo');
      await wait(
        () =>
          button('Switch to Photos') &&
          $('.photo-use-here')?.textContent.includes('showing a photo from a playlist'),
        'playlist photo identified without changing source',
      );
      await click('Hide', card);
      await waitStatus((s) => s.blacklistCount === 1 && !current(s), 'empty photo playlist');
      await fixtureStep('photo-system');
      await click('All public photos');
      await waitStatus((s) => current(s)?.id === 'forest', 'playlist resumes from the cache');
      await fixtureStep('photo-presented');
      assert((await display()).activeSource.playlistId === source.playlistId, 'Hide lost playlist');
      await mark(
        'Playlist survived pause, resume, hiding the last photo and changing photo source',
      );
      await ipc('photo_toggle_album', { albumSlug: 'ci-peaks', enabled: false });
      await ipc('photo_set_filter', { mode: 'albums', featuredOnly: false });
      await ipc('playlist_save', { playlist: { ...saved, intervalSeconds: 1800 } });
      await waitStatus(
        (s) => s.noAlbumsSelected && current(s)?.id === 'forest',
        'timed restart setup',
      );
      await fixtureStep('photo-presented');
      await mark('Timed photo playlist ready for restart with all albums disabled');
    }
  }
  async function exercises() {
    const rect = (e) => e.getBoundingClientRect();
    const fit = (s) => {
      const el = $(s);
      assert(
        el && el.scrollWidth <= el.clientWidth + 3,
        s + ' overflow at ' + innerWidth + 'px (' + el?.scrollWidth + '/' + el?.clientWidth + ')',
      );
    };
    const row = (n) => all('.cr-layer button[title]').find((el) => el.title === n);
    const menu = async (el) => {
      el.dispatchEvent(
        new MouseEvent('contextmenu', {
          bubbles: true,
          cancelable: true,
          clientX: innerWidth - 2,
          clientY: innerHeight - 2,
        }),
      );
      const m = await wait(() => $('.cr-context'), 'layer menu');
      assert(
        rect(m).right <= innerWidth && rect(m).bottom <= innerHeight,
        'Menu cut off at screen edge',
      );
      return m;
    };
    const choose = async (n, t) => {
      const trigger = field(n);
      await click(trigger);
      const option = await wait(
        () => all('[role="option"]').find((o) => o.textContent.trim() === t),
        n + ' option ' + t,
      );
      await click(option);
      assert(!$('.dropdown [role=listbox]'), n + ' stayed open');
    };
    const hex = async (v, index = 0) => {
      await click(all('.property-color')[index]);
      const input = await wait(() => $('.color-picker-hex input'), 'color editor');
      await fill(input, v);
      await click($('.color-picker-actions [type=submit]'));
      assert(!$('.color-picker-hex'), 'color was not accepted');
    };
    const typeNumber = async (s, v) => {
      const el = field(s);
      el.focus();
      change(el, '');
      await next();
      for (let i = 1; i <= v.length; i++) {
        change(el, v.slice(0, i));
        await next();
      }
      el.blur();
      await next();
    };
    const timeline = () => $('.cr-timeline');
    const back = async () => {
      await click('Back to projects');
      await wait(() => $('.cr-gallery'), 'projects');
    };
    await mark('Checking all starter presets and guided first project');
    const templates = all('.cr-presets button').length;
    assert(templates > 0, 'No templates');
    for (let i = 0; i < templates; i++) {
      await click(all('.cr-presets button')[i]);
      await wait(() => $('.cr-art canvas')?.width > 5, 'template render');
      assert(all('[data-layer]').length > 0, 'Empty preset');
      await saved();
      await back();
    }
    await click('Guided tour');
    await wait(() => $('.cr-tour'), 'lesson');
    await click('Add text', $('.cr-tour'));
    await click('Edit text');
    await fill('Text content', 'Monterey');
    for (const s of ['Add first key', 'Go to 2s', 'Move right', 'Play motion', 'Preview result'])
      await click(s);
    await click('Exit preview');
    assert(!$('.cr-tour'), 'Lesson stayed open after preview');
    await back();
    const lesson = (await project('My first animation')).project;
    assert(
      lesson.layers[0].keys.length === 2 && lesson.layers[0].text === 'Monterey',
      'Lesson did not save motion',
    );
    await mark('Checking layout at 980 x 640, resizable panels, zoom and pan');
    await click('New wallpaper');
    const title = 'Animation lab';
    await fill('Project title', title);
    await report('Resize to minimum', 'small');
    await wait(() => innerWidth <= 990, 'minimum Studio window');
    await sleep(400);
    for (const s of [
      '.cr-toolbar',
      '.cr-controls',
      '.cr-transport',
      '.cr-stage-toolbar',
      '.cr-add',
    ])
      fit(s);
    const left = field('Resize layers'),
      right = field('Resize inspector');
    const width = Number(left.getAttribute('aria-valuenow'));
    await key('ArrowRight', {}, left);
    await key('ArrowLeft', {}, right);
    assert(
      Number(left.getAttribute('aria-valuenow')) === width + 10,
      'Resize did not update width',
    );
    await click('Toggle layers');
    await click('Toggle inspector');
    assert(!$('.cr-left') && !$('.cr-right'), 'Panels not collapsed');
    await click('Toggle layers');
    await click('Toggle inspector');
    assert(rect($('.cr-left')).width === width + 10, 'Width not restored');
    await click('Show grid');
    assert($('.cr-grid'), 'Grid not shown');
    await click('Snap to guides');
    assert(
      button('Snap to guides').getAttribute('aria-pressed') === 'false',
      'Could not disable snapping',
    );
    await click('Snap to guides');
    await click('Show grid');
    const stage = $('.cr-stage');
    const art = () => rect($('.cr-art'));
    const before = art().width;
    stage.dispatchEvent(
      new WheelEvent('wheel', {
        bubbles: true,
        cancelable: true,
        deltaY: -100,
        clientX: art().left + 25,
        clientY: art().top + 20,
      }),
    );
    await wait(() => art().width > before, 'wheel zoom');
    const expectZoom = async (label, factor) => {
      const expected = factor * before;
      await wait(
        () =>
          field('Canvas zoom').textContent.trim() === label && Math.abs(art().width - expected) < 2,
        `${label} canvas width ${expected} (measured ${art().width} in stage ${stage.clientWidth} × ${stage.clientHeight})`,
      );
    };
    await choose('Canvas zoom', '200%');
    await expectZoom('200%', 2);
    await click('Fit and recenter');
    await expectZoom('Fit', 1);
    await report('Restore window', 'large');
    await wait(() => innerWidth > 1000, 'normal window');
    await sleep(350);
    await mark('Canvas, text, geometry and color controls');
    await choose('Canvas size', 'Portrait');
    await choose('Frame rate', '24 fps');
    await hex('#06112D');
    await fill('Width', 1920);
    await fill('Height', 1080);
    await click('Add text');
    await fill('Text content', 'High tide');
    await fill('Layer name', 'Heading');
    await choose('Font', 'Georgia');
    await choose('Alignment', 'Right');
    await fill('Size', 100);
    await click('Bold');
    await hex('#FECC88');
    await click('Canvas settings');
    await typeNumber('Width', '1920');
    await click(row('Heading'));
    assert(field('Size').value === '100', 'Same-width typing resized the text');
    await click('Canvas settings');
    await choose('Canvas size', 'Portrait');
    await choose('Canvas size', 'Landscape');
    await click(row('Heading'));
    assert(+field('Size').value === 100, 'Portrait round trip shrank the text');
    await click('Canvas settings');
    await fill('Width', 3840);
    await fill('Height', 2160);
    await saved();
    assert(
      (await project(title)).project.layers.find((l) => l.name === 'Heading').fontSize === 200,
      'Custom 4K font size on disk',
    );
    await choose('Canvas size', 'Landscape');
    await choose('Canvas size', '4K');
    await click(row('Heading'));
    assert(+field('Size').value === 200, '4K preset and manual dimensions disagree');
    await click('Canvas settings');
    await choose('Canvas size', 'Landscape');
    await click(row('Heading'));
    assert(+field('Size').value === 100, '4K round trip shrank the text');
    await fill('Size', 1300);
    await click('Canvas settings');
    await fill('Height', 1920);
    await fill('Width', 1080);
    await click(row('Heading'));
    assert(+field('Size').value === 1300, 'Intermediate canvas clipped the saved font size');
    await fill('Size', 100);
    await click('Canvas settings');
    await choose('Canvas size', 'Landscape');
    await click(row('Heading'));
    await mark('Preset, custom 4K and portrait text scaling passed');
    for (const [s, v] of Object.entries({
      X: 720,
      Y: 320,
      Width: 620,
      Height: 180,
      Rotation: 20,
      'Opacity value': 88,
    }))
      await fill(s, v);
    await click('Reset Opacity');
    assert(field('Opacity value').value === '100', 'Opacity reset');
    await choose('Blend mode', 'Screen');
    await click('Center horizontally');
    await click('Center vertically');
    assert(+field('X').value === 960 && +field('Y').value === 540, 'Align to canvas');
    const summary = $('.cr-section summary');
    await click(summary);
    assert(!summary.parentElement.open, 'Collapse appearance');
    await click(summary);
    await click('Add shape');
    await fill('Layer name', 'Moon');
    await fill('Corners value', 18);
    for (const style of ['Triangle', 'Mountain ridge', 'Ellipse']) await choose('Shape', style);
    const gradient = $('.cr-controls input[type=checkbox]');
    if (!gradient.checked) await click(gradient);
    await click(all('.property-color')[1]);
    const picker = $('.color-picker-hex input');
    await fill(picker, '#FF0000');
    const [hue, saturation, lightness] = all('.color-picker-channel input');
    await fill(hue, 120);
    assert(picker.value === '#00FF00', 'Hue 120 should be green');
    await fill(hue, 240);
    await fill(lightness, 49);
    assert(picker.value === '#0000FA', 'Lightness changed the blue hue');
    await fill(saturation, 0);
    assert(picker.value === '#7D7D7D', 'Zero saturation should be grey');
    await click($('.color-picker-actions [type=submit]'));
    assert(all('.property-color')[1].textContent.includes('#7D7D7D'), 'Color was not applied');
    await mark('Hue, lightness and saturation sliders preserve the requested color');
    await hex('#0055AA', 1);
    await fill('Angle value', 125);
    assert(+field('Angle').value === 125, 'Gradient angle');
    await click('Reset Angle');
    assert(+field('Angle').value === 90, 'Restore gradient default');
    await click('Fill canvas');
    assert(+field('Width').value === 1920, 'Fill canvas');
    await fill('Width', 250);
    await fill('Height', 250);
    await key('ArrowLeft', { shiftKey: true });
    assert(+field('X').value === 950, 'Keyboard nudge');
    await click('Add particles');
    for (const style of ['Rain', 'Snow', 'Sparks', 'Dust', 'Fog'])
      await choose('Particle style', style);
    await fill('Density value', 28);
    await click('Reset Density');
    assert(+field('Density').value === 20, 'Restore fog density');
    await fill('Speed value', 2.5);
    assert(+field('Speed').value === 2.5, 'Particle speed');
    await key('F2');
    await fill('Rename layer', 'Mist');
    await mark('Layer previews, search, inline rename, groups, solo, locks and context actions');
    await fill('Find layers', 'mis');
    assert(all('[data-layer]').length === 1 && row('Mist'), 'Layer filter');
    await fill('Find layers', 'i');
    assert(row('Heading') && row('Mist') && !row('Moon'), 'Expected two visible rows');
    await click(row('Heading'));
    await click(row('Mist'), document, { shiftKey: true });
    await key('Delete');
    await click('Clear layer search');
    await saved();
    const filtered = (await project(title)).project.layers;
    assert(
      filtered.length === 1 && filtered[0].name === 'Moon',
      'Filtered Delete removed a hidden layer',
    );
    await key('z', { ctrlKey: true });
    await wait(() => row('Heading') && row('Mist'), 'undo filtered delete');
    await mark('Filtered Shift selection, Delete, disk save and Undo kept the hidden layer');
    assert(all('.cr-mini').length === 3, 'Layer thumbnails');
    await click(row('Heading'));
    await click(row('Mist'), document, { shiftKey: true });
    assert(all('.cr-layer.selected').length === 3, 'Range select');
    for (const s of ['Align top', 'Distribute horizontally', 'Distribute vertically'])
      await click(s);
    await click('Group layers');
    const group = $('.cr-group');
    assert(group && all('.cr-layer.nested').length === 3, 'Group members');
    const groupMenu = await menu(group);
    await key('End', {}, document.activeElement);
    assert(name(document.activeElement) === 'Delete', 'Menu End');
    await key('ArrowDown', {}, document.activeElement);
    assert(name(document.activeElement) === 'Rename group', 'Menu key navigation');
    await click('Rename group', groupMenu);
    await fill('Rename group', 'Sky');
    await click('Collapse Sky');
    assert(!row('Moon'), 'Group collapse');
    await click('Expand Sky');
    await click('Hide group Sky');
    await click('Show group Sky');
    await click('Select group Sky');
    await key('g', { ctrlKey: true });
    assert(button('Select group Sky') && !button('Group layers'), 'Regroup erased name');
    await key('F2');
    const rename = field('Rename group');
    change(rename, 'Other');
    await key('Escape', {}, rename);
    assert(button('Select group Sky'), 'Escape did not cancel rename');
    await click('Solo layers');
    await click('Exit solo');
    await click('Lock selection');
    assert(button('Delete layer').disabled, 'Locked delete');
    await click('Unlock selection');
    await click('Ungroup layers');
    assert(!$('.cr-group'), 'Ungroup');
    await click('Add shape');
    await key('a', { ctrlKey: true });
    await key('g', { ctrlKey: true });
    await click(row('Moon'));
    await click(row('Mist'), document, { ctrlKey: true });
    await key('g', { ctrlKey: true });
    assert(all('.cr-group').length === 2, 'Regroup split a group across the layer list');
    await click('Collapse Group 1');
    assert(row('Moon') && row('Mist') && !row('Heading') && !row('Shape'), 'Wrong collapsed rows');
    await click('Select group Group 1');
    await key('Delete');
    assert(all('[data-layer]').length === 2 && row('Moon') && row('Mist'), 'Wrong grouped delete');
    for (let i = 0; i < 4; i++) await key('z', { ctrlKey: true });
    assert(!$('.cr-group') && all('[data-layer]').length === 3, 'Undo regroup');
    await click(row('Moon'));
    await click(row('Mist'), document, { ctrlKey: true });
    assert(all('.cr-layer.selected').length === 2, 'Additive selection');
    await key('g', { ctrlKey: true });
    assert($('.cr-group'), 'Group shortcut');
    await key('g', { ctrlKey: true, shiftKey: true });
    await click(row('Moon'));
    await click('Rename', await menu(row('Moon')));
    await fill('Rename layer', 'Sun');
    await click('Hide Sun');
    await click('Show Sun');
    await click('Lock Sun');
    await click('Unlock Sun');
    await click(row('Sun'));
    await click('Move up');
    await click('Move down');
    await key('d', { ctrlKey: true });
    assert(all('[data-layer]').length === 4, 'Duplicate');
    await key('Delete');
    assert(all('[data-layer]').length === 3, 'Delete shortcut');
    await key('z', { ctrlKey: true });
    await key('z', { ctrlKey: true, shiftKey: true });
    assert(all('[data-layer]').length === 3, 'Undo and redo shortcut');
    await click(row('Heading'));
    await mark('Layer effects, live spectrum availability, pulse and published settings');
    await click('Effects');
    for (const e of ['Bloom', 'Light', 'Water']) await click('Apply ' + e + ' sample');
    for (const e of ['Bloom', 'Lighting', 'Water', 'Depth', 'Strength']) {
      await fill(e + ' value', 45);
      assert(+field(e).value === 45, e + ' number and slider out of sync');
      await click('Reset ' + e);
      assert(+field(e).value === 0, e + ' did not reset');
    }
    await fill('Strength value', 75);
    await choose('Frequency', 'Midrange');
    await choose('Frequency', 'Treble');
    await click('Test with a pulse');
    await wait(() => button('Pause'), 'pulse animates');
    await click('Stop test pulse');
    await click('Monitor system audio');
    await wait(
      () => all('.cr-meter meter').length === 3 && !$('.cr-meter').innerText.includes('Connecting'),
      'loopback state',
      10000,
    );
    await mark('Native audio status: ' + $('.cr-meter small').textContent);
    await click('Layer');
    await click('Stop monitoring system audio');
    await click('Effects');
    assert(!$('.cr-meter') && button('Monitor system audio'), 'Toolbar did not stop loopback');
    await click('Monitor system audio');
    await click('Stop live audio');
    await wait(() => !$('.cr-meter'), 'stop monitoring');
    await click('Reset effects');
    await fill('Depth value', 90);
    await click('Controls');
    assert(all('.cr-controls [type=checkbox]').length === 4, 'Published controls');
    for (const el of all('.cr-controls [type=checkbox]')) if (!el.checked) await click(el);
    await click('Layer');
    await key('?', { shiftKey: true });
    await wait(() => $('.cr-dialog'), 'keyboard guide');
    await click('Close', $('.cr-dialog'));
    await animation(title);
    await playback(title);
    await imports(title);
    await desktop();

    async function drag(el, dx, dy = 0, mods = {}) {
      // Synthetic DOM pointer events have no OS capture target. Route moves
      // to the actual capturing element, keeping every app handler intact.
      const b = rect(el);
      let owner;
      const proto = Element.prototype;
      const original = proto.setPointerCapture,
        check = proto.hasPointerCapture;
      proto.setPointerCapture = function () {
        owner = this;
      };
      proto.hasPointerCapture = function () {
        return owner === this;
      };
      const event = (type, x, y) =>
        new PointerEvent(type, {
          bubbles: true,
          cancelable: true,
          pointerId: 37,
          pointerType: 'mouse',
          button: 0,
          buttons: type === 'pointerup' ? 0 : 1,
          clientX: b.left + b.width / 2 + x,
          clientY: b.top + b.height / 2 + y,
          ...mods,
        });
      try {
        el.dispatchEvent(event('pointerdown', 0, 0));
        await next();
        assert(owner, 'Drag did not obtain pointer capture on ' + el.outerHTML.slice(0, 150));
        owner.dispatchEvent(event('pointermove', dx, dy));
        await next();
        owner.dispatchEvent(event('pointerup', dx, dy));
        owner.dispatchEvent(event('lostpointercapture', dx, dy));
        await next();
      } finally {
        proto.setPointerCapture = original;
        proto.hasPointerCapture = check;
      }
    }
    async function animation(title) {
      await mark('Canvas handles, pan, snap and independent transform tracks');
      let box = art();
      document.body.dispatchEvent(
        new KeyboardEvent('keydown', { bubbles: true, code: 'Space', key: ' ' }),
      );
      await drag($('.cr-art canvas'), 26, 18);
      document.body.dispatchEvent(
        new KeyboardEvent('keyup', { bubbles: true, code: 'Space', key: ' ' }),
      );
      await next();
      assert(Math.abs(art().left - box.left - 26) < 2 && button('Play'), 'Space-drag did not pan');
      await click('Fit and recenter');
      const w = +field('Width').value,
        angle = +field('Rotation').value;
      await drag($('[data-handle=se]'), 25, 20);
      assert(+field('Width').value > w, 'Corner resize');
      await drag($('[data-handle=rotate]'), 43, 25, { shiftKey: true });
      assert(
        +field('Rotation').value !== angle && +field('Rotation').value % 15 === 0,
        'Rotation did not snap',
      );
      await click('Undo');
      await click('Undo');
      await key('Home', {}, field('Playhead'));
      await click('Expand timeline');
      assert(all('.cr-lane').length === 7, 'Expected 3 layer and 4 property tracks');
      fit('.cr-transport');
      const rulerWidth = () => $('.cr-ruler').getBoundingClientRect().width;
      const original = rulerWidth();
      assert(original > 0, 'Timeline ruler is missing');
      await click('Zoom timeline in');
      await wait(() => {
        const scroller = $('.cr-time-scroll');
        return scroller.scrollWidth > scroller.clientWidth && rulerWidth() > original * 1.8;
      }, 'timeline to expand and scroll at 2×');
      await click('Zoom timeline out');
      await wait(
        () => Math.abs(rulerWidth() - original) < 2,
        'timeline to return to its original width',
      );
      for (const t of ['Position', 'Size', 'Rotation', 'Opacity']) await click('Add ' + t + ' key');
      assert(all('.cr-marker').length === 5, 'Expected four individual and one master key');
      await fill('Time in seconds', 1.25);
      await fill('X', 1280);
      assert($('.cr-auto'), 'Auto-key state');
      await fill('Time in seconds', 2);
      await fill('Opacity value', 55);
      await fill('Time in seconds', 3);
      await fill('Rotation', 125);
      await fill('Time in seconds', 4);
      await fill('Width', 470);
      const marker = (time, track = '') =>
        label('Heading ' + (track ? track + ' ' : '') + 'Keyframe at ' + time.toFixed(2) + 's');
      assert(
        marker(1.25, 'Position') &&
          marker(2, 'Opacity') &&
          marker(3, 'Rotation') &&
          marker(4, 'Size'),
        'Missing property keys',
      );
      await click(marker(1.25, 'Position'));
      for (const curve of ['Hold', 'Ease in', 'Ease out', 'Smooth', 'Linear'])
        await choose('Keyframe easing', curve);
      await click(marker(2, 'Opacity'), document, { shiftKey: true });
      await click('Copy keys');
      await fill('Time in seconds', 5);
      await click('Paste keys');
      assert(marker(5, 'Position') && marker(5.75, 'Opacity'), 'Paste changed relative time');
      await click('Delete keys');
      assert(!marker(5, 'Position') && !marker(5.75, 'Opacity'), 'Selected keys not removed');
      await click('Undo');
      assert(marker(5, 'Position'), 'Undo delete');
      await click('Redo');
      assert(!marker(5, 'Position'), 'Redo delete');
      const mac = /Mac/.test(navigator.platform);
      const modifier = mac ? { metaKey: true } : { ctrlKey: true };
      await click(marker(1.25, 'Position'));
      await key('c', modifier, document.activeElement);
      const timeInput = field('Time in seconds');
      timeInput.focus();
      change(timeInput, 6.5);
      await next();
      await key('Enter', {}, timeInput);
      await key('v', modifier, document.activeElement);
      assert(marker(6.5, 'Position'), 'Paste lost timeline focus after Enter');
      await key(mac ? 'Backspace' : 'Delete', {}, document.activeElement);
      assert(
        !marker(6.5, 'Position') && marker(1.25, 'Position'),
        'Keyboard deleted the wrong target',
      );
      await saved();
      const track = (await project(title)).project.layers.find((l) => l.name === 'Heading');
      assert(
        track?.keys.length === 5 && !track.keys.some((k) => k.time === 6500),
        'Autosave lost the keyed layer',
      );
      await mark('Precise entry, keyboard paste and key deletion preserved the saved layer');
      await click(marker(3, 'Rotation'));
      await drag(marker(3, 'Rotation'), rect($('.cr-ruler')).width / 10);
      assert(
        !marker(3, 'Rotation') && +field('Time in seconds').value > 3.9,
        'Key drag did not retime',
      );
      await click('Undo');
      assert(marker(3, 'Rotation'), 'Undo key drag');
      await click('Collapse timeline');
      await click('Previous keyframe');
      await click('Next keyframe');
      await key('End', {}, field('Playhead'));
      await key('k');
      assert($('.cr-marker[data-frame="10000"]'), 'K shortcut');
      await key('k');
      assert(!$('.cr-marker[data-frame="10000"]'), 'K removal');
      await click('Play');
      await sleep(350);
      await click('Add keyframe');
      const at = Number(field('Playhead').getAttribute('aria-valuenow'));
      assert(
        at % 10 === 0 && $('.cr-marker[data-frame="' + at + '"]'),
        'Key and playhead disagree while playing',
      );
      await click('Remove keyframe');
      await click('Canvas settings');
      await typeNumber('Duration', '60');
      await saved();
      const p = (await project(title)).project;
      assert(
        p.duration === 60000 && p.width === 1920 && p.height === 1080 && p.fps === 24,
        'Canvas settings did not persist',
      );
      const heading = p.layers.find((l) => l.name === 'Heading');
      assert(
        heading.keys.length === 5 &&
          heading.keys[1].time === 7500 &&
          heading.keys[1].curves?.position === 'linear',
        'Retiming or curve loss',
      );
      assert(
        heading.controls.length === 4 &&
          heading.font === 'Georgia' &&
          heading.align === 'right' &&
          heading.depth === 90,
        'Settings lost',
      );
      await fill('Duration', 10);
      await fill('Width', 1080);
      await saved();
      await mark('All track channels, multi-key clipboard, easing, drag and retiming passed');
    }
    async function playback(title) {
      await click('Preview');
      await wait(() => $('.previewing') && art().width > 10, 'preview');
      await sleep(250);
      const aspect = $('.cr-toolbar small')?.textContent.match(/(\d+)\s*×\s*(\d+)/);
      assert(
        aspect && Math.abs(art().width / art().height - +aspect[1] / +aspect[2]) < 0.02,
        'Preview aspect differs from target display',
      );
      await click('Pause');
      await click('Play');
      await click('Fullscreen');
      await wait(() => $('.cr-full'), 'native fullscreen');
      await sleep(1400);
      assert(
        await ipc('plugin:window|is_fullscreen', { label: 'main' }),
        'Native window did not enter fullscreen',
      );
      await key('Escape');
      await wait(() => !$('.cr-full'), 'fullscreen exit');
      await sleep(1200);
      assert(
        !(await ipc('plugin:window|is_fullscreen', { label: 'main' })),
        'Fullscreen not restored',
      );
      await click('Exit preview');
      await click('Add image');
      await wait(() => button('Hide Blue field'), 'image');
      await choose('Media fit', 'Contain');
      await choose('Media fit', 'Stretch');
      await choose('Media fit', 'Cover');
      await click('Replace image…');
      await wait(() => color()?.[0] > 185, 'image replace');
      await click('Add video');
      await wait(() => button('Hide Motion'), 'video import');
      await wait(() => $('.cr-layer.selected img'), 'decoded video poster', 14000);
      assert(!$('.cr-problem'), 'Video decode failed');
      await saved();
      await click('Play');
      const initial = color();
      await wait(
        () => color().some((v, i) => Math.abs(v - initial[i]) > 80),
        'video frame change',
        9000,
      );
      await click('Pause');
      const savedVideo = async () =>
        (await project(title)).project.layers.find((l) => l.kind === 'video')?.asset;
      const originalVideo = await savedVideo();
      assert(originalVideo, 'No saved video');
      await fixtureStep('creator-bad-video');
      await click('Replace video…');
      await wait(
        () => document.body.textContent.includes('Cannot decode this video'),
        'rejected unreadable clip',
        18000,
      );
      await saved();
      assert(
        (await savedVideo()) === originalVideo && !$('.cr-problem'),
        'Bad video replaced the working layer',
      );
      await fixtureStep('creator-video-kept');
      await click('Replace video…');
      await wait(
        async () => {
          const asset = await savedVideo();
          return asset && asset !== originalVideo;
        },
        'valid replacement saved',
        18000,
      );
      await saved();
      await mark(
        'An unreadable replacement kept the original clip on disk and a good replacement saved',
      );
      await click('Delete layer');
      await emit('tauri://drag-drop', { paths: [files.large], position: { x: 20, y: 20 } });
      await wait(() => button('Hide Large'), 'large dropped PNG', 16000);
      await saved();
      await wait(
        () => $('.cr-layer.selected img')?.naturalWidth === 2560,
        'large image dimensions',
      );
      await mark(
        'Target crop, fullscreen, media picker, video playback and large native drop passed',
      );
      await back();
      await click(title);
      await wait(() => row('Large'), 'reopen project');
      await click(row('Large'));
      await click('Delete layer');
      await saved();
      await back();
      button('Duplicate ' + title).click();
      button('Library').click();
      await wait(() => label('Search library'), 'leave during duplicate');
      // Reopening the source waits for any copy holding its native project lock.
      await project(title);
      await fixtureStep('creator-copy-cleaned');
      await click('Creator');
      await wait(() => button('Duplicate ' + title), 'return after abandoned duplicate');
      button('Duplicate ' + title).click();
      await sleep(0);
      assert(button('Current wallpaper')?.disabled || $('.cr-editor'), 'Competing open allowed');
      await wait(() => label('Project title'), 'duplicate project');
      await fill('Project title', 'Frame benchmark');
      await saved();
      await back();
      const bench = await project('Frame benchmark');
      const shape = bench.project.layers.find((l) => l.kind === 'shape');
      const text = bench.project.layers.find((l) => l.kind === 'text');
      while (bench.project.layers.length < 60) {
        const i = bench.project.layers.length;
        bench.project.layers.push({
          ...shape,
          id: 'shape' + i,
          name: 'Shape ' + i,
          keys: [...text.keys, { ...text.keys[0], time: bench.project.duration }].map((k) => ({
            ...k,
            x: (k.x + 37 * i) % 1000,
            y: (k.y + 83 * i) % 1000,
            width: 70,
            height: 55,
          })),
        });
      }
      await ipc('creator_save', {
        wallpaperId: bench.wallpaperId,
        project: bench.project,
        preview: null,
      });
      await click('Frame benchmark');
      await wait(() => all('[data-layer]').length === 60, 'complex scene');
      await click('Expand timeline');
      assert(all('.cr-lane').length === 60, 'Expanded scene timeline');
      await click('Collapse timeline');
      await click('Preview');
      // A responsive webview alone does not prove that the wallpaper is changing.
      // Compare a small downsample once per second without reading back a full frame.
      const miniature = document.createElement('canvas');
      miniature.width = 32;
      miniature.height = 18;
      const ctx = miniature.getContext('2d', { willReadFrequently: true });
      const start = performance.now();
      let lastSample = start - 1000,
        image,
        changes = 0;
      let frames = 0,
        last = start,
        worst = 0;
      while (performance.now() - start < 12500) {
        await new Promise((resolve) => requestAnimationFrame(resolve));
        const now = performance.now();
        frames++;
        worst = Math.max(worst, now - last);
        last = now;
        if (now - lastSample >= 1000) {
          ctx.drawImage($('.cr-art canvas'), 0, 0, 32, 18);
          const data = ctx.getImageData(0, 0, 32, 18).data;
          if (image && data.some((d, i) => Math.abs(d - image[i]) > 3)) changes++;
          image = data;
          lastSample = now;
        }
      }
      await mark(
        '60-layer playback, 12.5 seconds: ' +
          frames +
          ' animation callbacks, ' +
          changes +
          ' visibly changed samples. Longest interval ' +
          Math.round(worst) +
          'ms',
      );
      assert(frames > 60 && changes >= 4 && worst < 3000 && !$('.cr-problem'), 'Preview stalled');
      await click('Exit preview');
      await back();
      while (bench.project.layers.length < 100) {
        const i = bench.project.layers.length;
        bench.project.layers.push({
          ...shape,
          id: 'extra' + i,
          name: 'Extra ' + i,
          keys: [],
          controls: [],
        });
      }
      await ipc('creator_save', {
        wallpaperId: bench.wallpaperId,
        project: bench.project,
        preview: null,
      });
      await click('Frame benchmark');
      await wait(() => all('[data-layer]').length === 100, '100 layers');
      await click(row('Extra 99'));
      await key('Delete');
      assert(all('[data-layer]').length === 99, 'Delete at layer limit');
      button('Add image').click();
      await Promise.resolve();
      if ($('.cr-workarea[inert]')) assert(button('Undo').disabled, 'Undo enabled during import');
      await wait(
        () => all('[data-layer]').length === 100 && !$('.cr-workarea[inert]'),
        'import at layer limit',
      );
      await saved();
      assert((await project('Frame benchmark')).project.layers.length === 100, 'Layer limit save');
      await back();
    }
    async function desktop() {
      await mark('Checking paused apply, resume and live edits on the native desktop');
      await ipc('settings_update', {
        settings: {
          pauseOnFullscreen: false,
          pauseOnMaximized: false,
          batteryPolicy: 'continue',
          fpsCap: 30,
        },
      });
      await click('New wallpaper');
      await fill('Project title', 'Live sample');
      await click('Add shape');
      await click('Fill canvas');
      await hex('#242FC1');
      await saved();
      const { wallpaperId } = await project('Live sample');
      await fixtureStep('stale-player');
      await ipc('playback_set_paused', { monitorId: null, paused: true });
      await click('Set wallpaper');
      await wait(() => button('Applied · paused'), 'paused display status', 16000);
      await ipc('playback_set_paused', { monitorId: null, paused: false });
      await wait(() => button('Live on desktop'), 'active display status');
      const confirm = async (rgb, mode = 'pixel') => {
        window.__verifiedPixel = undefined;
        await report(rgb, mode);
        await wait(() => window.__verifiedPixel === rgb, 'wallpaper colors ' + rgb, 15000);
      };
      await confirm('242fc1');
      await fixtureStep('creator-fps-30');
      await ipc('settings_update', { settings: { fpsCap: 60 } });
      await fixtureStep('creator-fps-60');
      await fixtureStep('creator-audio-off');
      await click('Expand timeline');
      await click('Add Position key');
      await fill('Opacity value', 0);
      await saved();
      await confirm('101521');
      await fill('Opacity value', 100);
      await saved();
      await confirm('242fc1');
      await click('Remove Position key');
      await click('Collapse timeline');
      await mark('A project with a legacy player rendered independent opacity on the desktop');
      await hex('#12B745');
      await saved();
      await confirm('12b745');
      const speed = (playbackSpeed) =>
        ipc('monitor_update_adjustments', { wallpaperId, adjustments: { playbackSpeed } });
      await fixtureStep('creator-rate-watch');
      await speed(2);
      await fixtureStep('creator-rate-set');
      await click('Add video');
      await wait(() => button('Hide Motion') && !$('.cr-workarea[inert]'), 'live video import');
      await saved();
      await fixtureStep('creator-rate-playing');
      await ipc('playback_set_paused', { monitorId: null, paused: true });
      await fixtureStep('creator-rate-paused');
      await speed(1.5);
      await fixtureStep('creator-rate-changed');
      await ipc('playback_set_paused', { monitorId: null, paused: false });
      await fixtureStep('creator-rate-resumed');
      await speed(1);
      await back();
      await click('Duplicate Live sample');
      const poster = await wait(
        () => row('Motion')?.querySelector('img'),
        'video poster in the untouched copy',
        15000,
      );
      await saved();
      const frame = color().slice(0, 3);
      // The clip begins with five red frames over a green shape. A blank
      // drawImage can still produce a valid but empty JPEG in WebKit.
      await poster.decode();
      const posterContext = document.createElement('canvas').getContext('2d');
      posterContext.drawImage(poster, 0, 0, 1, 1);
      const pixel = posterContext.getImageData(0, 0, 1, 1).data;
      const red = ([r, g, b]) => r > 180 && g < 60 && b < 60;
      assert(
        red(frame) && red(pixel),
        'Expected a red frame. Canvas ' + frame + ', poster ' + pixel,
      );
      await fixtureStep('creator-copy-pixel-' + frame.join(','));
      await mark('The first saved thumbnail of a video copy matches the decoded frame');
      await back();
      await click('Live sample');
      await click(await wait(() => row('Motion'), 'reopen original video layer'));
      await click('Delete layer');
      await saved();
      await confirm('12b745');
      await click(row('Shape'));
      await fill('Width', 500);
      await fill('Height', 500);
      await click('Effects');
      await fill('Strength value', 100);
      await saved();
      await fixtureStep('creator-audio-on');
      await confirm('101521', 'silence');
      await confirm('12b745', 'bass');
      await confirm('101521', 'silence');
      await mark('Desktop responds to analyzed bass and returns to rest in silence');
      await mark('Testing a published color in the Library, the project and its preview');
      await click('Controls');
      const publishColor = all('.cr-controls label').find((l) => l.textContent.trim() === 'Color');
      assert(publishColor, 'Color control unavailable');
      await click($('input', publishColor));
      await saved();
      await back();
      await click('Library');
      await wait(() => label('Search library'), 'Library search');
      await fill('Search library', 'Live sample');
      await click('Details for Live sample');
      const picker = await wait(() => $('.inspector-settings .property-color'), 'published picker');
      await hex('#C9452B', all('.property-color').indexOf(picker));
      await confirm('c9452b');
      await click('Open in Creator');
      const matches = (r, g, b) => {
        const rgb = color();
        return rgb && rgb[0] === r && rgb[1] === g && rgb[2] === b;
      };
      await wait(() => matches(18, 183, 69), 'unaltered project color');
      await click('Preview');
      await wait(() => matches(201, 69, 43), 'saved color override in Preview');
      await click('Exit preview');
      await wait(() => matches(18, 183, 69), 'original color after Preview');
      const monitors = await ipc('monitors_list');
      const monitor = monitors.find((m) => m.activeWallpaperId === wallpaperId);
      assert(monitor, 'No monitor owns applied project');
      await ipc('monitor_apply_wallpaper', {
        monitorId: monitor.monitorId,
        source: { kind: 'none' },
      });
      assert(
        !(await ipc('monitors_list')).some((m) => m.activeWallpaperId === wallpaperId),
        'Live wallpaper did not detach',
      );
      await back();
      await mark('Paused apply, resume, live color changes and detaching passed');
      const sample = await project('Live sample');
      const subject = sample.project.layers[0];
      const { x, y, width, height, opacity, rotation } = subject;
      subject.keys = Array.from({ length: 200 }, (_, i) => ({
        time: i * 10,
        x: x + i,
        y,
        width,
        height,
        opacity,
        rotation,
        ease: 'smooth',
        tracks: ['position'],
      }));
      await ipc('creator_save', { wallpaperId, project: sample.project, preview: null });
      await click('Live sample');
      await wait(() => row(subject.name), 'open project with 200 keys');
      await click(row(subject.name));
      await fill('Time in seconds', 4);
      assert(field('X').matches(':disabled') && button('Add keyframe').disabled, 'New-key guard');
      await fill('Opacity value', 65);
      await fill('Time in seconds', 1);
      await fill('X', 460);
      await saved();
      const checked = (await project('Live sample')).project.layers[0];
      assert(
        checked.keys.length === 200 && checked.keys[100].x === 460 && checked.opacity === 65,
        'Full layer did not preserve edits',
      );
      await back();
      await mark('200-key limit, static opacity edit and in-place position edit passed');
    }
    async function imports() {
      await click('Import');
      await click('Open folder');
      await click('Open a copy');
      await wait(() => row('Greeting'), 'converted scene');
      await click(row('Greeting'));
      assert(field('Text content').value === 'Twilight', 'Scene text conversion');
      await fill('Text content', 'Dawn');
      await fill('Project title', 'Converted twilight');
      await saved();
      const converted = await project('Converted twilight');
      assert(
        converted.project.layers.some((l) => l.name === 'Unlit solid' && l.color === '#000000'),
        'Converted brightness',
      );
      await back();
      await click('Import');
      await fill('Search your Library', 'CI Twilight');
      const entry = await wait(
        () => all('.cr-source').find((e) => e.textContent.includes('CI Twilight')),
        'scene in Library',
      );
      await click(entry);
      await click('Open a copy');
      await wait(() => row('Greeting'), 'reimport');
      await click(row('Greeting'));
      assert(field('Text content').value === 'Twilight', 'Import mutated original');
      await back();
      await mark('Independent scene import from a folder and the Library passed');
    }
  }
}
