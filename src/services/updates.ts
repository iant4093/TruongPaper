// src/services/updates.ts
import { getVersion } from '@tauri-apps/api/app';
import { invoke } from '@tauri-apps/api/core';
import { message } from '@tauri-apps/plugin-dialog';
import { relaunch } from '@tauri-apps/plugin-process';
import { check, type Update } from '@tauri-apps/plugin-updater';

export interface AvailableUpdate {
  version: string;
  currentVersion: string;
  date: string | null;
  notes: string | null;
}

let pending: Update | null = null;
const listeners = new Set<(u: AvailableUpdate | null) => void>();

const summarize = (u: Update): AvailableUpdate => ({
  version: u.version,
  currentVersion: u.currentVersion,
  date: u.date ?? null,
  notes: u.body ?? null,
});

export const appVersion = () => getVersion();

export function availableUpdate(): AvailableUpdate | null {
  return pending ? summarize(pending) : null;
}

export function onUpdateChange(fn: (u: AvailableUpdate | null) => void) {
  listeners.add(fn);
  return () => listeners.delete(fn);
}

async function checkWithDiagnosis(): Promise<Update | null> {
  try {
    return await check({ timeout: 20000 });
  } catch (first) {
    await new Promise((r) => setTimeout(r, 1500));
    try {
      return await check({ timeout: 20000 });
    } catch (e) {
      const status = await invoke<string>('update_feed_status').catch(() => '');
      if (status === 'feed_not_found') {
        throw new Error('No update feed is available yet. In-app updates start when a release is published.');
      }
      if (status && status !== 'ok') throw new Error(`${status}. Try again in a few minutes.`);
      throw e ?? first;
    }
  }
}

export async function checkForUpdate(): Promise<AvailableUpdate | null> {
  pending = await checkWithDiagnosis();
  const info = availableUpdate();
  listeners.forEach((fn) => fn(info));
  return info;
}

export async function installUpdate(onProgress: (downloaded: number, total: number | null) => void) {
  if (!pending) throw new Error('No update available');
  let downloaded = 0;
  let total: number | null = null;
  // Download (and verify) first: a failed download must not leave the desktop without wallpapers.
  await pending.download((event) => {
    if (event.event === 'Started') total = event.data.contentLength ?? null;
    else if (event.event === 'Progress') downloaded += event.data.chunkLength;
    onProgress(downloaded, total);
  });
  // Detach the desktop wallpaper hosts before the installer replaces the executable.
  await invoke('runtime_shutdown_for_update').catch(() => {});
  try {
    await pending.install();
  } catch (error) {
    const text = error instanceof Error ? error.message : String(error);
    // macOS moved the old app away and could not put it back: there is nothing to relaunch,
    // and the message says where the app was kept.
    if (/restore the previous app/i.test(text)) {
      await message(`The update could not be installed: ${text}`, { title: 'Update failed', kind: 'error' }).catch(() => {});
      throw error;
    }
    // The wallpaper hosts are already shut down: say why, then restart so the desktop is not
    // left without wallpapers (for example when the macOS admin prompt was cancelled).
    // Relaunching exits this process, so the message has to come first.
    await message(`The update could not be installed: ${text}

TruongPaper will restart so your wallpapers come back.`, {
      title: 'Update failed',
      kind: 'error',
    }).catch(() => {});
    await relaunch().catch(() => {});
    throw error;
  }
  await relaunch();
}
