// src/services/updates.ts
// Signed updates run in Rust (`check_update_feed`, `install_native_update`): the Studio window
// holds no updater or process plugin permission.
import { getVersion } from '@tauri-apps/api/app';
import { invoke } from '@tauri-apps/api/core';
import { listen } from '@tauri-apps/api/event';
import { message } from '@tauri-apps/plugin-dialog';

export interface AvailableUpdate {
  version: string;
  currentVersion: string;
  date: string | null;
  notes: string | null;
}

interface InstallError {
  message: string;
  hostsStopped: boolean;
}

interface UpdateProgress {
  downloaded: number;
  total: number | null;
}

let pending: AvailableUpdate | null = null;
const listeners = new Set<(u: AvailableUpdate | null) => void>();

export const appVersion = () => getVersion();

export function availableUpdate(): AvailableUpdate | null {
  return pending;
}

export function onUpdateChange(fn: (u: AvailableUpdate | null) => void) {
  listeners.add(fn);
  return () => listeners.delete(fn);
}

interface UpdateFeedStatus {
  available: boolean;
  version: string | null;
  notes: string | null;
}

/** The shared `check_update_feed` answers instead of failing; a failed check is thrown here. */
async function checkFeed(): Promise<AvailableUpdate | null> {
  const feed = await invoke<UpdateFeedStatus>('check_update_feed');
  if (feed.available && feed.version) {
    return {
      version: feed.version,
      currentVersion: await appVersion(),
      date: null,
      notes: feed.notes,
    };
  }
  if (feed.notes) throw new Error(feed.notes);
  return null;
}

async function checkWithDiagnosis(): Promise<AvailableUpdate | null> {
  try {
    return await checkFeed();
  } catch (first) {
    await new Promise((r) => setTimeout(r, 1500));
    try {
      return await checkFeed();
    } catch (e) {
      const status = await invoke<string>('update_feed_status').catch(() => '');
      if (status === 'feed_not_found') {
        throw new Error(
          'No update feed is available yet. In-app updates start when a release is published.',
          {
            cause: e,
          },
        );
      }
      if (status && status !== 'ok') {
        throw new Error(`${status}. Try again in a few minutes.`, { cause: e });
      }
      throw toError(e ?? first);
    }
  }
}

function toError(e: unknown): Error {
  if (e instanceof Error) return e;
  if (e && typeof e === 'object' && 'message' in e)
    return new Error(String((e as InstallError).message));
  return new Error(String(e));
}

export async function checkForUpdate(): Promise<AvailableUpdate | null> {
  pending = (await checkWithDiagnosis()) ?? null;
  listeners.forEach((fn) => fn(pending));
  return pending;
}

export async function installUpdate(
  onProgress: (downloaded: number, total: number | null) => void,
) {
  if (!pending) throw new Error('No update available');
  const stop = await listen<UpdateProgress>('desktop-update-progress', (event) =>
    onProgress(event.payload.downloaded, event.payload.total ?? null),
  ).catch(() => undefined);
  try {
    // Rust downloads and verifies first, then detaches the wallpaper hosts, installs and restarts.
    await invoke('install_native_update');
  } catch (raw) {
    const error = toError(raw);
    const hostsStopped = Boolean(
      raw && typeof raw === 'object' && (raw as InstallError).hostsStopped,
    );
    if (!hostsStopped) throw error;
    // macOS moved the old app away and could not put it back: there is nothing to relaunch,
    // and the message says where the app was kept.
    if (/restore the previous app/i.test(error.message)) {
      await message(`The update could not be installed: ${error.message}`, {
        title: 'Update failed',
        kind: 'error',
      }).catch(() => {});
      throw error;
    }
    // The wallpaper hosts are already shut down: say why, then restart so the desktop is not
    // left without wallpapers (for example when the macOS admin prompt was cancelled).
    // Relaunching exits this process, so the message has to come first.
    await message(
      `The update could not be installed: ${error.message}

TruongPaper will restart so your wallpapers come back.`,
      {
        title: 'Update failed',
        kind: 'error',
      },
    ).catch(() => {});
    await invoke('restart_app_after_update').catch(() => {});
    throw error;
  } finally {
    stop?.();
  }
}
