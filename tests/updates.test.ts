// tests/updates.test.ts — signed auto-updater service with a mocked plugin-updater.
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';

const checkMock = vi.fn();
const invokeMock = vi.fn();
const getVersionMock = vi.fn(async () => '1.0.0');

vi.mock('@tauri-apps/plugin-updater', () => ({ check: (...a: unknown[]) => checkMock(...a) }));
const messageMock = vi.fn(async (_text: string, _options?: unknown) => {});
vi.mock('@tauri-apps/plugin-dialog', () => ({ message: (text: string, options?: unknown) => messageMock(text, options) }));
vi.mock('@tauri-apps/api/core', () => ({ invoke: (...a: unknown[]) => invokeMock(...a) }));
vi.mock('@tauri-apps/api/app', () => ({ getVersion: () => getVersionMock() }));

type UpdatesModule = typeof import('../src/services/updates');

async function freshModule(): Promise<UpdatesModule> {
  vi.resetModules();
  return import('../src/services/updates');
}

function fakeUpdate(events: Array<{ event: string; data: Record<string, number> }> = []) {
  return {
    version: '1.1.0',
    currentVersion: '1.0.0',
    date: '2025-01-02T00:00:00Z',
    body: 'Faster Liquid Glass transitions',
    download: vi.fn(async (cb: (e: unknown) => void) => {
      for (const e of events) cb(e);
    }),
    install: vi.fn(async () => {}),
    close: vi.fn(async () => {}),
  };
}

beforeEach(() => {
  // mockReset (not mockClear) for ALL FOUR module mocks: a per-test
  // mockResolvedValue/mockRejectedValue sentinel must not leak into the
  // next test. mockClear only drops call history and keeps the last
  // implementation — getVersion/message previously leaked implementations
  // across tests (the version sentinel below needed a manual restore).
  checkMock.mockReset();
  getVersionMock.mockReset();
  getVersionMock.mockResolvedValue('1.0.0');
  messageMock.mockReset();
  messageMock.mockResolvedValue(undefined);
  invokeMock.mockReset();
  invokeMock.mockResolvedValue(undefined);
});
afterEach(() => {
  vi.useRealTimers();
});

describe('services/updates', () => {
  it('appVersion() proxies getVersion()', async () => {
    // Distinct sentinel: a hardcoded '1.0.0' (the mock's default and the
    // package version) would pass a resolves-to-'1.0.0' assertion alone.
    getVersionMock.mockResolvedValue('9.8.7-sentinel-version');
    try {
      const m = await freshModule();
      await expect(m.appVersion()).resolves.toBe('9.8.7-sentinel-version');
      // The proxy must actually CALL the plugin's getVersion.
      expect(getVersionMock).toHaveBeenCalledTimes(1);
    } finally {
      // Restore the default even when an assertion above fails (the
      // beforeEach mockReset is the backstop for the next test).
      getVersionMock.mockResolvedValue('1.0.0');
    }
  });

  it('returns null and notifies listeners when no update is available', async () => {
    const m = await freshModule();
    checkMock.mockResolvedValue(null);
    const seen: unknown[] = [];
    m.onUpdateChange((u) => seen.push(u));
    await expect(m.checkForUpdate()).resolves.toBeNull();
    expect(checkMock).toHaveBeenCalledWith({ timeout: 20000 });
    expect(seen).toEqual([null]);
    expect(m.availableUpdate()).toBeNull();
  });

  it('a throwing listener neither breaks checkForUpdate nor blocks later listeners', async () => {
    const m = await freshModule();
    checkMock.mockResolvedValue(fakeUpdate());
    const seen: unknown[] = [];
    m.onUpdateChange(() => { throw new Error('listener boom'); });
    m.onUpdateChange((u) => seen.push(u));
    // notify() catches per-listener: the check still resolves with the
    // summary, and the listener registered AFTER the thrower still runs.
    await expect(m.checkForUpdate()).resolves.toMatchObject({ version: '1.1.0' });
    expect(seen).toEqual([expect.objectContaining({ version: '1.1.0' })]);
    expect(m.availableUpdate()).toMatchObject({ version: '1.1.0' });
  });

  it('summarizes an available update and lets listeners unsubscribe', async () => {
    const m = await freshModule();
    const update = fakeUpdate();
    checkMock.mockResolvedValue(update);
    const listener = vi.fn();
    const off = m.onUpdateChange(listener);
    const info = await m.checkForUpdate();
    expect(info).toEqual({
      version: '1.1.0',
      currentVersion: '1.0.0',
      date: '2025-01-02T00:00:00Z',
      notes: 'Faster Liquid Glass transitions',
    });
    expect(listener).toHaveBeenCalledWith(info);
    off();
    await m.checkForUpdate();
    expect(listener).toHaveBeenCalledTimes(1);
    // Same-object recheck (check resolves the identical Update): replacing
    // nothing must not close it — previous === pending is not a replacement.
    expect(update.close).not.toHaveBeenCalled();
  });

  it('retries once after a transient failure', async () => {
    vi.useFakeTimers();
    const m = await freshModule();
    checkMock.mockRejectedValueOnce(new Error('network')).mockResolvedValueOnce(fakeUpdate());
    const p = m.checkForUpdate();
    // Backoff timing pinned at the boundary: 1499ms in, the retry timer
    // (1500ms) has NOT fired — exactly one attempt so far; at +1ms it has.
    await vi.advanceTimersByTimeAsync(1499);
    expect(checkMock).toHaveBeenCalledTimes(1);
    await vi.advanceTimersByTimeAsync(1);
    await expect(p).resolves.toMatchObject({ version: '1.1.0' });
    expect(checkMock).toHaveBeenCalledTimes(2);
    // BOTH the first attempt and the retry carry the explicit 20s check
    // timeout — a retry that dropped it (bare check()) would pass the
    // times/result assertions above while silently losing the bound.
    expect(checkMock.mock.calls).toEqual([[{ timeout: 20000 }], [{ timeout: 20000 }]]);
    expect(invokeMock).not.toHaveBeenCalled();
  });

  it('explains that a missing feed requires a release', async () => {
    vi.useFakeTimers();
    const m = await freshModule();
    checkMock.mockRejectedValue(new Error('boom'));
    invokeMock.mockResolvedValue('feed_not_found');
    const p = m.checkForUpdate();
    const assertion = expect(p).rejects.toThrow('No update feed is available yet. In-app updates start when a release is published.');
    await vi.advanceTimersByTimeAsync(1500);
    await assertion;
    expect(invokeMock).toHaveBeenCalledWith('update_feed_status');
  });

  it.each([
    ['GitHub answered HTTP 500 Internal Server Error', 'GitHub answered HTTP 500 Internal Server Error. Try again in a few minutes.'],
    ['no update feed is configured', 'no update feed is configured. Try again in a few minutes.'],
  ])('explains a %s feed diagnosis instead of the raw check error', async (status, message) => {
    vi.useFakeTimers();
    const m = await freshModule();
    checkMock.mockRejectedValue(new Error('boom'));
    invokeMock.mockResolvedValue(status);
    const p = m.checkForUpdate();
    const assertion = expect(p).rejects.toThrow(message);
    await vi.advanceTimersByTimeAsync(1500);
    await assertion;
    expect(invokeMock).toHaveBeenCalledWith('update_feed_status');
  });

  it('rethrows the original error when the feed is healthy', async () => {
    vi.useFakeTimers();
    const m = await freshModule();
    // Distinct instances per attempt: the thrown error must be the RETRY's
    // ('signature mismatch'), not the first attempt's — a diagnosis that
    // rethrew `first` instead of the retry error `e` would fail here.
    checkMock
      .mockRejectedValueOnce(new Error('first attempt transient failure'))
      .mockRejectedValueOnce(new Error('signature mismatch'));
    invokeMock.mockResolvedValue('ok');
    const p = m.checkForUpdate();
    const assertion = expect(p).rejects.toThrow('signature mismatch');
    await vi.advanceTimersByTimeAsync(1500);
    await assertion;
    expect(checkMock).toHaveBeenCalledTimes(2);
  });

  it('falls back to the original (retry) error text when the feed-status diagnosis itself rejects', async () => {
    vi.useFakeTimers();
    const m = await freshModule();
    checkMock
      .mockRejectedValueOnce(new Error('first attempt boom'))
      .mockRejectedValueOnce(new Error('retry boom: signature mismatch'));
    invokeMock.mockRejectedValue(new Error('feed status endpoint down'));
    const p = m.checkForUpdate();
    // The diagnosis failing must not mask the check error: with no usable
    // status the caller gets the retry's original error text, exactly.
    const assertion = expect(p).rejects.toThrow('retry boom: signature mismatch');
    await vi.advanceTimersByTimeAsync(1500);
    await assertion;
    expect(invokeMock).toHaveBeenCalledWith('update_feed_status');
    expect(checkMock).toHaveBeenCalledTimes(2);
  });

  it('installUpdate() refuses when nothing is pending', async () => {
    const m = await freshModule();
    await expect(m.installUpdate(() => {})).rejects.toThrow('No update available');
  });

  it('downloads first, then shuts the runtime down, installs and relaunches', async () => {
    const m = await freshModule();
    const update = fakeUpdate([
      { event: 'Started', data: { contentLength: 300 } },
      { event: 'Progress', data: { chunkLength: 100 } },
      { event: 'Progress', data: { chunkLength: 200 } },
      { event: 'Finished', data: {} },
    ]);
    checkMock.mockResolvedValue(update);
    await m.checkForUpdate();

    const order: string[] = [];
    // Hold runtime_shutdown_for_update pending: the install must wait for
    // the shutdown to settle before it starts (an unawaited shutdown call
    // would let the installer replace the executable under running hosts).
    let releaseShutdown!: () => void;
    const shutdownGate = new Promise<void>((resolve) => { releaseShutdown = resolve; });
    invokeMock.mockImplementation(async (cmd: string) => {
      order.push(cmd);
      if (cmd === 'runtime_shutdown_for_update') await shutdownGate;
    });
    update.download.mockImplementationOnce(async (cb: (e: unknown) => void) => {
      order.push('download');
      cb({ event: 'Started', data: { contentLength: 300 } });
      cb({ event: 'Progress', data: { chunkLength: 100 } });
      cb({ event: 'Progress', data: { chunkLength: 200 } });
    });
    // The install stays pending until released: the restart must not fire
    // before the install promise resolves (a dropped await would restart
    // the app while the installer is still running).
    let releaseInstall!: () => void;
    const installGate = new Promise<void>((resolve) => { releaseInstall = resolve; });
    update.install.mockImplementationOnce(async () => { order.push('install-start'); await installGate; order.push('install-done'); });

    const progress: Array<[number, number | null]> = [];
    const installing = m.installUpdate((d, t) => progress.push([d, t]));
    await vi.waitFor(() => expect(order).toContain('runtime_shutdown_for_update'));
    expect(order).not.toContain('install-start');
    releaseShutdown();
    await vi.waitFor(() => expect(order).toContain('install-start'));
    expect(order).not.toContain('restart_app_after_update');
    releaseInstall();
    await installing;
    expect(order).toEqual(['download', 'runtime_shutdown_for_update', 'install-start', 'install-done', 'restart_app_after_update']);
    // The download carries an explicit minutes-scale timeout as its SECOND
    // argument (30 * 60 * 1000): without it the plugin would reuse the 20s
    // check timeout as the total download timeout and abort real downloads.
    // The fake records its args, so dropping the option fails here.
    expect(update.download).toHaveBeenCalledWith(expect.any(Function), { timeout: 1800000 });
    expect(progress).toEqual([
      [0, 300],
      [100, 300],
      [300, 300],
    ]);
  });

  it('a THROWING onProgress callback is isolated: every event is attempted, the download/install/restart complete', async () => {
    const m = await freshModule();
    const update = fakeUpdate([
      { event: 'Started', data: { contentLength: 300 } },
      { event: 'Progress', data: { chunkLength: 100 } },
      { event: 'Progress', data: { chunkLength: 200 } },
      { event: 'Finished', data: {} },
    ]);
    checkMock.mockResolvedValue(update);
    await m.checkForUpdate();
    let attempts = 0;
    // updates.ts wraps onProgress in try/catch (like notify): the throw must
    // not escape into the plugin channel — if it did, the fake's event loop
    // would abort at the first event and the install would never complete.
    await expect(m.installUpdate(() => { attempts += 1; throw new Error('progress renderer boom'); })).resolves.toBeUndefined();
    expect(attempts).toBe(4);
    expect(update.download).toHaveBeenCalledTimes(1);
    expect(update.install).toHaveBeenCalledTimes(1);
    expect(invokeMock).toHaveBeenCalledWith('restart_app_after_update');
  });

  it('a progress callback that SYNCHRONOUSLY re-enters installUpdate shares the single flight (one download)', async () => {
    const m = await freshModule();
    const update = fakeUpdate();
    checkMock.mockResolvedValue(update);
    await m.checkForUpdate();
    update.download.mockImplementationOnce(async (cb: (e: unknown) => void) => {
      cb({ event: 'Started', data: { contentLength: 100 } });
      cb({ event: 'Progress', data: { chunkLength: 100 } });
    });
    let outer: Promise<void> | null = null;
    let reentrant: Promise<void> | null = null;
    let progressCalls = 0;
    let reentrantProgressCalls = 0;
    outer = m.installUpdate(() => {
      progressCalls += 1;
      if (progressCalls === 1) {
        // Genuine synchronous re-entry from inside the download channel,
        // before `installing` would land if it were assigned only after
        // installSnapshot returned (updates.ts:106-112 reserves the slot
        // synchronously at entry precisely for this).
        reentrant = m.installUpdate(() => { reentrantProgressCalls += 1; });
      }
    });
    await outer;
    expect(reentrant).not.toBeNull();
    expect(reentrant).toBe(outer);
    await expect(reentrant!).resolves.toBeUndefined();
    expect(update.download).toHaveBeenCalledTimes(1);
    expect(update.install).toHaveBeenCalledTimes(1);
    expect(invokeMock.mock.calls.filter(([cmd]) => cmd === 'restart_app_after_update')).toHaveLength(1);
    // The re-entrant caller's callback is never used: the first install owns progress.
    expect(reentrantProgressCalls).toBe(0);
    expect(progressCalls).toBeGreaterThanOrEqual(1);
  });

  it('missing date/body on the Update summarize to null (not undefined)', async () => {
    const m = await freshModule();
    const update = { ...fakeUpdate(), date: undefined, body: undefined };
    checkMock.mockResolvedValue(update);
    const info = await m.checkForUpdate();
    expect(info).toEqual({ version: '1.1.0', currentVersion: '1.0.0', date: null, notes: null });
    expect(m.availableUpdate()).toEqual(info);
  });

  it('a Started event without contentLength reports total null through Progress', async () => {
    const m = await freshModule();
    const update = fakeUpdate([
      { event: 'Started', data: {} },
      { event: 'Progress', data: { chunkLength: 50 } },
    ]);
    checkMock.mockResolvedValue(update);
    await m.checkForUpdate();
    const progress: Array<[number, number | null]> = [];
    await m.installUpdate((d, t) => progress.push([d, t]));
    expect(progress).toEqual([
      [0, null],
      [50, null],
    ]);
  });

  it('relaunches (wallpapers come back) and reports the error when install fails', async () => {
    const m = await freshModule();
    const update = fakeUpdate();
    checkMock.mockResolvedValue(update);
    await m.checkForUpdate();
    const order: string[] = [];
    // Hold the dialog pending: the restart must wait for message() to settle
    // (an unawaited message() would relaunch — exiting this process — before
    // the user ever saw why, and a dropped await would hide that entirely).
    let releaseMessage!: () => void;
    const messageGate = new Promise<void>((resolve) => { releaseMessage = resolve; });
    messageMock.mockImplementationOnce(async () => { order.push('message'); await messageGate; });
    invokeMock.mockImplementation(async (cmd: string) => { order.push(cmd); });
    update.install.mockRejectedValueOnce(new Error('admin prompt cancelled'));
    const installing = m.installUpdate(() => {});
    const assertion = expect(installing).rejects.toThrow('admin prompt cancelled');
    await vi.waitFor(() => expect(order).toContain('message'));
    expect(order).not.toContain('restart_app_after_update');
    expect(invokeMock).not.toHaveBeenCalledWith('restart_app_after_update');
    releaseMessage();
    await assertion;
    // Failure dialog pinned EXACTLY: title/kind, the full message (install
    // error text via Error.message — never a "Error:"-prefixed String(err) —
    // plus the restart sentence), nothing more.
    expect(messageMock).toHaveBeenCalledTimes(1);
    expect(messageMock).toHaveBeenCalledWith(
      'The update could not be installed: admin prompt cancelled\n\nTruongPaper will restart so your wallpapers come back.',
      { title: 'Update failed', kind: 'error' },
    );
    expect(messageMock.mock.calls[0][0]).not.toContain('Error:');
    expect(invokeMock).toHaveBeenCalledWith('restart_app_after_update');
    // Relaunching exits this process, so the dialog must be shown first.
    expect(order.indexOf('message')).toBeGreaterThanOrEqual(0);
    expect(order.indexOf('message')).toBeLessThan(order.indexOf('restart_app_after_update'));
  });

  it('still relaunches when the failure dialog message() itself rejects', async () => {
    const m = await freshModule();
    const update = fakeUpdate();
    checkMock.mockResolvedValue(update);
    await m.checkForUpdate();
    // The dialog fails (e.g. the dialog plugin is unavailable): the relaunch
    // in the catch branch must still happen — a rejected message() that
    // skipped the awaited restart invoke would strand the desktop without
    // wallpapers — and the ORIGINAL install error is what propagates.
    messageMock.mockRejectedValueOnce(new Error('dialog down'));
    update.install.mockRejectedValueOnce(new Error('admin prompt cancelled'));
    await expect(m.installUpdate(() => {})).rejects.toThrow('admin prompt cancelled');
    expect(messageMock).toHaveBeenCalledWith(expect.stringContaining('admin prompt cancelled'), expect.anything());
    expect(invokeMock.mock.calls.filter(([cmd]) => cmd === 'restart_app_after_update')).toHaveLength(1);
  });

  it('a restart_app_after_update REJECTION on the success path surfaces (installUpdate rejects with the restart error)', async () => {
    const m = await freshModule();
    const update = fakeUpdate();
    checkMock.mockResolvedValue(update);
    await m.checkForUpdate();
    // Install succeeds; the restart invoke rejects. The success path awaits
    // restart WITHOUT a catch (updates.ts success tail), so the restart
    // error — not a silent resolve — is what the caller sees.
    invokeMock.mockImplementation(async (cmd: string) => {
      if (cmd === 'restart_app_after_update') throw new Error('restart boom');
    });
    await expect(m.installUpdate(() => {})).rejects.toThrow('restart boom');
    expect(update.install).toHaveBeenCalledTimes(1);
    expect(invokeMock.mock.calls.filter(([cmd]) => cmd === 'restart_app_after_update')).toHaveLength(1);
  });

  it('a restart_app_after_update REJECTION on the generic-failure path does not mask the install error', async () => {
    const m = await freshModule();
    const update = fakeUpdate();
    checkMock.mockResolvedValue(update);
    await m.checkForUpdate();
    // Generic install failure: the catch branch shows the dialog, then
    // awaits restart WITH .catch(() => {}) — a restart rejection there must
    // be swallowed so the ORIGINAL install error still propagates.
    invokeMock.mockImplementation(async (cmd: string) => {
      if (cmd === 'restart_app_after_update') throw new Error('restart boom');
    });
    update.install.mockRejectedValueOnce(new Error('admin prompt cancelled'));
    await expect(m.installUpdate(() => {})).rejects.toThrow('admin prompt cancelled');
    expect(messageMock).toHaveBeenCalledWith(
      'The update could not be installed: admin prompt cancelled\n\nTruongPaper will restart so your wallpapers come back.',
      { title: 'Update failed', kind: 'error' },
    );
    expect(invokeMock.mock.calls.filter(([cmd]) => cmd === 'restart_app_after_update')).toHaveLength(1);
  });

  it('can retry the same pending update after a failed install in the same module', async () => {
    const m = await freshModule();
    const update = fakeUpdate();
    checkMock.mockResolvedValue(update);
    await m.checkForUpdate();
    update.install.mockRejectedValueOnce(new Error('admin prompt cancelled'));
    await expect(m.installUpdate(() => {})).rejects.toThrow('admin prompt cancelled');
    // The failed install must not strand the single-flight or drop the
    // pending update: a second install downloads and installs it again.
    await m.installUpdate(() => {});
    expect(update.download).toHaveBeenCalledTimes(2);
    expect(update.install).toHaveBeenCalledTimes(2);
    expect(invokeMock.mock.calls.filter(([cmd]) => cmd === 'restart_app_after_update')).toHaveLength(2);
    // A failed (then retried) install of the still-pending update must
    // never close it: close is only for replaced updates.
    expect(update.close).not.toHaveBeenCalled();
  });

  it('shares a single in-flight check instead of racing two checks', async () => {
    const m = await freshModule();
    const seen: Array<{ version: string } | null> = [];
    m.onUpdateChange((u) => seen.push(u));
    let resolveCheck!: (u: unknown) => void;
    checkMock.mockImplementationOnce(() => new Promise((resolve) => { resolveCheck = resolve; }));
    const first = m.checkForUpdate();
    const second = m.checkForUpdate();
    expect(checkMock).toHaveBeenCalledTimes(1);
    const update = fakeUpdate();
    update.version = '1.2.0';
    resolveCheck(update);
    await expect(first).resolves.toMatchObject({ version: '1.2.0' });
    await expect(second).resolves.toMatchObject({ version: '1.2.0' });
    expect(m.availableUpdate()).toMatchObject({ version: '1.2.0' });
    expect(seen).toEqual([expect.objectContaining({ version: '1.2.0' })]);
    // Once settled, the next call checks again (single-flight does not stick).
    checkMock.mockResolvedValueOnce(null);
    await expect(m.checkForUpdate()).resolves.toBeNull();
    expect(checkMock).toHaveBeenCalledTimes(2);
    expect(m.availableUpdate()).toBeNull();
    // Recheck-to-null replaces the pending update with nothing: the
    // previous Update's resources must be released exactly once.
    expect(update.close).toHaveBeenCalledTimes(1);
  });

  it('clears the single-flight after a rejected check so the next call re-checks', async () => {
    vi.useFakeTimers();
    const m = await freshModule();
    checkMock.mockRejectedValue(new Error('boom'));
    invokeMock.mockResolvedValue('ok');
    const failed = m.checkForUpdate();
    const assertion = expect(failed).rejects.toThrow('boom');
    await vi.advanceTimersByTimeAsync(1500);
    await assertion;
    // Initial attempt + its one retry both ran and rejected.
    expect(checkMock).toHaveBeenCalledTimes(2);
    checkMock.mockResolvedValueOnce(null);
    await expect(m.checkForUpdate()).resolves.toBeNull();
    expect(checkMock).toHaveBeenCalledTimes(3);
  });

  it('installs the update it downloaded even if a newer check replaces the pending one', async () => {
    const m = await freshModule();
    const downloaded = fakeUpdate();
    checkMock.mockResolvedValueOnce(downloaded);
    await m.checkForUpdate();
    let releaseDownload!: () => void;
    const gate = new Promise<void>((resolve) => { releaseDownload = resolve; });
    downloaded.download.mockImplementation(() => gate);
    const installing = m.installUpdate(() => {});
    const newer = fakeUpdate();
    newer.version = '1.2.0';
    checkMock.mockResolvedValueOnce(newer);
    await m.checkForUpdate();
    expect(m.availableUpdate()?.version).toBe('1.2.0');
    // The installing update must not be closed while its install is in
    // flight (closing releases the plugin resources the install needs)…
    expect(downloaded.close).not.toHaveBeenCalled();
    releaseDownload();
    await installing;
    // …but it is closed once that install settles.
    expect(downloaded.close).toHaveBeenCalledTimes(1);
    expect(downloaded.install).toHaveBeenCalledTimes(1);
    expect(newer.install).not.toHaveBeenCalled();
    expect(invokeMock).toHaveBeenCalledWith('restart_app_after_update');
  });

  it('closes a replaced update after its install fails, and never while its download is in flight', async () => {
    const m = await freshModule();
    const downloaded = fakeUpdate();
    checkMock.mockResolvedValueOnce(downloaded);
    await m.checkForUpdate();
    let releaseDownload!: () => void;
    const gate = new Promise<void>((resolve) => { releaseDownload = resolve; });
    downloaded.download.mockImplementation(() => gate);
    downloaded.install.mockRejectedValueOnce(new Error('admin prompt cancelled'));
    const installing = m.installUpdate(() => {});
    const newer = fakeUpdate();
    newer.version = '1.2.0';
    checkMock.mockResolvedValueOnce(newer);
    await m.checkForUpdate();
    expect(m.availableUpdate()?.version).toBe('1.2.0');
    // Mid-download the replaced update's resources are what the install is
    // using: closing it now would break the in-flight download/install.
    expect(downloaded.close).not.toHaveBeenCalled();
    releaseDownload();
    await expect(installing).rejects.toThrow('admin prompt cancelled');
    // The deferred close must still happen when the install settles by
    // failing — settling is what releases it, not success.
    expect(downloaded.close).toHaveBeenCalledTimes(1);
    expect(downloaded.install).toHaveBeenCalledTimes(1);
    expect(newer.install).not.toHaveBeenCalled();
  });

  it('closes a replaced update after its download fails, and never while the download is in flight', async () => {
    const m = await freshModule();
    const downloaded = fakeUpdate();
    checkMock.mockResolvedValueOnce(downloaded);
    await m.checkForUpdate();
    let rejectDownload!: (err: Error) => void;
    const gate = new Promise<void>((_resolve, reject) => { rejectDownload = reject; });
    downloaded.download.mockImplementation(() => gate);
    const installing = m.installUpdate(() => {});
    const newer = fakeUpdate();
    newer.version = '1.2.0';
    checkMock.mockResolvedValueOnce(newer);
    await m.checkForUpdate();
    expect(m.availableUpdate()?.version).toBe('1.2.0');
    // Still downloading: the replaced update must not be closed under the
    // in-flight download.
    expect(downloaded.close).not.toHaveBeenCalled();
    rejectDownload(new Error('network down mid-download'));
    await expect(installing).rejects.toThrow('network down mid-download');
    // Settling by download FAILURE releases the deferred close too (finally,
    // not success), exactly like an install failure does.
    expect(downloaded.close).toHaveBeenCalledTimes(1);
    expect(downloaded.install).not.toHaveBeenCalled();
    expect(newer.install).not.toHaveBeenCalled();
    expect(invokeMock.mock.calls.some(([cmd]) => cmd === 'runtime_shutdown_for_update')).toBe(false);
  });

  it('does not close a replaced update while its install is still pending', async () => {
    const m = await freshModule();
    const downloaded = fakeUpdate();
    checkMock.mockResolvedValueOnce(downloaded);
    await m.checkForUpdate();
    // Download completes immediately; the INSTALL stays gated. Replacing the
    // pending update mid-install must defer the close until install settles
    // (not merely until the download settles).
    let releaseInstall!: () => void;
    const installGate = new Promise<void>((resolve) => { releaseInstall = resolve; });
    downloaded.install.mockImplementation(() => installGate);
    const installing = m.installUpdate(() => {});
    await vi.waitFor(() => expect(invokeMock.mock.calls.some(([cmd]) => cmd === 'runtime_shutdown_for_update')).toBe(true));
    expect(downloaded.install).toHaveBeenCalledTimes(1);
    const newer = fakeUpdate();
    newer.version = '1.2.0';
    checkMock.mockResolvedValueOnce(newer);
    await m.checkForUpdate();
    expect(m.availableUpdate()?.version).toBe('1.2.0');
    // Install has not settled: no close yet.
    expect(downloaded.close).not.toHaveBeenCalled();
    releaseInstall();
    await installing;
    expect(downloaded.close).toHaveBeenCalledTimes(1);
    expect(newer.install).not.toHaveBeenCalled();
    expect(invokeMock).toHaveBeenCalledWith('restart_app_after_update');
  });

  it('a throwing close() on the DEFERRED install-finally path does not reject the install', async () => {
    const m = await freshModule();
    const downloaded = fakeUpdate();
    checkMock.mockResolvedValueOnce(downloaded);
    await m.checkForUpdate();
    // Download completes; INSTALL stays gated, then a newer check replaces
    // the pending update so its close is deferred to the install's finally.
    let releaseInstall!: () => void;
    const installGate = new Promise<void>((resolve) => { releaseInstall = resolve; });
    downloaded.install.mockImplementation(() => installGate);
    // The deferred close THROWS synchronously when the finally runs it:
    // closeUpdate's guard must swallow it there too (the immediate-replace
    // pins above only cover the checkForUpdate path), so the install still
    // resolves and the restart still fires.
    downloaded.close.mockImplementation(() => { throw new Error('deferred close boom'); });
    const installing = m.installUpdate(() => {});
    await vi.waitFor(() => expect(downloaded.install).toHaveBeenCalledTimes(1));
    const newer = fakeUpdate();
    newer.version = '1.2.0';
    checkMock.mockResolvedValueOnce(newer);
    await m.checkForUpdate();
    expect(downloaded.close).not.toHaveBeenCalled();
    releaseInstall();
    await expect(installing).resolves.toBeUndefined();
    expect(downloaded.close).toHaveBeenCalledTimes(1);
    expect(invokeMock).toHaveBeenCalledWith('restart_app_after_update');
    expect(m.availableUpdate()?.version).toBe('1.2.0');
  });

  it('an ASYNC-REJECTING close() on the deferred install-finally path does not reject the install (nor surface an unhandled rejection)', async () => {
    const m = await freshModule();
    const downloaded = fakeUpdate();
    checkMock.mockResolvedValueOnce(downloaded);
    await m.checkForUpdate();
    let releaseInstall!: () => void;
    const installGate = new Promise<void>((resolve) => { releaseInstall = resolve; });
    downloaded.install.mockImplementation(() => installGate);
    // The deferred close returns a REJECTED promise (the real plugin API is
    // async): closeUpdate must attach a catch so neither the install's
    // finally nor an unhandled rejection breaks the restart flow. The
    // sync-throw twin above does not cover the promise leg.
    downloaded.close.mockRejectedValue(new Error('deferred async close boom'));
    const installing = m.installUpdate(() => {});
    await vi.waitFor(() => expect(downloaded.install).toHaveBeenCalledTimes(1));
    const newer = fakeUpdate();
    newer.version = '1.2.0';
    checkMock.mockResolvedValueOnce(newer);
    await m.checkForUpdate();
    expect(downloaded.close).not.toHaveBeenCalled();
    releaseInstall();
    await expect(installing).resolves.toBeUndefined();
    expect(downloaded.close).toHaveBeenCalledTimes(1);
    // Let the rejected close promise settle: it must have been caught
    // internally (vitest fails the run on an unhandled rejection).
    await vi.waitFor(() => expect(invokeMock).toHaveBeenCalledWith('restart_app_after_update'));
    expect(m.availableUpdate()?.version).toBe('1.2.0');
  });

  it('closes a replaced update immediately when no install is using it', async () => {
    const m = await freshModule();
    const first = fakeUpdate();
    const second = fakeUpdate();
    second.version = '1.2.0';
    checkMock.mockResolvedValueOnce(first);
    await m.checkForUpdate();
    expect(first.close).not.toHaveBeenCalled();
    checkMock.mockResolvedValueOnce(second);
    await m.checkForUpdate();
    expect(first.close).toHaveBeenCalledTimes(1);
    expect(second.close).not.toHaveBeenCalled();
    expect(m.availableUpdate()?.version).toBe('1.2.0');
  });

  it('a throwing close() on a replaced update does not break the check', async () => {
    const m = await freshModule();
    const first = fakeUpdate();
    const second = fakeUpdate();
    second.version = '1.2.0';
    // closeUpdate wraps the call: a synchronous throw from the plugin's
    // close must be swallowed, not reject the replacing checkForUpdate.
    first.close.mockImplementation(() => { throw new Error('close boom'); });
    checkMock.mockResolvedValueOnce(first);
    await m.checkForUpdate();
    checkMock.mockResolvedValueOnce(second);
    await expect(m.checkForUpdate()).resolves.toMatchObject({ version: '1.2.0' });
    expect(first.close).toHaveBeenCalledTimes(1);
    expect(m.availableUpdate()).toMatchObject({ version: '1.2.0' });
  });

  it('a rejecting close() on a replaced update does not break the check or leak an unhandled rejection', async () => {
    const m = await freshModule();
    const first = fakeUpdate();
    const second = fakeUpdate();
    second.version = '1.2.0';
    first.close.mockRejectedValue(new Error('close async boom'));
    checkMock.mockResolvedValueOnce(first);
    await m.checkForUpdate();
    checkMock.mockResolvedValueOnce(second);
    await expect(m.checkForUpdate()).resolves.toMatchObject({ version: '1.2.0' });
    expect(first.close).toHaveBeenCalledTimes(1);
    // Let the rejected close promise settle: closeUpdate attaches a catch,
    // so nothing may surface as an unhandled rejection (vitest would fail
    // the run on one) and the pending update is still the new one.
    await Promise.resolve();
    await Promise.resolve();
    expect(m.availableUpdate()).toMatchObject({ version: '1.2.0' });
  });

  it('does not install or restart twice when install is started while one is in flight', async () => {
    const m = await freshModule();
    const update = fakeUpdate();
    checkMock.mockResolvedValue(update);
    await m.checkForUpdate();
    let releaseDownload!: () => void;
    const gate = new Promise<void>((resolve) => { releaseDownload = resolve; });
    update.download.mockImplementation(() => gate);
    const first = m.installUpdate(() => {});
    const second = m.installUpdate(() => {});
    // The second caller shares the first caller's promise: it stays pending
    // for exactly as long as the first install is in flight, then both
    // callers settle fulfilled together.
    expect(second).toBe(first);
    let firstSettled = false;
    let secondSettled = false;
    void first.then(() => { firstSettled = true; }, () => { firstSettled = true; });
    void second.then(() => { secondSettled = true; }, () => { secondSettled = true; });
    await Promise.resolve();
    await Promise.resolve();
    expect(firstSettled).toBe(false);
    expect(secondSettled).toBe(false);
    releaseDownload();
    const results = await Promise.allSettled([first, second]);
    expect(results.map((r) => r.status)).toEqual(['fulfilled', 'fulfilled']);
    expect(update.download).toHaveBeenCalledTimes(1);
    expect(update.install).toHaveBeenCalledTimes(1);
    expect(invokeMock.mock.calls.filter(([cmd]) => cmd === 'restart_app_after_update')).toHaveLength(1);
  });

  it('exits via restart when macOS could not put the previous app back (wedged process must not linger)', async () => {
    const m = await freshModule();
    const update = fakeUpdate();
    checkMock.mockResolvedValue(update);
    await m.checkForUpdate();
    invokeMock.mockResolvedValue(undefined);
    update.install.mockRejectedValueOnce(new Error('failed to install the update and to restore the previous app, which was left at /tmp/x'));
    await expect(m.installUpdate(() => {})).rejects.toThrow('restore the previous app');
    // Restore-branch dialog pinned EXACTLY (round-20 #91): full text and the
    // exact options object — no buttons override, nothing extra.
    expect(messageMock).toHaveBeenCalledTimes(1);
    expect(messageMock).toHaveBeenCalledWith(
      'The update could not be installed: failed to install the update and to restore the previous app, which was left at /tmp/x\n\nTruongPaper will now quit. Move the kept app back to its original location (see above), then relaunch it — your wallpapers and settings are preserved in your library data folder.',
      { title: 'Update failed', kind: 'error' },
    );
    expect(invokeMock).toHaveBeenCalledWith('restart_app_after_update');
  });

  it('still exits via restart — and still rejects with the restore error — when the restore-previous dialog itself rejects', async () => {
    const m = await freshModule();
    const update = fakeUpdate();
    checkMock.mockResolvedValue(update);
    await m.checkForUpdate();
    invokeMock.mockResolvedValue(undefined);
    update.install.mockRejectedValueOnce(new Error('failed to install the update and to restore the previous app, which was left at /tmp/x'));
    // The dialog call in the restore branch must be caught: its rejection
    // (dialog down) must never replace the original restore error.
    messageMock.mockRejectedValueOnce(new Error('dialog unavailable'));
    await expect(m.installUpdate(() => {})).rejects.toThrow('restore the previous app');
    expect(messageMock).toHaveBeenCalledWith(expect.stringContaining('/tmp/x'), expect.anything());
    expect(invokeMock).toHaveBeenCalledWith('restart_app_after_update');
  });

  it('a STRING restore-branch rejection hits the restore regex via String(error), not "undefined" (.message)' , async () => {
    const m = await freshModule();
    const update = fakeUpdate();
    checkMock.mockResolvedValue(update);
    await m.checkForUpdate();
    // Non-Error string rejection: `error.message` would be undefined and the
    // restore regex could never match. String(error) (updates.ts:137) must
    // be what the branch tests, so this takes the restore path (dialog + exit-via-restart).
    const rejection = 'failed to restore the previous app, left at /tmp/str-restore';
    update.install.mockRejectedValueOnce(rejection);
    let caught: unknown;
    try { await m.installUpdate(() => {}); } catch (e) { caught = e; }
    expect(caught).toBe(rejection);
    expect(messageMock).toHaveBeenCalledWith(expect.stringContaining('/tmp/str-restore'), expect.anything());
    const shown = messageMock.mock.calls[0][0] as string;
    expect(shown).not.toContain('undefined');
    expect(invokeMock.mock.calls.some(([cmd]) => cmd === 'restart_app_after_update')).toBe(true);
  });

  it('an OBJECT restore-branch rejection (custom toString) hits the restore regex via String(error)', async () => {
    const m = await freshModule();
    const update = fakeUpdate();
    checkMock.mockResolvedValue(update);
    await m.checkForUpdate();
    const rejection = { toString: () => 'could not restore the previous app (/tmp/obj-restore)' };
    update.install.mockRejectedValueOnce(rejection);
    let caught: unknown;
    try { await m.installUpdate(() => {}); } catch (e) { caught = e; }
    expect(caught).toBe(rejection);
    expect(messageMock).toHaveBeenCalledWith(expect.stringContaining('/tmp/obj-restore'), expect.anything());
    expect((messageMock.mock.calls[0][0] as string)).not.toContain('undefined');
    expect(invokeMock.mock.calls.some(([cmd]) => cmd === 'restart_app_after_update')).toBe(true);
  });

  it('a STRING generic-failure rejection shows the string (String conversion) and relaunches', async () => {
    const m = await freshModule();
    const update = fakeUpdate();
    checkMock.mockResolvedValue(update);
    await m.checkForUpdate();
    const rejection = 'plain string admin cancelled';
    update.install.mockRejectedValueOnce(rejection);
    let caught: unknown;
    try { await m.installUpdate(() => {}); } catch (e) { caught = e; }
    expect(caught).toBe(rejection);
    const shown = messageMock.mock.calls[0][0] as string;
    expect(shown).toContain('plain string admin cancelled');
    expect(shown).not.toContain('undefined');
    expect(invokeMock.mock.calls.filter(([cmd]) => cmd === 'restart_app_after_update')).toHaveLength(1);
  });

  it('an OBJECT generic-failure rejection shows String(error) ("[object Object]"), never "undefined", and relaunches', async () => {
    const m = await freshModule();
    const update = fakeUpdate();
    checkMock.mockResolvedValue(update);
    await m.checkForUpdate();
    // Plain object without message/toString override: String() conversion
    // (not `.message` access, which would render "undefined") is pinned —
    // the dialog must show "[object Object]" and take the generic path.
    const rejection = { code: 42 };
    update.install.mockRejectedValueOnce(rejection);
    let caught: unknown;
    try { await m.installUpdate(() => {}); } catch (e) { caught = e; }
    expect(caught).toBe(rejection);
    const shown = messageMock.mock.calls[0][0] as string;
    expect(shown).toContain('[object Object]');
    expect(shown).not.toContain('undefined');
    expect(invokeMock.mock.calls.filter(([cmd]) => cmd === 'restart_app_after_update')).toHaveLength(1);
  });

  it('round-44 #95: restore-failure LATCH retry leg — a second installUpdate is blocked BEFORE any download/install/shutdown (wedged process never retries against the missing bundle)', async () => {
    const m = await freshModule();
    const update = fakeUpdate();
    checkMock.mockResolvedValue(update);
    await m.checkForUpdate();
    invokeMock.mockResolvedValue(undefined);
    update.install.mockRejectedValueOnce(new Error('failed to install the update and to restore the previous app, which was left at /tmp/latch44'));
    await expect(m.installUpdate(() => {})).rejects.toThrow('restore the previous app');
    expect(update.install).toHaveBeenCalledTimes(1);
    expect(update.download).toHaveBeenCalledTimes(1);
    // Retry: the latch (set BEFORE the dialog/restart in the first
    // failure) blocks at installSnapshot entry — exact blocked text,
    // and NOTHING re-runs: no download, no install, no shutdown or
    // restart invoke, no dialog.
    update.install.mockClear();
    update.download.mockClear();
    invokeMock.mockClear();
    messageMock.mockClear();
    await expect(m.installUpdate(() => {})).rejects.toThrow(
      'Update install is blocked after a failed restore: quit TruongPaper and move the kept app back to its original location, then relaunch it and try again.',
    );
    expect(update.download).not.toHaveBeenCalled();
    expect(update.install).not.toHaveBeenCalled();
    expect(invokeMock).not.toHaveBeenCalled();
    expect(messageMock).not.toHaveBeenCalled();
    // A third attempt is blocked the same way (the latch never clears).
    await expect(m.installUpdate(() => {})).rejects.toThrow(/blocked after a failed restore/);
    expect(update.install).not.toHaveBeenCalled();
  });

  it('round-44 #95: method-pair usability — check results missing/non-function/throwing download or install resolve as NO update (null + listener null, dropped result closed, install refuses)', async () => {
    // hasUsableUpdateMethods guards BOTH callables (the install path
    // drives download THEN install): each broken shape below must be
    // treated as no-update — never offered as pending, and a distinct
    // dropped result is released via close().
    const base = () => ({
      version: '1.1.0', currentVersion: '1.0.0', date: '2025-01-02T00:00:00Z', body: 'notes44',
      download: vi.fn(async () => {}), install: vi.fn(async () => {}), close: vi.fn(async () => {}),
    });
    const throwingGetter = (key: string) => {
      const u = base() as Record<string, unknown>;
      Object.defineProperty(u, key, { configurable: true, get: () => { throw new Error(`${key} getter exploded44`); } });
      return u;
    };
    const legs: Array<{ label: string; make: () => Record<string, unknown> }> = [
      { label: 'missing download', make: () => { const u = base() as Record<string, unknown>; delete u.download; return u; } },
      { label: 'missing install', make: () => { const u = base() as Record<string, unknown>; delete u.install; return u; } },
      { label: 'non-function download', make: () => ({ ...base(), download: 'not-a-function' }) },
      { label: 'non-function install', make: () => ({ ...base(), install: 42 }) },
      { label: 'throwing download getter', make: () => throwingGetter('download') },
      { label: 'throwing install getter', make: () => throwingGetter('install') },
    ];
    for (const { label, make } of legs) {
      const m = await freshModule();
      const bad = make();
      checkMock.mockResolvedValue(bad);
      const seen: unknown[] = [];
      m.onUpdateChange((u) => seen.push(u));
      await expect(m.checkForUpdate(), label).resolves.toBeNull();
      expect(seen, label).toEqual([null]);
      expect(m.availableUpdate(), label).toBeNull();
      await expect(m.installUpdate(() => {}), label).rejects.toThrow('No update available');
      // The distinct dropped result is released (close called once).
      expect(bad.close, label).toHaveBeenCalledTimes(1);
    }
    // Control: the intact pair is offered normally.
    const m = await freshModule();
    const good = base();
    checkMock.mockResolvedValue(good);
    await expect(m.checkForUpdate()).resolves.toMatchObject({ version: '1.1.0' });
    expect(m.availableUpdate()).toMatchObject({ version: '1.1.0' });
    expect(good.close).not.toHaveBeenCalled();
  });

  it('a failing recheck after a successful check retains the pending update (not cleared, not notified-null)', async () => {
    vi.useFakeTimers();
    const m = await freshModule();
    const update = fakeUpdate();
    checkMock.mockResolvedValueOnce(update);
    const seen: unknown[] = [];
    m.onUpdateChange((u) => seen.push(u));
    await expect(m.checkForUpdate()).resolves.toMatchObject({ version: '1.1.0' });
    expect(seen).toEqual([expect.objectContaining({ version: '1.1.0' })]);
    // Recheck fails on BOTH attempts (feed healthy): the rejection must not
    // clear the previously-found pending update nor notify listeners null.
    checkMock.mockRejectedValue(new Error('recheck boom'));
    invokeMock.mockResolvedValue('ok');
    const failed = m.checkForUpdate();
    const assertion = expect(failed).rejects.toThrow('recheck boom');
    await vi.advanceTimersByTimeAsync(1500);
    await assertion;
    expect(checkMock).toHaveBeenCalledTimes(3);
    expect(m.availableUpdate()).toMatchObject({ version: '1.1.0' });
    expect(seen).toEqual([expect.objectContaining({ version: '1.1.0' })]);
    expect(update.close).not.toHaveBeenCalled();
  });

  it('still installs if runtime_shutdown_for_update fails', async () => {
    const m = await freshModule();
    const update = fakeUpdate();
    checkMock.mockResolvedValue(update);
    await m.checkForUpdate();
    invokeMock.mockRejectedValueOnce(new Error('not running')).mockResolvedValueOnce(undefined);
    await m.installUpdate(() => {});
    expect(update.install).toHaveBeenCalled();
    expect(invokeMock).toHaveBeenCalledWith('restart_app_after_update');
  });

  it('keeps the wallpapers running when the download fails', async () => {
    const m = await freshModule();
    const update = fakeUpdate();
    checkMock.mockResolvedValue(update);
    await m.checkForUpdate();
    update.download.mockRejectedValueOnce(new Error('network down'));
    await expect(m.installUpdate(() => {})).rejects.toThrow('network down');
    expect(invokeMock).not.toHaveBeenCalledWith('runtime_shutdown_for_update', undefined);
    expect(invokeMock.mock.calls.some(([cmd]) => cmd === 'runtime_shutdown_for_update')).toBe(false);
    expect(invokeMock.mock.calls.some(([cmd]) => cmd === 'restart_app_after_update')).toBe(false);
    expect(update.install).not.toHaveBeenCalled();
  });

  it('round-42 #95: closed-update re-offer — a check resolving an already-closed Update object does not resurrect it (kept pending returned, no notify, no second close)', async () => {
    const m = await freshModule();
    const mk = (version: string) => ({
      version, currentVersion: '1.0.0', date: '2025-01-02T00:00:00Z', body: `Notes ${version}`,
      download: vi.fn(async () => {}), install: vi.fn(async () => {}), close: vi.fn(async () => {}),
    });
    const u1 = mk('2.0.0');
    const u2 = mk('3.0.0');
    const heard: Array<string | null> = [];
    const unlisten = m.onUpdateChange((u) => { heard.push(u?.version ?? null); });
    try {
      checkMock.mockResolvedValueOnce(u1);
      await expect(m.checkForUpdate()).resolves.toMatchObject({ version: '2.0.0' });
      checkMock.mockResolvedValueOnce(u2);
      await expect(m.checkForUpdate()).resolves.toMatchObject({ version: '3.0.0' });
      // Replacing u1 closed it exactly once; u2 is the live pending.
      expect(u1.close).toHaveBeenCalledTimes(1);
      expect(u2.close).not.toHaveBeenCalled();
      expect(heard).toEqual(['2.0.0', '3.0.0']);
      // A later check re-offers the SAME closed u1 object: it must be
      // skipped entirely — the caller receives the KEPT pending (u2)
      // summary, listeners are NOT notified, and u1 is not closed again.
      checkMock.mockResolvedValueOnce(u1);
      await expect(m.checkForUpdate()).resolves.toMatchObject({ version: '3.0.0' });
      expect(m.availableUpdate()).toMatchObject({ version: '3.0.0' });
      expect(heard).toEqual(['2.0.0', '3.0.0']);
      expect(u1.close).toHaveBeenCalledTimes(1);
      expect(u2.close).not.toHaveBeenCalled();
    } finally {
      unlisten();
    }
  });

  it('round-42 #95: appVersion sync-throw — a synchronous getVersion() throw becomes a rejected promise, never a sync throw at the call site', async () => {
    getVersionMock.mockImplementation(() => { throw new Error('getVersion sync boom42'); });
    const m = await freshModule();
    let p: Promise<string> | undefined;
    expect(() => { p = m.appVersion(); }).not.toThrow();
    await expect(p!).rejects.toThrow('getVersion sync boom42');
  });

  it('round-43 #95: closed-update re-offer with previous=null — a check re-offering an already-closed object with NO pending kept resolves null, no notify, no second close', async () => {
    const m = await freshModule();
    const u1 = {
      version: '2.0.0', currentVersion: '1.0.0', date: '2025-01-02T00:00:00Z', body: 'Notes 2.0.0',
      download: vi.fn(async () => {}), install: vi.fn(async () => {}), close: vi.fn(async () => {}),
    };
    const heard: Array<string | null> = [];
    const unlisten = m.onUpdateChange((u) => { heard.push(u?.version ?? null); });
    try {
      checkMock.mockResolvedValueOnce(u1);
      await expect(m.checkForUpdate()).resolves.toMatchObject({ version: '2.0.0' });
      // A null check replaces (and closes) u1: pending is now null.
      checkMock.mockResolvedValueOnce(null);
      await expect(m.checkForUpdate()).resolves.toBeNull();
      expect(u1.close).toHaveBeenCalledTimes(1);
      expect(m.availableUpdate()).toBeNull();
      expect(heard).toEqual(['2.0.0', null]);
      // Re-offer the SAME closed object with previous === null: it
      // must be skipped entirely — resolves null (nothing kept),
      // listeners are NOT notified again, no second close.
      checkMock.mockResolvedValueOnce(u1);
      await expect(m.checkForUpdate()).resolves.toBeNull();
      expect(m.availableUpdate()).toBeNull();
      expect(heard).toEqual(['2.0.0', null]);
      expect(u1.close).toHaveBeenCalledTimes(1);
    } finally {
      unlisten();
    }
  });

  it('round-45 #95: listener mutation isolation — a mutating listener poisons neither the next listener, concurrent callers, the check result, nor availableUpdate()', async () => {
    const m = await freshModule();
    checkMock.mockResolvedValue(fakeUpdate());
    const pristine = {
      version: '1.1.0', currentVersion: '1.0.0',
      date: '2025-01-02T00:00:00Z', notes: 'Faster Liquid Glass transitions',
    };
    const seenSecond: unknown[] = [];
    m.onUpdateChange((u) => {
      if (u) { u.version = 'HACKED45'; u.notes = 'HACKED'; u.currentVersion = '0.0.0'; }
    });
    m.onUpdateChange((u) => { seenSecond.push(u ? { ...u } : u); });
    const [callerA, callerB] = await Promise.all([m.checkForUpdate(), m.checkForUpdate()]);
    // Per-listener clone: the second listener receives the pristine summary.
    expect(seenSecond).toEqual([pristine]);
    // Both concurrent callers receive pristine own clones.
    expect(callerA).toEqual(pristine);
    expect(callerB).toEqual(pristine);
    expect(callerA).not.toBe(callerB);
    // Caller-side mutation does not reach availableUpdate() or the peer caller.
    callerA!.version = 'HACKED-CALLER45';
    expect(m.availableUpdate()).toEqual(pristine);
    expect(callerB!.version).toBe('1.1.0');
    expect(seenSecond).toEqual([pristine]);
  });

  it('round-46 #95: late progress after download RESOLVES — plugin progress events arriving after settle (during/after install) never reach onProgress again', async () => {
    const m = await freshModule();
    let progressCb: ((e: unknown) => void) | null = null;
    let releaseDownload!: () => void;
    const downloadGate = new Promise<void>((resolve) => { releaseDownload = resolve; });
    const update = fakeUpdate();
    update.download = vi.fn(async (cb: (e: unknown) => void) => {
      progressCb = cb;
      cb({ event: 'Started', data: { contentLength: 100 } });
      cb({ event: 'Progress', data: { chunkLength: 40 } });
      await downloadGate;
    }) as never;
    checkMock.mockResolvedValue(update);
    await m.checkForUpdate();
    const onProgress = vi.fn();
    const installing = m.installUpdate(onProgress);
    await vi.waitFor(() => expect(progressCb).not.toBeNull());
    await vi.waitFor(() => expect(onProgress.mock.calls).toEqual([[0, 100], [40, 100]]));
    // Download settles (install then runs to completion + restart invoke).
    releaseDownload();
    await installing;
    expect(update.install).toHaveBeenCalledTimes(1);
    expect(invokeMock.mock.calls).toContainEqual(['restart_app_after_update']);
    const settledCalls = onProgress.mock.calls.length;
    // LATE plugin events after settle: the settled gate swallows them
    // (reporting progress for a finished download would mislead the UI).
    progressCb!({ event: 'Progress', data: { chunkLength: 10 } });
    progressCb!({ event: 'Started', data: { contentLength: 999 } });
    progressCb!({ event: 'Progress', data: { chunkLength: 1000 } });
    expect(onProgress).toHaveBeenCalledTimes(settledCalls);
  });

  it('round-46 #95: late progress after download REJECTS — events arriving after the rejection never reach onProgress; the download error propagates', async () => {
    const m = await freshModule();
    let progressCb: ((e: unknown) => void) | null = null;
    let releaseDownload!: () => void;
    const downloadGate = new Promise<void>((resolve) => { releaseDownload = resolve; });
    const update = fakeUpdate();
    update.download = vi.fn(async (cb: (e: unknown) => void) => {
      progressCb = cb;
      cb({ event: 'Started', data: { contentLength: 50 } });
      cb({ event: 'Progress', data: { chunkLength: 25 } });
      await downloadGate;
      throw new Error('download failed46');
    }) as never;
    checkMock.mockResolvedValue(update);
    await m.checkForUpdate();
    const onProgress = vi.fn();
    const installing = m.installUpdate(onProgress);
    const installingAssert = expect(installing).rejects.toThrow('download failed46');
    await vi.waitFor(() => expect(progressCb).not.toBeNull());
    await vi.waitFor(() => expect(onProgress.mock.calls).toEqual([[0, 50], [25, 50]]));
    releaseDownload();
    await installingAssert;
    expect(update.install).not.toHaveBeenCalled();
    const settledCalls = onProgress.mock.calls.length;
    // Late events after the REJECTION settle: still gated out.
    progressCb!({ event: 'Progress', data: { chunkLength: 25 } });
    progressCb!({ event: 'Progress', data: { chunkLength: 25 } });
    expect(onProgress).toHaveBeenCalledTimes(settledCalls);
  });

  it('round-47 #95: HOSTILE progress events — non-objects/no-data/throwing getters skip without escaping; NaN/negative/string chunks count 0 (callback still fires unchanged); negative/garbage totals read null; accumulation saturates at MAX_SAFE_INTEGER; a throwing onProgress never aborts the install', async () => {
    const m = await freshModule();
    const throwingEvent: Record<string, unknown> = {};
    Object.defineProperty(throwingEvent, 'event', { configurable: true, enumerable: true, get() { throw new Error('event getter exploded47'); } });
    const throwingChunk: Record<string, unknown> = { event: 'Progress', data: {} };
    Object.defineProperty(throwingChunk.data as Record<string, unknown>, 'chunkLength', {
      configurable: true, enumerable: true,
      get() { throw new Error('chunkLength getter exploded47'); },
    });
    const hostileEvents: unknown[] = [
      null,
      undefined,
      'a-string-event',
      42,
      { event: 'Started', data: { contentLength: 100 } }, // → (0, 100)
      { event: 'Progress', data: { chunkLength: 40 } }, // → (40, 100)
      { event: 'Progress', data: { chunkLength: Number.NaN } }, // chunk 0 → (40, 100)
      { event: 'Progress', data: { chunkLength: -5 } }, // chunk 0 → (40, 100)
      { event: 'Progress', data: { chunkLength: '10' } }, // chunk 0 → (40, 100)
      { event: 'Progress' }, // no data → skipped, NO callback
      { event: 'Mystery', data: { chunkLength: 999 } }, // unknown kind → callback fires unchanged (40, 100)
      throwingEvent, // catch → skipped, NO callback
      throwingChunk, // catch → skipped, NO callback
      { event: 'Started', data: { contentLength: -1 } }, // garbage total → (40, null)
      { event: 'Started', data: { contentLength: '50' } }, // garbage total → (40, null)
      { event: 'Progress', data: { chunkLength: 20 } }, // → (60, null)
      { event: 'Progress', data: { chunkLength: Number.MAX_SAFE_INTEGER } }, // saturate → (MAX_SAFE, null)
      { event: 'Progress', data: { chunkLength: Number.MAX_SAFE_INTEGER } }, // stays saturated
    ];
    const update = fakeUpdate();
    update.download = vi.fn(async (cb: (e: unknown) => void) => {
      for (const e of hostileEvents) cb(e);
    }) as never;
    checkMock.mockResolvedValue(update);
    await m.checkForUpdate();
    const onProgress = vi.fn();
    await expect(m.installUpdate(onProgress)).resolves.toBeUndefined();
    expect(update.install).toHaveBeenCalledTimes(1);
    expect(invokeMock.mock.calls).toContainEqual(['restart_app_after_update']);
    expect(onProgress.mock.calls).toEqual([
      [0, 100],
      [40, 100],
      [40, 100],
      [40, 100],
      [40, 100],
      [40, 100],
      [40, null],
      [40, null],
      [60, null],
      [Number.MAX_SAFE_INTEGER, null],
      [Number.MAX_SAFE_INTEGER, null],
    ]);
    // Phase B — a THROWING onProgress callback: isolated per call, the
    // download/install/restart sequence still completes.
    const m2 = await freshModule();
    const update2 = fakeUpdate([{ event: 'Started', data: { contentLength: 10 } }, { event: 'Progress', data: { chunkLength: 5 } }]);
    checkMock.mockResolvedValue(update2);
    await m2.checkForUpdate();
    const throwingProgress = vi.fn(() => { throw new Error('progress callback exploded47'); });
    await expect(m2.installUpdate(throwingProgress as never)).resolves.toBeUndefined();
    expect(throwingProgress).toHaveBeenCalledTimes(2);
    expect(update2.install).toHaveBeenCalledTimes(1);
  });

  it('round-47 #95: SYNCHRONOUS-REENTRANT check() — re-entering checkForUpdate from inside the plugin check call and from a notify listener joins the single flight (one plugin check, both callers resolve own clones)', async () => {
    const m = await freshModule();
    const update = fakeUpdate();
    const innerPromises: Array<Promise<unknown>> = [];
    // Phase A — the plugin double synchronously re-enters checkForUpdate
    // DURING the first check() invocation (before any await settles):
    // the slot was reserved synchronously at entry, so the reentrant
    // call joins the same flight instead of racing a second check.
    checkMock.mockImplementation(async () => {
      innerPromises.push(m.checkForUpdate());
      return update;
    });
    const outer = await m.checkForUpdate();
    expect(outer).toMatchObject({ version: '1.1.0' });
    expect(checkMock).toHaveBeenCalledTimes(1);
    expect(innerPromises).toHaveLength(1);
    const inner = (await innerPromises[0]) as { version: string } | null;
    expect(inner).toMatchObject({ version: '1.1.0' });
    expect(inner).not.toBe(outer); // own clone per caller
    // Phase B — a notify listener synchronously re-enters during the
    // publish: still the same flight (the slot clears only after the
    // run settles), exactly one plugin check for the fresh module.
    const m2 = await freshModule();
    checkMock.mockReset();
    checkMock.mockResolvedValue(fakeUpdate());
    const listenerInner: Array<Promise<unknown>> = [];
    m2.onUpdateChange(() => { listenerInner.push(m2.checkForUpdate()); });
    const outer2 = await m2.checkForUpdate();
    expect(outer2).toMatchObject({ version: '1.1.0' });
    expect(checkMock).toHaveBeenCalledTimes(1);
    expect(listenerInner).toHaveLength(1);
    await expect(listenerInner[0]).resolves.toMatchObject({ version: '1.1.0' });
    expect(checkMock).toHaveBeenCalledTimes(1);
  });

  it('round-49 #95: appVersion NON-STRING resolution — number/null/object/boolean/undefined resolutions all reject "Invalid app version" (never render garbage as the version)', async () => {
    for (const garbage of [42, null, {}, true, undefined] as const) {
      getVersionMock.mockResolvedValue(garbage as never);
      const m = await freshModule();
      await expect(m.appVersion(), String(garbage)).rejects.toThrow('Invalid app version');
    }
    // Control: a string (even empty) is a resolution, not a rejection.
    getVersionMock.mockResolvedValue('');
    const m = await freshModule();
    await expect(m.appVersion()).resolves.toBe('');
  });

  it('round-49 #95: install-time PRE-download gate — methods removed after check: install refuses BEFORE any download/shutdown, pending dropped + notified null, close exactly once (retry does not re-close)', async () => {
    const m = await freshModule();
    const update = fakeUpdate();
    checkMock.mockResolvedValue(update);
    const seen: Array<string | null> = [];
    m.onUpdateChange((u) => seen.push(u?.version ?? null));
    await expect(m.checkForUpdate()).resolves.toMatchObject({ version: '1.1.0' });
    // The plugin methods vanish between check and install.
    delete (update as unknown as Record<string, unknown>).install;
    await expect(m.installUpdate(() => {})).rejects.toThrow('No update available');
    expect(update.download).not.toHaveBeenCalled();
    expect(invokeMock.mock.calls.some(([cmd]) => cmd === 'runtime_shutdown_for_update')).toBe(false);
    expect(m.availableUpdate()).toBeNull();
    expect(seen).toEqual(['1.1.0', null]);
    expect(update.close).toHaveBeenCalledTimes(1); // exactly once at the gate
    // Retry: pending is gone, the gate does not re-close the same object.
    await expect(m.installUpdate(() => {})).rejects.toThrow('No update available');
    expect(update.close).toHaveBeenCalledTimes(1);
    expect(update.download).not.toHaveBeenCalled();
  });

  it('round-49 #95: install-time POST-download gate — methods removed DURING download: install refuses BEFORE shutdown/install, pending dropped + notified null, close exactly once in total (install-finally deferred close must not double-close)', async () => {
    const m = await freshModule();
    const update = fakeUpdate();
    checkMock.mockResolvedValue(update);
    const seen: Array<string | null> = [];
    m.onUpdateChange((u) => seen.push(u?.version ?? null));
    await expect(m.checkForUpdate()).resolves.toMatchObject({ version: '1.1.0' });
    // The method is stripped while the download runs (progress callback
    // mutation): the post-download recheck must catch it.
    const installSpy = update.install;
    update.download.mockImplementation(async () => {
      delete (update as unknown as Record<string, unknown>).install;
    });
    await expect(m.installUpdate(() => {})).rejects.toThrow('No update available');
    expect(update.download).toHaveBeenCalledTimes(1);
    expect(installSpy).not.toHaveBeenCalled();
    expect(invokeMock.mock.calls.some(([cmd]) => cmd === 'runtime_shutdown_for_update')).toBe(false);
    expect(m.availableUpdate()).toBeNull();
    expect(seen).toEqual(['1.1.0', null]);
    // Post-download close exactly once overall: the install finally's
    // deferred-close leg must not close it a second time.
    expect(update.close).toHaveBeenCalledTimes(1);
  });

  it('round-49 #95: install-time gates with THROWING method getters (pre + post download) — guarded reads refuse the same way, close exactly once each leg', async () => {
    // Pre-download: install getter turns hostile after check.
    {
      const m = await freshModule();
      const update = fakeUpdate();
      checkMock.mockResolvedValue(update);
      await m.checkForUpdate();
      Object.defineProperty(update, 'install', {
        configurable: true,
        get() { throw new Error('install getter exploded49'); },
      });
      await expect(m.installUpdate(() => {})).rejects.toThrow('No update available');
      expect(update.download).not.toHaveBeenCalled();
      expect(update.close).toHaveBeenCalledTimes(1);
    }
    // Post-download: download getter turns hostile during download
    // (the download mock itself replaces the property mid-flight).
    {
      const m = await freshModule();
      const update = fakeUpdate();
      checkMock.mockResolvedValue(update);
      await m.checkForUpdate();
      update.download.mockImplementation(async () => {
        Object.defineProperty(update, 'download', {
          configurable: true,
          get() { throw new Error('download getter exploded49'); },
        });
      });
      await expect(m.installUpdate(() => {})).rejects.toThrow('No update available');
      expect(update.install).not.toHaveBeenCalled();
      expect(invokeMock.mock.calls.some(([cmd]) => cmd === 'runtime_shutdown_for_update')).toBe(false);
      expect(update.close).toHaveBeenCalledTimes(1);
    }
  });
});

describe('round-52 #95/#96 updates legs', () => {
  it('round-52 #95: FALSY retry errors never mask the first error — retry rejecting with ""/0/false still throws the FIRST error; both falsy throws the generic fallback Error', async () => {
    for (const falsyRetry of ['', 0, false] as const) {
      vi.useFakeTimers();
      const m = await freshModule();
      const first = new Error(`first exploded52-${String(falsyRetry)}`);
      checkMock.mockReset();
      checkMock.mockRejectedValueOnce(first);
      checkMock.mockRejectedValueOnce(falsyRetry);
      invokeMock.mockResolvedValue('ok');
      const attempt = m.checkForUpdate();
      const assertion = expect(attempt).rejects.toBe(first);
      await vi.advanceTimersByTimeAsync(1500);
      await assertion;
      expect(checkMock).toHaveBeenCalledTimes(2); // initial + one retry, no more
      vi.useRealTimers();
    }
    // Both attempts falsy: the generic fallback Error surfaces.
    for (const [f1, f2] of [['', 0], ['', ''], [0, false]] as const) {
      vi.useFakeTimers();
      const m = await freshModule();
      checkMock.mockReset();
      checkMock.mockRejectedValueOnce(f1);
      checkMock.mockRejectedValueOnce(f2);
      invokeMock.mockResolvedValue('ok');
      const attempt = m.checkForUpdate();
      let caught: unknown;
      const settled = attempt.then(() => { caught = 'resolved'; }, (e: unknown) => { caught = e; });
      await vi.advanceTimersByTimeAsync(1500);
      await settled;
      expect(caught).toBeInstanceOf(Error);
      expect((caught as Error).message).toBe('Update check failed');
      vi.useRealTimers();
    }
  });

  it('round-52 #96: SAME-TICK double-Check sharing a REJECTION — two synchronous calls join one flight (initial+retry = 2 plugin checks total, not 4) and both reject with the same error; the next call re-checks', async () => {
    vi.useFakeTimers();
    try {
      const m = await freshModule();
      const boom = new Error('double-check exploded52');
      checkMock.mockRejectedValue(boom);
      invokeMock.mockResolvedValue('ok');
      const p1 = m.checkForUpdate();
      const p2 = m.checkForUpdate(); // same tick: no await between
      const a1 = expect(p1).rejects.toBe(boom);
      const a2 = expect(p2).rejects.toBe(boom);
      expect(checkMock).toHaveBeenCalledTimes(1);
      await vi.advanceTimersByTimeAsync(1500);
      await a1;
      await a2;
      expect(checkMock).toHaveBeenCalledTimes(2); // ONE retry for the shared flight
      // Slot cleared after settle: a fresh call checks again.
      checkMock.mockReset();
      checkMock.mockResolvedValueOnce(null);
      await expect(m.checkForUpdate()).resolves.toBeNull();
      expect(checkMock).toHaveBeenCalledTimes(1);
    } finally {
      vi.useRealTimers();
    }
  });

  it('round-52 #96: SAME-TICK double-Install — two synchronous installUpdate calls share one download/install/restart; only the FIRST progress callback fires; a progress-callback re-entry also joins the same flight', async () => {
    const m = await freshModule();
    const update = fakeUpdate();
    checkMock.mockResolvedValueOnce(update);
    await m.checkForUpdate();
    let releaseDownload!: () => void;
    const gate = new Promise<void>((resolve) => { releaseDownload = resolve; });
    const progress1 = vi.fn();
    const progress2 = vi.fn();
    let reentrant: Promise<void> | undefined;
    update.download.mockImplementation(async (cb: (e: unknown) => void) => {
      cb({ event: 'Started', data: { contentLength: 10 } });
      // Synchronous re-entry from inside the plugin progress callback:
      // the slot was reserved at installUpdate entry, so this joins.
      reentrant = m.installUpdate(progress2);
      cb({ event: 'Progress', data: { chunkLength: 4 } });
      await gate;
    });
    const i1 = m.installUpdate(progress1);
    const i2 = m.installUpdate(progress2); // same tick, before any await settles
    expect(i2).toBe(i1);
    releaseDownload();
    await i1;
    await i2;
    await reentrant;
    expect(update.download).toHaveBeenCalledTimes(1);
    expect(update.install).toHaveBeenCalledTimes(1);
    expect(progress1).toHaveBeenCalledWith(0, 10);
    expect(progress1).toHaveBeenCalledWith(4, 10);
    expect(progress2).not.toHaveBeenCalled(); // second caller's callback never wired
    expect(invokeMock.mock.calls.filter(([c]) => c === 'restart_app_after_update')).toHaveLength(1);
    expect(invokeMock.mock.calls.filter(([c]) => c === 'runtime_shutdown_for_update')).toHaveLength(1);
  });

  it('round-53 #95: methods REMOVED during download AND during shutdown — post-download removal aborts PRE-shutdown (pending dropped + notified null, closed exactly once, no restart); shutdown-window removal does NOT abort because the gate checks only the captured installFn (captured install still runs + restart follows)', async () => {
    // Phase A — install method deleted DURING the download (progress callback).
    {
      const m = await freshModule();
      const update = fakeUpdate();
      checkMock.mockResolvedValueOnce(update);
      await m.checkForUpdate();
      const heard: unknown[] = [];
      m.onUpdateChange((u) => heard.push(u?.version ?? null));
      update.download.mockImplementationOnce(async (cb: (e: unknown) => void) => {
        delete (update as unknown as Record<string, unknown>).install;
        cb({ event: 'Started', data: { contentLength: 10 } });
      });
      await expect(m.installUpdate(() => {})).rejects.toThrow('No update available');
      expect(update.install).toBeUndefined();
      expect(invokeMock.mock.calls.some(([c]) => c === 'runtime_shutdown_for_update')).toBe(false); // aborted PRE-shutdown
      expect(invokeMock.mock.calls.some(([c]) => c === 'restart_app_after_update')).toBe(false);
      expect(update.close).toHaveBeenCalledTimes(1);
      expect(m.availableUpdate()).toBeNull();
      expect(heard.at(-1)).toBeNull();
    }
    // Phase B — install method deleted while runtime_shutdown_for_update is in flight.
    // Round-53 capture-once semantics (prod): the post-shutdown gate checks
    // ONLY the captured installFn reference (typeof on the local, no fresh
    // getter reads), so a property deleted/replaced during the shutdown
    // await does NOT abort — the captured install still runs (with the
    // update as receiver) and the restart follows. A fresh both-method
    // re-read would spuriously fail on this install's already-used download.
    {
      const m = await freshModule();
      const update = fakeUpdate();
      checkMock.mockResolvedValueOnce(update);
      await m.checkForUpdate();
      let releaseShutdown!: () => void;
      const shutdownGate = new Promise<void>((resolve) => { releaseShutdown = resolve; });
      invokeMock.mockImplementation(async (cmd: string) => {
        if (cmd === 'runtime_shutdown_for_update') await shutdownGate;
      });
      const attempt = m.installUpdate(() => {});
      await vi.waitFor(() => expect(invokeMock.mock.calls.some(([c]) => c === 'runtime_shutdown_for_update')).toBe(true));
      const capturedInstall = update.install;
      delete (update as unknown as Record<string, unknown>).install; // removed DURING shutdown
      expect(update.install).toBeUndefined();
      releaseShutdown();
      await expect(attempt).resolves.toBeUndefined();
      expect(capturedInstall).toHaveBeenCalledTimes(1); // the CAPTURED reference ran despite the deletion
      expect(invokeMock.mock.calls.some(([c]) => c === 'restart_app_after_update')).toBe(true);
    }
  });

  it('round-53 #95: capture-once varying-getter/receiver legs — the download/install references captured at each gate are the ones invoked (later getter spellings never consulted), each with the UPDATE as receiver', async () => {
    const m = await freshModule();
    let installStarted = false;
    let downloadPhaseDone = false;
    let downloadReceiver: unknown;
    let installReceiver: unknown;
    const downloadA = vi.fn(function (this: unknown) { downloadReceiver = this; downloadPhaseDone = true; return Promise.resolve(); });
    const downloadB = vi.fn(async () => {});
    const installA = vi.fn(function (this: unknown) { installReceiver = this; return Promise.resolve(); });
    const installB = vi.fn(async () => {});
    let downloadReads = 0;
    let installReads = 0;
    const update: Record<string, unknown> = {
      version: '1.1.0',
      currentVersion: '1.0.0',
      date: '2025-01-02T00:00:00Z',
      body: 'Capture once95',
      close: vi.fn(async () => {}),
    };
    Object.defineProperty(update, 'download', {
      configurable: true,
      get() {
        if (!installStarted) return downloadA;
        downloadReads += 1;
        return downloadReads === 1 ? downloadA : downloadB;
      },
    });
    Object.defineProperty(update, 'install', {
      configurable: true,
      get() {
        if (!downloadPhaseDone) return installA;
        installReads += 1;
        return installReads === 1 ? installA : installB;
      },
    });
    checkMock.mockResolvedValueOnce(update);
    await m.checkForUpdate();
    installStarted = true;
    await m.installUpdate(() => {});
    // Gate read captured downloadA; every later read (post-download capture,
    // post-shutdown gate) saw downloadB — but B was never invoked.
    expect(downloadA).toHaveBeenCalledTimes(1);
    expect(downloadB).not.toHaveBeenCalled();
    expect(downloadReceiver).toBe(update);
    // Post-download capture read installA (first read after the download);
    // the post-shutdown gate then read installB — A is the one invoked.
    expect(installA).toHaveBeenCalledTimes(1);
    expect(installB).not.toHaveBeenCalled();
    expect(installReceiver).toBe(update);
    expect(invokeMock.mock.calls.some(([c]) => c === 'restart_app_after_update')).toBe(true);
  });

  it('round-55 #95: duplicate-null suppression — a check in flight while an install gate drops the pending update (already notified null) publishes NO second null when it resolves null; the ordinary recheck-to-null twin still notifies null exactly once', async () => {
    const m = await freshModule();
    const update = fakeUpdate();
    checkMock.mockResolvedValueOnce(update);
    await m.checkForUpdate(); // pending = update, listeners told [update]
    const heard: Array<string | null> = [];
    m.onUpdateChange((u) => heard.push(u?.version ?? null));
    // Arm a logger from now so we count only the gate/check notifications.
    heard.length = 0;
    // Start check #2 (gated): its snapshot captures previous = update.
    let releaseCheck!: (v: unknown) => void;
    const checkGate = new Promise<unknown>((resolve) => { releaseCheck = resolve; });
    checkMock.mockImplementationOnce(() => checkGate);
    const checking = m.checkForUpdate();
    // While check #2 is in flight, an install gate drops the pending
    // update (install method removed during download — the round-53
    // Phase A shape): pending clears and listeners are told null THEN.
    update.download.mockImplementationOnce(async (cb: (e: unknown) => void) => {
      delete (update as unknown as Record<string, unknown>).install;
      cb({ event: 'Started', data: { contentLength: 10 } });
    });
    await expect(m.installUpdate(() => {})).rejects.toThrow('No update available');
    expect(heard).toEqual([null]); // the gate's single null
    // Check #2 now resolves null: the publish tail must SUPPRESS the
    // duplicate null (previous non-null, last notified already null).
    releaseCheck(null);
    await expect(checking).resolves.toBeNull();
    expect(heard).toEqual([null]); // still exactly ONE null — no duplicate
    expect(m.availableUpdate()).toBeNull();
    // Ordinary recheck-to-null twin (fresh module): pending update, then a
    // plain check resolving null with NO install drop in between — the
    // null MUST be published exactly once.
    const m2 = await freshModule();
    const update2 = fakeUpdate();
    checkMock.mockResolvedValueOnce(update2);
    await m2.checkForUpdate();
    const heard2: Array<string | null> = [];
    m2.onUpdateChange((u) => heard2.push(u?.version ?? null));
    heard2.length = 0;
    checkMock.mockResolvedValueOnce(null);
    await expect(m2.checkForUpdate()).resolves.toBeNull();
    expect(heard2).toEqual([null]);
    expect(m2.availableUpdate()).toBeNull();
  });

  it('round-56 #95 replay asserts: a live pending update replays to a LATE subscriber exactly once (own clone — mutation cannot poison availableUpdate or a second replay); a notified null replays null; a fresh module replays NOTHING; throwing/rejecting replay listeners neither break subscribing nor later notifies', async () => {
    // Fresh module: no replay before any notify.
    const m = await freshModule();
    const early: Array<string | null> = [];
    m.onUpdateChange((u) => early.push(u?.version ?? null));
    expect(early).toEqual([]); // nothing to replay on a never-notified module
    const update = fakeUpdate();
    checkMock.mockResolvedValueOnce(update);
    await m.checkForUpdate();
    expect(early).toEqual(['1.1.0']);
    // Late subscriber: immediate replay of the live value, once.
    const late: Array<{ version: string }> = [];
    m.onUpdateChange((u) => { if (u) late.push(u); });
    expect(late).toHaveLength(1);
    expect(late[0]).toMatchObject({ version: '1.1.0' });
    // Clone isolation: mutating the replayed object poisons nothing.
    late[0].version = 'MUTATED56';
    expect(m.availableUpdate()?.version).toBe('1.1.0');
    const later: Array<string | null> = [];
    m.onUpdateChange((u) => later.push(u?.version ?? null));
    expect(later).toEqual(['1.1.0']); // second replay still pristine
    // Throwing + rejecting replay listeners: subscribing must not throw,
    // and the next notify still reaches healthy listeners.
    const rejecter = vi.fn(async () => { throw new Error('replay reject56'); });
    expect(() => m.onUpdateChange(() => { throw new Error('replay boom56'); })).not.toThrow();
    expect(() => m.onUpdateChange(rejecter)).not.toThrow();
    expect(rejecter).toHaveBeenCalledTimes(1); // the replay reached it (then swallowed)
    checkMock.mockResolvedValueOnce(null);
    await expect(m.checkForUpdate()).resolves.toBeNull();
    expect(early).toEqual(['1.1.0', null]);
    expect(later).toEqual(['1.1.0', null]);
    expect(rejecter).toHaveBeenCalledTimes(2); // still subscribed, rejection swallowed
    // Notified-null replay: a subscriber after the null lands replays null once.
    const afterNull: Array<string | null> = [];
    m.onUpdateChange((u) => afterNull.push(u?.version ?? null));
    expect(afterNull).toEqual([null]);
  });

  it('round-56 #95 notify supersession two-listener leg: listener 1 synchronously supersedes the outer notify (install gate drops pending → nested notify(null) reaches BOTH listeners) — the outer loop must STOP: listener 2 never receives the stale outer summary after the newer null', async () => {
    const m = await freshModule();
    const update = fakeUpdate();
    checkMock.mockResolvedValueOnce(update);
    const heard1: Array<string | null> = [];
    const heard2: Array<string | null> = [];
    let superseded = false;
    m.onUpdateChange((u) => {
      heard1.push(u?.version ?? null);
      if (u && !superseded) {
        superseded = true;
        // Synchronous supersession from inside listener 1's turn: remove
        // the install path so the gate drops pending + nested-notifies null.
        delete (update as unknown as Record<string, unknown>).install;
        void m.installUpdate(() => {}).catch(() => {});
      }
    });
    m.onUpdateChange((u) => heard2.push(u?.version ?? null));
    await m.checkForUpdate();
    // Outer notify(v1): L1 hears v1, supersedes (nested null to both);
    // the outer loop must not then deliver v1 to L2 after its null.
    expect(heard1).toEqual(['1.1.0', null]);
    expect(heard2).toEqual([null]); // NEVER the stale '1.1.0' after null
    expect(m.availableUpdate()).toBeNull();
    expect(update.close).toHaveBeenCalledTimes(1); // gate closed it exactly once
  });

  it('round-56 #95 publish-tail close()-reentrancy leg: replacing pending U1 with U2 closes U1 synchronously, and U1.close() reentrantly drops U2 via the install gate (pending=null + nested notify) — the publish tail must REVALIDATE: the check resolves the CURRENT null (never the stale U2 summary), listeners never hear U2, and both closes land exactly once', async () => {
    const m = await freshModule();
    const u1 = fakeUpdate();
    const u2 = fakeUpdate();
    (u2 as unknown as Record<string, unknown>).version = '2.2.0';
    // U1's close reentrantly removes U2's install + runs the gate.
    u1.close = vi.fn(async () => {
      delete (u2 as unknown as Record<string, unknown>).install;
      void m.installUpdate(() => {}).catch(() => {});
    });
    const heard: Array<string | null> = [];
    m.onUpdateChange((u) => heard.push(u?.version ?? null));
    checkMock.mockResolvedValueOnce(u1);
    await expect(m.checkForUpdate()).resolves.toMatchObject({ version: '1.1.0' });
    expect(heard).toEqual(['1.1.0']);
    heard.length = 0;
    checkMock.mockResolvedValueOnce(u2);
    // The second check lands U2, closes U1 (reentrant gate drops U2 +
    // nested-notifies null): publish-tail revalidation returns the
    // CURRENT pending (null), spending no U2 publish on U2's behalf.
    await expect(m.checkForUpdate()).resolves.toBeNull();
    expect(heard).toEqual([null]); // only the gate's null — never '2.2.0'
    expect(m.availableUpdate()).toBeNull();
    expect(u1.close).toHaveBeenCalledTimes(1);
    expect(u2.close).toHaveBeenCalledTimes(1); // exactly-once despite gate + tail paths
  });
});
