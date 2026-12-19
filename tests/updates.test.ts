// tests/updates.test.ts — signed auto-updater service over the Rust update commands.
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';

const invokeMock = vi.fn();
const getVersionMock = vi.fn(async () => '1.0.0');
type ProgressHandler = (e: { payload: { downloaded: number; total: number | null } }) => void;
let progressHandler: ProgressHandler | null = null;
const unlistenMock = vi.fn();

const messageMock = vi.fn(async (_text: string, _options?: unknown) => {});
vi.mock('@tauri-apps/plugin-dialog', () => ({
  message: (text: string, options?: unknown) => messageMock(text, options),
}));
vi.mock('@tauri-apps/api/core', () => ({ invoke: (...a: unknown[]) => invokeMock(...a) }));
vi.mock('@tauri-apps/api/app', () => ({ getVersion: () => getVersionMock() }));
vi.mock('@tauri-apps/api/event', () => ({
  listen: async (_name: string, cb: ProgressHandler) => {
    progressHandler = cb;
    return unlistenMock;
  },
}));

type UpdatesModule = typeof import('../src/services/updates');

async function freshModule(): Promise<UpdatesModule> {
  vi.resetModules();
  return import('../src/services/updates');
}

const UPDATE = {
  version: '1.1.0',
  currentVersion: '1.0.0',
  date: null,
  notes: 'Faster Liquid Glass transitions',
};
/** What `check_update_feed` answers. */
const FEED = { available: true, version: UPDATE.version, notes: UPDATE.notes };
const NO_UPDATE = { available: false, version: null, notes: null };

/** Routes `invoke` by command; `feed` answers `check_update_feed`. */
function backend(feed: () => unknown, install: () => unknown = async () => undefined) {
  invokeMock.mockImplementation(async (cmd: string) => {
    if (cmd === 'check_update_feed') return feed();
    if (cmd === 'install_native_update') return install();
    return undefined;
  });
}

beforeEach(() => {
  messageMock.mockClear();
  invokeMock.mockReset();
  unlistenMock.mockReset();
  progressHandler = null;
});
afterEach(() => {
  vi.useRealTimers();
});

describe('services/updates', () => {
  it('appVersion() proxies getVersion()', async () => {
    const m = await freshModule();
    await expect(m.appVersion()).resolves.toBe('1.0.0');
  });

  it('returns null and notifies listeners when no update is available', async () => {
    const m = await freshModule();
    backend(() => NO_UPDATE);
    const seen: unknown[] = [];
    m.onUpdateChange((u) => seen.push(u));
    await expect(m.checkForUpdate()).resolves.toBeNull();
    expect(invokeMock).toHaveBeenCalledWith('check_update_feed');
    expect(seen).toEqual([null]);
    expect(m.availableUpdate()).toBeNull();
  });

  it('keeps an available update and lets listeners unsubscribe', async () => {
    const m = await freshModule();
    backend(() => FEED);
    const listener = vi.fn();
    const off = m.onUpdateChange(listener);
    const info = await m.checkForUpdate();
    expect(info).toEqual(UPDATE);
    expect(listener).toHaveBeenCalledWith(info);
    off();
    await m.checkForUpdate();
    expect(listener).toHaveBeenCalledTimes(1);
  });

  it('retries once after a transient failure', async () => {
    vi.useFakeTimers();
    const m = await freshModule();
    let calls = 0;
    backend(() => {
      calls += 1;
      if (calls === 1) throw 'network';
      return FEED;
    });
    const p = m.checkForUpdate();
    await vi.advanceTimersByTimeAsync(1500);
    await expect(p).resolves.toMatchObject({ version: '1.1.0' });
    expect(calls).toBe(2);
    expect(invokeMock).not.toHaveBeenCalledWith('update_feed_status');
  });

  it('explains that a missing feed requires a release', async () => {
    vi.useFakeTimers();
    const m = await freshModule();
    invokeMock.mockImplementation(async (cmd: string) => {
      if (cmd === 'update_feed_status') return 'feed_not_found';
      throw 'boom';
    });
    const p = m.checkForUpdate();
    const assertion = expect(p).rejects.toThrow(
      'No update feed is available yet. In-app updates start when a release is published.',
    );
    await vi.advanceTimersByTimeAsync(1500);
    await assertion;
  });

  it('rethrows the original error when the feed is healthy', async () => {
    vi.useFakeTimers();
    const m = await freshModule();
    invokeMock.mockImplementation(async (cmd: string) => {
      if (cmd === 'update_feed_status') return 'ok';
      throw 'signature mismatch';
    });
    const p = m.checkForUpdate();
    const assertion = expect(p).rejects.toThrow('signature mismatch');
    await vi.advanceTimersByTimeAsync(1500);
    await assertion;
  });

  it('installUpdate() refuses when nothing is pending', async () => {
    const m = await freshModule();
    await expect(m.installUpdate(() => {})).rejects.toThrow('No update available');
  });

  it('installs in Rust and passes the download progress on', async () => {
    const m = await freshModule();
    backend(
      () => FEED,
      async () => {
        progressHandler?.({ payload: { downloaded: 100, total: 300 } });
        progressHandler?.({ payload: { downloaded: 300, total: 300 } });
      },
    );
    await m.checkForUpdate();
    const progress: Array<[number, number | null]> = [];
    await m.installUpdate((d, t) => progress.push([d, t]));
    expect(invokeMock).toHaveBeenCalledWith('install_native_update');
    expect(progress).toEqual([
      [100, 300],
      [300, 300],
    ]);
    expect(unlistenMock).toHaveBeenCalled();
  });

  it('relaunches (wallpapers come back) and reports the error when install fails', async () => {
    const m = await freshModule();
    backend(
      () => FEED,
      () => {
        throw { message: 'admin prompt cancelled', hostsStopped: true };
      },
    );
    await m.checkForUpdate();
    await expect(m.installUpdate(() => {})).rejects.toThrow('admin prompt cancelled');
    expect(messageMock).toHaveBeenCalledWith(
      expect.stringContaining('admin prompt cancelled'),
      expect.anything(),
    );
    expect(invokeMock).toHaveBeenCalledWith('restart_app_after_update');
  });

  it('does not relaunch when macOS could not put the previous app back', async () => {
    const m = await freshModule();
    backend(
      () => FEED,
      () => {
        throw {
          message:
            'failed to install the update and to restore the previous app, which was left at /tmp/x',
          hostsStopped: true,
        };
      },
    );
    await m.checkForUpdate();
    await expect(m.installUpdate(() => {})).rejects.toThrow('restore the previous app');
    expect(messageMock).toHaveBeenCalledWith(expect.stringContaining('/tmp/x'), expect.anything());
    expect(invokeMock).not.toHaveBeenCalledWith('restart_app_after_update');
  });

  it('keeps the wallpapers running when the download fails', async () => {
    const m = await freshModule();
    backend(
      () => FEED,
      () => {
        throw { message: 'network down', hostsStopped: false };
      },
    );
    await m.checkForUpdate();
    await expect(m.installUpdate(() => {})).rejects.toThrow('network down');
    expect(messageMock).not.toHaveBeenCalled();
    expect(invokeMock).not.toHaveBeenCalledWith('restart_app_after_update');
  });
});
