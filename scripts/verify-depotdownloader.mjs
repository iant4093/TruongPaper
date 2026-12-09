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
//    --force --sign -` changes the digest), and the CodeDirectory CDHash is
//    no use as a binding either: the ad-hoc Identifier is path-derived, so
//    re-signing under a different name changes the CDHash even when every
//    code page is identical. So on macOS the packaged copy must instead
//    (1) match the pinned source byte-for-byte outside its signature —
//    `machoCodeHash` below hashes the whole image with the signature blob
//    truncated and the fields codesign must rewrite (the LC_CODE_SIGNATURE
//    load command and the __LINKEDIT segment sizing) zeroed — and
//    (2) pass `codesign --verify --strict`. Both the verified source and the
//    packaged copy must satisfy machoCodeHash, and a signed image's
//    signature must end exactly at EOF (no trailing bytes can hide there).
//    Verified locally against the pinned aarch64 binary: a copy re-signed
//    with `codesign --force --sign -` keeps an identical machoCodeHash,
//    and flipping any pre-signature byte changes it.
//    Residual: ad-hoc signatures are self-asserted, so `codesign --verify`
//    only proves the packaged signature is internally consistent; the
//    binding to the pinned release rests on (1) plus the pinned source
//    digest in (0). If Tauri ever stops signing the nested binary, the
//    packaged hash will simply match the pin directly.
//
// Packaged location: release.mjs passes TRUONGPAPER_PACKAGED_RELEASE_DIR
// (derived from its validated --target, matching where Tauri writes
// cross-target builds). Without it, a TAURI_ENV_TARGET_TRIPLE set by the
// Tauri CLI selects target/<triple>/release, and a bare run after a native
// build uses target/release — never a guessed directory mixed with a pin
// from a different triple.
import { spawnSync } from 'node:child_process';
import { existsSync, readFileSync } from 'node:fs';
import { join, resolve } from 'node:path';
import { fileURLToPath } from 'node:url';
import { assertFileSha256, hostTargetTriple, pinForTarget, sha256Bytes, sha256File } from './depotdownloader-pins.mjs';

const root = resolve(fileURLToPath(new URL('..', import.meta.url)));
const isMac = process.platform === 'darwin';
const isWindows = process.platform === 'win32';
if (!isMac && !isWindows) {
  throw new Error(`[depotdownloader] Unsupported platform for packaged sidecar check: ${process.platform}`);
}
const envTriple = process.env.TAURI_ENV_TARGET_TRIPLE || undefined;
const target = envTriple ?? hostTargetTriple();
const pin = pinForTarget(target); // throws on unknown target — fail closed

const packagedReleaseDir = process.env.TRUONGPAPER_PACKAGED_RELEASE_DIR
  ? resolve(process.env.TRUONGPAPER_PACKAGED_RELEASE_DIR)
  : envTriple
    ? join(root, 'src-tauri', 'target', envTriple, 'release')
    : join(root, 'src-tauri', 'target', 'release');
const binary = isMac
  ? join(packagedReleaseDir, 'bundle', 'macos', 'TruongPaper.app', 'Contents', 'MacOS', 'DepotDownloader')
  : join(packagedReleaseDir, 'DepotDownloader.exe');
if (!existsSync(binary)) throw new Error(`Bundled downloader is missing: ${binary}`);

// 1. Provenance: the sidecar source that Tauri copied into the bundle must
//    match the pinned extracted-executable digest.
const sourceBinary = join(root, 'src-tauri', 'bin', `DepotDownloader-${target}${isWindows ? '.exe' : ''}`);
if (!existsSync(sourceBinary)) {
  throw new Error(`[depotdownloader] Bundled sidecar source is missing: ${sourceBinary} (run: npm run bundle:depotdownloader)`);
}
assertFileSha256(sourceBinary, pin.exeSha256, 'bundled DepotDownloader sidecar source');

/**
 * SHA-256 of a thin 64-bit Mach-O image with everything `codesign` rewrites
 * when re-signing removed: the signature blob is truncated, the
 * LC_CODE_SIGNATURE payload and the __LINKEDIT segment_command_64 sizing
 * fields (vmaddr/vmsize/fileoff/filesize) are zeroed, and any
 * LC_DYLIB_CODE_SIGN_DRS blob is zeroed. Two images that differ only by an
 * ad-hoc re-sign therefore hash equally; any other byte change differs.
 * Throws (fail closed) on anything that is not a well-formed thin/fat
 * 64-bit Mach-O, or a signature that does not end exactly at EOF.
 * @param {Buffer} bytes
 * @returns {string} hex SHA-256
 */
function machoThinHash(bytes) {
  const fail = (/** @type {string} */ why) => {
    throw new Error(`[depotdownloader] Cannot bind packaged Mach-O to the pinned source: ${why}. Refusing to execute it.`);
  };
  if (bytes.length < 32 || bytes.readUInt32LE(0) !== 0xfeedfacf) fail('not a thin 64-bit Mach-O image');
  const ncmds = bytes.readUInt32LE(16);
  const sizeofcmds = bytes.readUInt32LE(20);
  if (32 + sizeofcmds > bytes.length) fail('truncated load commands');
  const copy = Buffer.from(bytes);
  /** @type {{ off: number, size: number } | null} */
  let signature = null;
  let offset = 32;
  for (let i = 0; i < ncmds; i += 1) {
    if (offset + 8 > 32 + sizeofcmds) fail('load command overruns the header');
    const cmd = copy.readUInt32LE(offset);
    const cmdsize = copy.readUInt32LE(offset + 4);
    if (cmdsize < 8 || offset + cmdsize > 32 + sizeofcmds) fail('malformed load command size');
    if (cmd === 0x19) { // LC_SEGMENT_64
      const segname = copy.subarray(offset + 8, offset + 24).toString('latin1').split('\0')[0];
      if (segname === '__LINKEDIT') copy.fill(0, offset + 24, offset + 56);
    } else if (cmd === 0x1d) { // LC_CODE_SIGNATURE {dataoff, datasize}
      signature = { off: copy.readUInt32LE(offset + 8), size: copy.readUInt32LE(offset + 12) };
      copy.fill(0, offset + 8, offset + 16);
    } else if (cmd === 0x2b) { // LC_DYLIB_CODE_SIGN_DRS {dataoff, datasize}
      const drsOff = copy.readUInt32LE(offset + 8);
      const drsSize = copy.readUInt32LE(offset + 12);
      copy.fill(0, offset + 8, offset + 16);
      if (drsOff + drsSize <= copy.length) copy.fill(0, drsOff, drsOff + drsSize);
    }
    offset += cmdsize;
  }
  if (signature) {
    if (signature.off + signature.size !== bytes.length) {
      fail(`signature ends at ${signature.off + signature.size}, file is ${bytes.length} bytes (trailing data?)`);
    }
    return sha256Bytes(copy.subarray(0, signature.off));
  }
  return sha256Bytes(copy);
}

/**
 * machoThinHash for thin images; fat images hash each slice (in file
 * order) and then the concatenation of the slice digests.
 * @param {Buffer} bytes
 * @returns {string} hex SHA-256
 */
function machoCodeHash(bytes) {
  if (bytes.length >= 8 && bytes[0] === 0xca && bytes[1] === 0xfe && bytes[2] === 0xba && bytes[3] === 0xbe) {
    const count = bytes.readUInt32BE(4);
    const digests = [];
    for (let i = 0; i < count; i += 1) {
      const at = 8 + i * 20;
      if (at + 20 > bytes.length) throw new Error('[depotdownloader] Cannot bind packaged Mach-O: truncated fat header. Refusing to execute it.');
      const sliceOff = bytes.readUInt32BE(at + 8);
      const sliceSize = bytes.readUInt32BE(at + 12);
      if (sliceOff + sliceSize > bytes.length) throw new Error('[depotdownloader] Cannot bind packaged Mach-O: fat slice overruns the file. Refusing to execute it.');
      digests.push(machoThinHash(bytes.subarray(sliceOff, sliceOff + sliceSize)));
    }
    return sha256Bytes(Buffer.from(digests.join(''), 'utf8'));
  }
  return machoThinHash(bytes);
}

// 2. Packaged copy: exact digest where the copy is byte-for-byte (Windows);
//    on macOS the packaged bytes must bind to the verified source (see the
//    header note) on top of a strict codesign verification.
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
  const packagedCodeHash = machoCodeHash(readFileSync(binary));
  const sourceCodeHash = machoCodeHash(readFileSync(sourceBinary));
  if (packagedCodeHash !== sourceCodeHash) {
    throw new Error(
      `[depotdownloader] Packaged downloader code differs from the pinned source ` +
        `(packaged Mach-O hash ${packagedCodeHash}, source Mach-O hash ${sourceCodeHash}, ` +
        `packaged digest ${packagedDigest}, pin ${pin.exeSha256}). Refusing to execute it.`,
    );
  }
  console.warn(
    `[depotdownloader] Packaged macOS downloader digest ${packagedDigest} differs from the pinned download ` +
      `${pin.exeSha256} (expected after ad-hoc signing); packaged code hash matches the verified source ` +
      `and codesign --verify passed.`,
  );
}

// Only now — after every digest gate above — may the binary be executed.
const result = spawnSync(binary, ['-help'], { encoding: 'utf8', timeout: 20000 });
const output = `${result.stdout ?? ''}\n${result.stderr ?? ''}`;
if (result.status !== 1 || !output.includes('Error: -app not specified!')) {
  throw new Error(`Bundled downloader failed its startup check (exit ${result.status}, signal ${result.signal}): ${result.error?.message ?? output.slice(0, 1000)}`);
}
console.log('Bundled DepotDownloader started and returned the expected usage error.');
