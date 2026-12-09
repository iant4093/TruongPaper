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
//    truncated (its entitlements blobs still contribute, see below) and the
//    fields codesign must rewrite (the LC_CODE_SIGNATURE load command and
//    the __LINKEDIT segment sizing) zeroed — but only after those fields
//    are validated against the image's own segment layout and the
//    signature blob's offset, so tampering hidden in them fails closed — and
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
 * when re-signing removed: the signature blob is truncated (except its
 * entitlements blobs, which still contribute to the hash), the
 * LC_CODE_SIGNATURE payload and the __LINKEDIT segment_command_64 sizing
 * fields (vmaddr/vmsize/fileoff/filesize) are zeroed, and any
 * LC_DYLIB_CODE_SIGN_DRS blob is zeroed. Two images that differ only by an
 * ad-hoc re-sign therefore hash equally; any other byte change differs.
 * The zeroed fields are validated first (fail closed): __LINKEDIT must be
 * page-congruent (vmaddr vs fileoff), hold at least its file contents in
 * memory (vmsize >= filesize), contain the signature blob, and end exactly
 * at EOF on a signed image; no other segment may run into the signature
 * or past __LINKEDIT. Throws on anything that is not a well-formed thin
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
  /** @type {{ name: string, vmaddr: number, vmsize: number, fileoff: number, filesize: number } | null} */
  let linkedit = null;
  /** @type {Array<{ name: string, fileoff: number, filesize: number }>} */
  const segments = [];
  let offset = 32;
  for (let i = 0; i < ncmds; i += 1) {
    if (offset + 8 > 32 + sizeofcmds) fail('load command overruns the header');
    const cmd = copy.readUInt32LE(offset);
    const cmdsize = copy.readUInt32LE(offset + 4);
    if (cmdsize < 8 || offset + cmdsize > 32 + sizeofcmds) fail('malformed load command size');
    if (cmd === 0x19) { // LC_SEGMENT_64
      const segname = copy.subarray(offset + 8, offset + 24).toString('latin1').split('\0')[0];
      if (cmdsize < 72) fail(`LC_SEGMENT_64 ${segname || '(unnamed)'} is too small for its sizing fields`);
      const seg = {
        name: segname,
        vmaddr: Number(copy.readBigUInt64LE(offset + 24)),
        vmsize: Number(copy.readBigUInt64LE(offset + 32)),
        fileoff: Number(copy.readBigUInt64LE(offset + 40)),
        filesize: Number(copy.readBigUInt64LE(offset + 48)),
      };
      segments.push(seg);
      if (segname === '__LINKEDIT') {
        if (linkedit) fail('duplicate __LINKEDIT segment');
        linkedit = seg;
        copy.fill(0, offset + 24, offset + 56);
      }
    } else if (cmd === 0x1d) { // LC_CODE_SIGNATURE {dataoff, datasize}
      if (signature) fail('duplicate LC_CODE_SIGNATURE');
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
  // Validate the segment layout the zeroing below would otherwise hide:
  // codesign legitimately changes LINKEDIT sizing when the signature size
  // changes, but on each image those fields must still describe that image.
  if (linkedit) {
    if (linkedit.vmsize < linkedit.filesize) {
      fail(`__LINKEDIT vmsize ${linkedit.vmsize} is smaller than its filesize ${linkedit.filesize}`);
    }
    if (((linkedit.vmaddr - linkedit.fileoff) % 0x1000) !== 0) {
      fail(`__LINKEDIT vmaddr ${linkedit.vmaddr} is not page-congruent with fileoff ${linkedit.fileoff}`);
    }
    if (linkedit.fileoff + linkedit.filesize > bytes.length) {
      fail(`__LINKEDIT ends at ${linkedit.fileoff + linkedit.filesize}, past the ${bytes.length}-byte file`);
    }
    if (signature) {
      if (linkedit.fileoff > signature.off) {
        fail(`signature starts at ${signature.off}, before __LINKEDIT (fileoff ${linkedit.fileoff})`);
      }
      if (linkedit.fileoff + linkedit.filesize !== bytes.length) {
        fail(`__LINKEDIT ends at ${linkedit.fileoff + linkedit.filesize}, file is ${bytes.length} bytes (signature must end the segment at EOF)`);
      }
    }
  } else if (signature) {
    fail('signed image without a __LINKEDIT segment to hold the signature');
  }
  for (const seg of segments) {
    if (seg.name === '__LINKEDIT' || seg.filesize === 0) continue;
    if (seg.fileoff + seg.filesize > bytes.length) {
      fail(`segment ${seg.name} ends at ${seg.fileoff + seg.filesize}, past the ${bytes.length}-byte file`);
    }
    if (signature && seg.fileoff + seg.filesize > signature.off) {
      fail(`segment ${seg.name} runs into the signature blob at ${signature.off}`);
    }
    if (linkedit && seg.fileoff + seg.filesize > linkedit.fileoff) {
      fail(`segment ${seg.name} runs into __LINKEDIT at ${linkedit.fileoff}`);
    }
  }
  if (signature) {
    if (signature.off + signature.size !== bytes.length) {
      fail(`signature ends at ${signature.off + signature.size}, file is ${bytes.length} bytes (trailing data?)`);
    }
    // The entitlements stay bound to the pinned source: truncating the
    // signature must not let a re-signed copy swap them unnoticed.
    return sha256Bytes(Buffer.concat([copy.subarray(0, signature.off), ...signatureEntitlementBlobs(bytes, signature, fail)]));
  }
  return sha256Bytes(copy);
}

/**
 * The entitlements blobs (CSSLOT_ENTITLEMENTS = 5 and its DER form = 7) of
 * an embedded-signature SuperBlob, in slot order. A signature that is not
 * a SuperBlob has no entitlements slot to bind and contributes nothing; a
 * malformed SuperBlob fails closed via `fail`.
 * @param {Buffer} bytes
 * @param {{ off: number, size: number }} signature
 * @param {(why: string) => never} fail
 * @returns {Buffer[]}
 */
function signatureEntitlementBlobs(bytes, signature, fail) {
  const { off: start, size } = signature;
  if (size < 12 || bytes.readUInt32BE(start) !== 0xfade0cc0) return []; // CSMAGIC_EMBEDDED_SIGNATURE
  const length = bytes.readUInt32BE(start + 4);
  const count = bytes.readUInt32BE(start + 8);
  if (length < 12 || length > size) fail(`signature SuperBlob length ${length} does not fit LC_CODE_SIGNATURE size ${size}`);
  // Note: bytes between the SuperBlob end and the LC_CODE_SIGNATURE end are
  // padding codesign sizes itself (zero in the pinned .NET binary, a few
  // bytes in an ad-hoc re-sign) and stay outside the hash, exactly as the
  // rest of the truncated signature does.
  if (12 + count * 8 > length) fail('signature SuperBlob index overruns the blob');
  /** @type {Buffer[]} */
  const blobs = [];
  const wanted = [];
  for (let i = 0; i < count; i += 1) {
    const type = bytes.readUInt32BE(start + 12 + i * 8);
    const blobOff = bytes.readUInt32BE(start + 16 + i * 8);
    if (type === 5 || type === 7) wanted.push(blobOff);
  }
  wanted.sort((a, b) => a - b);
  for (const blobOff of wanted) {
    if (blobOff + 8 > length) fail('entitlements blob offset overruns the signature SuperBlob');
    const blobLength = bytes.readUInt32BE(start + blobOff + 4);
    if (blobLength < 8 || blobOff + blobLength > length) fail('entitlements blob overruns the signature SuperBlob');
    blobs.push(bytes.subarray(start + blobOff, start + blobOff + blobLength));
  }
  return blobs;
}

/**
 * machoThinHash for thin images. Fat binaries are rejected outright: the
 * pinned DepotDownloader assets are thin per-target images, and hashing
 * slices would silently ignore the fat header descriptors, inter-slice
 * padding and trailing bytes a tamper could hide in (the previous fat
 * path hashed only per-slice digests).
 * @param {Buffer} bytes
 * @returns {string} hex SHA-256
 */
function machoCodeHash(bytes) {
  const isFat = bytes.length >= 4 && (
    (bytes[0] === 0xca && bytes[1] === 0xfe && bytes[2] === 0xba && bytes[3] === 0xbe) // FAT_MAGIC
    || (bytes[0] === 0xbe && bytes[1] === 0xba && bytes[2] === 0xfe && bytes[3] === 0xca) // FAT_CIGAM
  );
  if (isFat) {
    throw new Error('[depotdownloader] Cannot bind packaged Mach-O to the pinned source: fat binaries are not supported (the pinned DepotDownloader assets are thin per-target images). Refusing to execute it.');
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
