// scripts/depotdownloader-pins.mjs
// Single source of truth for the pinned DepotDownloader v3.4.0 sidecar digests,
// shared by bundle-depotdownloader.mjs (download/extract) and
// verify-depotdownloader.mjs (packaged-binary startup check).
//
// Provenance: `zipSha256` values were already pinned in bundle-depotdownloader.mjs.
// Each `exeSha256` was computed locally by extracting the executable from a zip
// whose digest matched its pin (the extracted binary was never executed for this),
// then cross-checked: the aarch64-apple-darwin result (e5588dff...) matches the
// independently observed digest of the already-bundled sidecar in src-tauri/bin/.
// Both digests are verified, fail-closed, before the binary is ever executed or
// copied into the bundle.
import { createHash } from 'node:crypto';
import { readFileSync } from 'node:fs';

export const DEPOTDOWNLOADER_VERSION = '3.4.0';

/**
 * SHA-256 of the GPLv2 LICENSE text at the pinned DepotDownloader tag
 * (raw.githubusercontent.com/SteamRE/DepotDownloader/DepotDownloader_3.4.0/LICENSE).
 * The bundler verifies the bundled copy against this digest instead of
 * accepting any non-empty file as the license.
 */
export const DEPOTDOWNLOADER_LICENSE_SHA256 = '8177f97513213526df2cf6184d8ff986c675afb514d4e68a404010521b880643';

/**
 * @typedef {object} DepotDownloaderPin
 * @property {string} zipName
 * @property {string} zipSha256
 * @property {string} exeName
 * @property {string} exeSha256
 */

/** @type {Record<string, DepotDownloaderPin>} */
export const ASSETS_BY_TARGET = {
  'aarch64-apple-darwin': {
    zipName: 'DepotDownloader-macos-arm64.zip',
    zipSha256: '60e80c7c496f3f9a079cd3c62036b35d088c27bc0149baf38f009eb57a52f6a5',
    exeName: 'DepotDownloader',
    exeSha256: 'e5588dff802b7395b22b308ee796dd57bacbbbb2decddb12fd94101cb4f40fa5',
  },
  'x86_64-apple-darwin': {
    zipName: 'DepotDownloader-macos-x64.zip',
    zipSha256: '3214b689564d73e9342a8a4aef693de6ad3d293801b0f300a4466f60ec75befb',
    exeName: 'DepotDownloader',
    exeSha256: '8433ea659f93fffb3c0da3400c2fd71393238db35d7780cf5a449fe8b8b10dba',
  },
  'x86_64-pc-windows-msvc': {
    zipName: 'DepotDownloader-windows-x64.zip',
    zipSha256: '41c9e9f0df54b3ad02e67a11726756e5c73283bd7c2e1b04acfa5ae4c2ed3767',
    exeName: 'DepotDownloader.exe',
    exeSha256: '6281279efce8f1e20db9532a58e42382f81afb9e3827a8b965ffcb43fbe4531f',
  },
  'aarch64-pc-windows-msvc': {
    zipName: 'DepotDownloader-windows-arm64.zip',
    zipSha256: '1449ba47775e9974036e615bedf00d72bef747cc5b93a78048ed4e0b2c63b2b3',
    exeName: 'DepotDownloader.exe',
    exeSha256: 'bf0e67c0f2645cc359574b343b8971508aa40680b19a12aa1b837f25653b5d39',
  },
};

/**
 * Target triple for the host platform/arch, or null when unsupported.
 * @param {string} [platform]
 * @param {string} [arch]
 * @returns {string | null}
 */
export function hostTargetTriple(platform = process.platform, arch = process.arch) {
  if (platform === 'darwin' && arch === 'arm64') return 'aarch64-apple-darwin';
  if (platform === 'darwin' && arch === 'x64') return 'x86_64-apple-darwin';
  if (platform === 'win32' && arch === 'x64') return 'x86_64-pc-windows-msvc';
  if (platform === 'win32' && arch === 'arm64') return 'aarch64-pc-windows-msvc';
  return null;
}

/**
 * Assert `target` is a pinned target and return its asset entry. Throws otherwise.
 * @param {string | null | undefined} target
 * @returns {DepotDownloaderPin}
 */
export function pinForTarget(target) {
  // Object.hasOwn, not a truthiness read: 'constructor'/'__proto__'/'toString'
  // would otherwise resolve through Object.prototype and pass as a pinned target.
  const pin = target && Object.hasOwn(ASSETS_BY_TARGET, target) ? ASSETS_BY_TARGET[target] : undefined;
  if (!pin) {
    throw new Error(
      `DepotDownloader sidecar is not configured for target: ${target ?? '(unknown)'} ` +
        `(configured: ${Object.keys(ASSETS_BY_TARGET).join(', ')})`,
    );
  }
  return pin;
}

/** @param {Buffer | Uint8Array} bytes @returns {string} */
export function sha256Bytes(bytes) {
  return createHash('sha256').update(bytes).digest('hex');
}

/** @param {string} path @returns {string} */
export function sha256File(path) {
  return sha256Bytes(readFileSync(path));
}

/**
 * Fail closed unless the file at `path` hashes to `expectedSha256`.
 * Returns the observed digest. Throws with both digests on mismatch.
 * @param {string} path
 * @param {string} expectedSha256
 * @param {string} label
 * @returns {string}
 */
export function assertFileSha256(path, expectedSha256, label) {
  let observed;
  try {
    observed = sha256File(path);
  } catch (err) {
    throw new Error(`[depotdownloader] Cannot read ${label} at ${path}: ${err instanceof Error ? err.message : String(err)}`);
  }
  if (observed !== expectedSha256) {
    throw new Error(
      `[depotdownloader] SHA-256 mismatch for ${label} (${path}):\n` +
        `  expected ${expectedSha256}\n  got      ${observed}\n` +
        'Refusing to use or execute this binary. Delete the file and re-run the bundler.',
    );
  }
  return observed;
}
