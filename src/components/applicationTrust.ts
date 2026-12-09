// Application wallpapers are programs: the backend refuses to run one until the user has
// trusted the current executable fingerprint (`application_is_trusted` /
// `application_set_trusted`). Views that apply an Application wallpaper directly call
// `ensureApplicationTrusted` first; it asks once, records trust through IPC, and reports
// whether the apply may proceed. IPC failures propagate so callers can toast them.
import { invoke } from '@tauri-apps/api/core';
import { confirmAction } from '../store/feedback';
import type { WallpaperItem } from '../types/ipc';

/** Whether this Application wallpaper's current executable is already trusted. */
export async function isApplicationTrusted(wallpaperId: string): Promise<boolean> {
  return invoke<boolean>('application_is_trusted', { wallpaperId });
}

/**
 * True when the wallpaper may run: either it is not an Application, it is already trusted,
 * or the user just confirmed the trust prompt (recorded via IPC). False when declined.
 */
export async function ensureApplicationTrusted(
  wallpaper: Pick<WallpaperItem, 'wallpaperId' | 'title' | 'type'>,
): Promise<boolean> {
  if (wallpaper.type !== 'application') return true;
  if (await isApplicationTrusted(wallpaper.wallpaperId)) return true;
  const ok = await confirmAction(
    `Run “${wallpaper.title}”?`,
    'Trust and run',
    'This Application wallpaper is a program and runs with your account’s access to your files. '
      + 'Only trust it if you got it from a source you trust. You’ll be asked again if the program changes.',
  );
  if (!ok) return false;
  // Consent is bound to the executable's current fingerprint, so never act on the
  // pre-prompt answer alone: recheck right before recording trust (another window may
  // have trusted meanwhile, or the program may have changed during the prompt), and
  // verify afterwards that the recorded fingerprint is still the current one.
  if (await isApplicationTrusted(wallpaper.wallpaperId)) return true;
  await invoke('application_set_trusted', { wallpaperId: wallpaper.wallpaperId });
  return isApplicationTrusted(wallpaper.wallpaperId);
}
