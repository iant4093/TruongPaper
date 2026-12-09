// Verify that the packaged .NET host starts, without authenticating or contacting Steam.
// DepotDownloader 3.4.0 reports a controlled usage error when -app is omitted.
//
// Fail-closed digest gate (pins in depotdownloader-pins.mjs, shared with the
// bundler): nothing is executed until the sidecar that was bundled into
// src-tauri/bin/ matches its pinned extracted-executable SHA-256.
//  - Windows: the packaged .exe is a byte-for-byte copy (no signing rewrites
//    it), so the packaged file itself must match the pin exactly.
//  - macOS: Tauri ad-hoc signs the .app (`signingIdentity: "-"`), and codesign
//    legitimately rewrites a Mach-O signature — a re-signed copy hashes
//    differently from the pinned download (confirmed locally: `codesign
//    --force --sign -` changes the digest). So on macOS the pinned source
//    sidecar in src-tauri/bin/ is the provenance check, and the packaged copy
//    must additionally pass `codesign --verify`. If Tauri ever stops signing
//    the nested binary, the packaged hash will simply match the pin directly.
import { spawnSync } from 'node:child_process';
import { existsSync } from 'node:fs';
import { join, resolve } from 'node:path';
import { fileURLToPath } from 'node:url';
import { assertFileSha256, hostTargetTriple, pinForTarget, sha256File } from './depotdownloader-pins.mjs';

const root = resolve(fileURLToPath(new URL('..', import.meta.url)));
const isMac = process.platform === 'darwin';
const isWindows = process.platform === 'win32';
if (!isMac && !isWindows) {
  throw new Error(`[depotdownloader] Unsupported platform for packaged sidecar check: ${process.platform}`);
}
const target = process.env.TAURI_ENV_TARGET_TRIPLE || hostTargetTriple();
const pin = pinForTarget(target); // throws on unknown target — fail closed

const binary = isMac
  ? join(root, 'src-tauri/target/release/bundle/macos/TruongPaper.app/Contents/MacOS/DepotDownloader')
  : join(root, 'src-tauri/target/release/DepotDownloader.exe');
if (!existsSync(binary)) throw new Error(`Bundled downloader is missing: ${binary}`);

// 1. Provenance: the sidecar source that Tauri copied into the bundle must
//    match the pinned extracted-executable digest.
const sourceBinary = join(root, 'src-tauri', 'bin', `DepotDownloader-${target}${isWindows ? '.exe' : ''}`);
if (!existsSync(sourceBinary)) {
  throw new Error(`[depotdownloader] Bundled sidecar source is missing: ${sourceBinary} (run: npm run bundle:depotdownloader)`);
}
assertFileSha256(sourceBinary, pin.exeSha256, 'bundled DepotDownloader sidecar source');

// 2. Packaged copy: exact digest where the copy is byte-for-byte (Windows);
//    on macOS accept either the exact digest or a validly signed copy of the
//    verified source (see header note on ad-hoc re-signing).
const packagedDigest = sha256File(binary);
if (packagedDigest !== pin.exeSha256) {
  if (isWindows) {
    assertFileSha256(binary, pin.exeSha256, 'packaged DepotDownloader executable'); // throws with details
  }
  const codesign = spawnSync('codesign', ['--verify', '--strict', binary], { encoding: 'utf8' });
  if (codesign.status !== 0) {
    throw new Error(
      `[depotdownloader] Packaged downloader digest mismatch (expected ${pin.exeSha256}, got ${packagedDigest}) ` +
        `and codesign verification failed: ${(codesign.stderr ?? '').trim() || codesign.error?.message || 'unknown error'}`,
    );
  }
  console.warn(
    `[depotdownloader] Packaged macOS downloader digest ${packagedDigest} differs from the pinned download ` +
      `${pin.exeSha256} (expected after ad-hoc signing); source sidecar verified and codesign --verify passed.`,
  );
}

// Only now — after every digest gate above — may the binary be executed.
const result = spawnSync(binary, ['-help'], { encoding: 'utf8', timeout: 20000 });
const output = `${result.stdout ?? ''}\n${result.stderr ?? ''}`;
if (result.status !== 1 || !output.includes('Error: -app not specified!')) {
  throw new Error(`Bundled downloader failed its startup check (exit ${result.status}, signal ${result.signal}): ${result.error?.message ?? output.slice(0, 1000)}`);
}
console.log('Bundled DepotDownloader started and returned the expected usage error.');
