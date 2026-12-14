// Application wallpapers are programs: the backend refuses to run one until the user has
// trusted the current executable fingerprint (`application_is_trusted` /
// `application_fingerprint` / `application_set_trusted`). Views that apply an Application
// wallpaper directly call `ensureApplicationTrusted` first; it asks once, records trust
// through IPC bound to the fingerprint shown at the prompt, and reports whether the apply
// may proceed. IPC failures propagate so callers can toast them.
import { invoke } from '@tauri-apps/api/core';
import { confirmAction } from '../store/feedback';
import { rustTrim } from '../lib/format';
import type { WallpaperItem } from '../types/ipc';

/** Whether this Application wallpaper's current executable is already trusted.
 *  Boolean-exact (`=== true`): a truthy non-boolean resolution ("yes", 1, an
 *  object) is NOT trust — only the backend's literal `true` verdict may
 *  short-circuit the prompt, aligning with the store's trust doctrine. */
export async function isApplicationTrusted(wallpaperId: string): Promise<boolean> {
  return (await invoke<unknown>('application_is_trusted', { wallpaperId })) === true;
}

/** Current executable fingerprint (sha256 hex), or null when it cannot be read. */
async function currentFingerprint(wallpaperId: string): Promise<string | null> {
  try {
    const fingerprint = await invoke<string>('application_fingerprint', { wallpaperId });
    return typeof fingerprint === 'string' && rustTrim(fingerprint) ? fingerprint : null;
  } catch {
    return null;
  }
}

/** Fingerprints match only when the FULL captured fingerprint is identical — the
 *  executable path, every companion-library segment, and the exe `sha256:` segment
 *  together. Comparing bare hex alone would treat a swapped companion DLL (or a
 *  different executable path) at the same exe bytes as the reviewed program. The
 *  backend's `application_fingerprint` returns the full form and
 *  `application_set_trusted` binds consent to it atomically. */
function fingerprintMatches(captured: string, other: string): boolean {
  return rustTrim(captured) === rustTrim(other);
}

/** In-flight trust checks by wallpaper id: concurrent callers for the same wallpaper
 *  share one promise (one prompt), instead of racing duplicate prompts / trust
 *  writes. Entries are dropped as soon as the shared promise settles. */
const inFlightTrustByWallpaper = new Map<string, Promise<boolean>>();

async function ensureApplicationTrustedOnce(
  wallpaper: Pick<WallpaperItem, 'wallpaperId' | 'title' | 'type'>,
): Promise<boolean> {
  if (await isApplicationTrusted(wallpaper.wallpaperId)) return true;
  // Capture the fingerprint at prompt time: consent binds to exactly these bytes, and
  // `application_set_trusted` verifies atomically backend-side that they have not changed.
  const expectedFingerprint = await currentFingerprint(wallpaper.wallpaperId);
  if (!expectedFingerprint) {
    // Abort BEFORE prompting: consent cannot bind to bytes we could not read, so asking
    // first and failing afterwards would strand the user on a prompt that can never
    // succeed. The error propagates so callers can toast it (see the header comment).
    throw new Error(`Could not read the current executable fingerprint of “${wallpaper.title}” before prompting to trust it; refusing to ask.`);
  }
  const ok = await confirmAction(
    `Run “${wallpaper.title}”?`,
    'Trust and run',
    'This Application wallpaper is a program and runs with your account’s access to your files. '
      + 'Only trust it if you got it from a source you trust. You’ll be asked again if the program changes.',
  );
  if (!ok) return false;
  // Re-check right before recording trust: another window may have trusted meanwhile.
  // The shortcut only stands for the bytes the user reviewed: if the executable was
  // swapped after the prompt (and the new bytes trusted elsewhere), the current
  // fingerprint no longer matches the prompt-time one — refuse instead of running
  // bytes nobody reviewed in this prompt.
  if (await isApplicationTrusted(wallpaper.wallpaperId)) {
    const currentAtShortcut = await currentFingerprint(wallpaper.wallpaperId);
    if (currentAtShortcut && fingerprintMatches(expectedFingerprint, currentAtShortcut)) return true;
    if (currentAtShortcut) return false;
    // Fingerprint unreadable right now: fall through — `application_set_trusted`
    // verifies the prompt-time fingerprint atomically backend-side.
  }
  const returned = await invoke<unknown>('application_set_trusted', {
    wallpaperId: wallpaper.wallpaperId,
    expectedFingerprint,
  });
  // Re-verify the fingerprint that was trusted is still the prompt-time one: prefer a
  // fingerprint returned by the set call, else re-read the current fingerprint.
  if (typeof returned === 'string' && returned
    && !fingerprintMatches(expectedFingerprint, returned)) return false;
  const current = await currentFingerprint(wallpaper.wallpaperId);
  if (current && !fingerprintMatches(expectedFingerprint, current)) return false;
  return isApplicationTrusted(wallpaper.wallpaperId);
}

/**
 * True when the wallpaper may run: either it is not an Application, it is already trusted,
 * or the user just confirmed the trust prompt (recorded via IPC). False when declined.
 * Concurrent calls for the same wallpaper share the in-flight check/prompt.
 */
export function ensureApplicationTrusted(
  wallpaper: Pick<WallpaperItem, 'wallpaperId' | 'title' | 'type'>,
): Promise<boolean> {
  if (!(typeof wallpaper.type === 'string' && rustTrim(wallpaper.type).replace(/[A-Z]/g, (c) => c.toLowerCase()) === 'application')) return Promise.resolve(true);
  const existing = inFlightTrustByWallpaper.get(wallpaper.wallpaperId);
  if (existing) return existing;
  const run = ensureApplicationTrustedOnce(wallpaper);
  inFlightTrustByWallpaper.set(wallpaper.wallpaperId, run);
  const clear = () => {
    if (inFlightTrustByWallpaper.get(wallpaper.wallpaperId) === run) {
      inFlightTrustByWallpaper.delete(wallpaper.wallpaperId);
    }
  };
  void run.then(clear, clear);
  return run;
}
