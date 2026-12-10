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
//    truncated at LC_CODE_SIGNATURE (entitlements excluded — see below) and the
//    fields codesign must rewrite (the LC_CODE_SIGNATURE load command and
//    the __LINKEDIT segment sizing) zeroed — but only after those fields
//    are validated against the image's own segment layout (page congruence,
//    bounds, no segment overlap, symtab/dyld-info ranges inside __LINKEDIT)
//    and the signature blob's offset, so tampering hidden in them fails
//    closed — and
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
//
// Check-then-exec: the packaged file is read exactly once (through an open
// fd, with an fstat inode/size/mtime recheck around the read), hashed from
// those bytes, and only a private temp copy of the verified bytes (created
// O_EXCL in a 0700 mkdtemp directory, re-hashed before use) is ever
// codesign-checked or executed — never the packaged path itself, so swapping
// the packaged file after the digest gate cannot change what runs.
// Residual: there is no portable fd-exec on macOS/Windows, so in the window
// between the temp copy's re-hash and spawnSync a same-user process that can
// write the temp directory could still replace the copy; on Linux
// /proc/self/fd/N would close even that. The threat model here (a tampered
// or corrupted release artifact, not a hostile same-user process) is fully
// covered.
import { spawnSync } from 'node:child_process';
import { closeSync, existsSync, fstatSync, mkdtempSync, openSync, readFileSync, readSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join, resolve } from 'node:path';
import { fileURLToPath } from 'node:url';
import { hostTargetTriple, pinForTarget, sha256Bytes } from './depotdownloader-pins.mjs';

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
//    match the pinned extracted-executable digest. The source is read once
//    and that same buffer feeds both the digest check and (on macOS) the
//    Mach-O code-hash comparison below, so the two gates cannot observe
//    different bytes of a file swapped between reads.
const sourceBinary = join(root, 'src-tauri', 'bin', `DepotDownloader-${target}${isWindows ? '.exe' : ''}`);
if (!existsSync(sourceBinary)) {
  throw new Error(`[depotdownloader] Bundled sidecar source is missing: ${sourceBinary} (run: npm run bundle:depotdownloader)`);
}
const sourceBytes = readFileSync(sourceBinary);
const sourceDigest = sha256Bytes(sourceBytes);
if (sourceDigest !== pin.exeSha256) {
  throw new Error(
    `[depotdownloader] SHA-256 mismatch for bundled DepotDownloader sidecar source (${sourceBinary}):\n` +
      `  expected ${pin.exeSha256}\n  got      ${sourceDigest}\n` +
      'Refusing to use or execute this binary. Delete the file and re-run the bundler.',
  );
}

/**
 * SHA-256 of a thin 64-bit Mach-O image with everything `codesign` rewrites
 * when re-signing removed: the signature blob is truncated whole (its
 * entitlements blobs are NOT hashed — the pinned source is signed without
 * entitlements while Tauri re-signs sidecars with the app's
 * Entitlements.plist, so binding them would fail every legitimate release;
 * the SuperBlob structure is still bounds-validated below), the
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
  // Page size by CPU type: arm64 macOS uses 16 KiB pages, x86_64 uses 4 KiB.
  const pageSize = bytes.readUInt32LE(4) === 0x0100000c ? 0x4000 : 0x1000; // CPU_TYPE_ARM64
  const copy = Buffer.from(bytes);
  /** @type {{ off: number, size: number } | null} */
  let signature = null;
  /** @type {{ name: string, vmaddr: number, vmsize: number, fileoff: number, filesize: number } | null} */
  let linkedit = null;
  /** @type {Array<{ name: string, vmaddr: number, vmsize: number, fileoff: number, filesize: number }>} */
  const segments = [];
  // File ranges that must live inside __LINKEDIT (symtab, dyld info, ...):
  // codesign preserves them when it re-signs, so a tampered offset that the
  // zeroing below would otherwise hide is still caught on both images.
  /** @type {Array<{ label: string, off: number, size: number }>} */
  const linkeditRanges = [];
  const addLinkeditRange = (/** @type {string} */ label, /** @type {number} */ off, /** @type {number} */ size) => {
    if (off !== 0 || size !== 0) linkeditRanges.push({ label, off, size });
  };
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
      addLinkeditRange('LC_DYLIB_CODE_SIGN_DRS', drsOff, drsSize);
    } else if (cmd === 0x2) { // LC_SYMTAB {symoff, nsyms, stroff, strsize}; nlist_64 entries are 16 bytes
      if (cmdsize < 24) fail('LC_SYMTAB is too small for its fields');
      addLinkeditRange('LC_SYMTAB symbols', copy.readUInt32LE(offset + 8), copy.readUInt32LE(offset + 12) * 16);
      addLinkeditRange('LC_SYMTAB strings', copy.readUInt32LE(offset + 16), copy.readUInt32LE(offset + 20));
    } else if (cmd === 0xb) { // LC_DYSYMTAB: indirectsymoff@+56, nindirectsyms@+60 (uint32 entries)
      if (cmdsize < 64) fail('LC_DYSYMTAB is too small for its fields');
      addLinkeditRange('LC_DYSYMTAB indirect symbols', copy.readUInt32LE(offset + 56), copy.readUInt32LE(offset + 60) * 4);
    } else if (cmd === 0x22 || cmd === 0x80000022) { // LC_DYLD_INFO{,_ONLY}: five {off,size} pairs
      if (cmdsize < 48) fail('LC_DYLD_INFO is too small for its fields');
      const fields = ['rebase', 'bind', 'weak bind', 'lazy bind', 'export trie'];
      fields.forEach((field, i) => {
        addLinkeditRange(`dyld info ${field}`, copy.readUInt32LE(offset + 8 + i * 8), copy.readUInt32LE(offset + 12 + i * 8));
      });
    } else if (cmd === 0x26 || cmd === 0x29 || cmd === 0x2e || cmd === 0x80000033 || cmd === 0x80000034) {
      // linkedit_data_command {dataoff, datasize}: LC_FUNCTION_STARTS,
      // LC_DATA_IN_CODE, LC_LINKER_OPTIMIZATION_HINT, LC_DYLD_EXPORTS_TRIE,
      // LC_DYLD_CHAINED_FIXUPS.
      if (cmdsize < 16) fail('linkedit data command is too small for its fields');
      addLinkeditRange('linkedit data command', copy.readUInt32LE(offset + 8), copy.readUInt32LE(offset + 12));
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
    if ((((linkedit.vmaddr - linkedit.fileoff) % pageSize) + pageSize) % pageSize !== 0) {
      fail(`__LINKEDIT vmaddr ${linkedit.vmaddr} is not page-congruent with fileoff ${linkedit.fileoff} (page size ${pageSize})`);
    }
    if (linkedit.fileoff + linkedit.filesize > bytes.length) {
      fail(`__LINKEDIT ends at ${linkedit.fileoff + linkedit.filesize}, past the ${bytes.length}-byte file`);
    }
    if (signature) {
      if (linkedit.fileoff > signature.off) {
        fail(`signature starts at ${signature.off}, before __LINKEDIT (fileoff ${linkedit.fileoff})`);
      }
      if (signature.off + signature.size > linkedit.fileoff + linkedit.filesize) {
        fail(`signature ends at ${signature.off + signature.size}, past __LINKEDIT (ends ${linkedit.fileoff + linkedit.filesize})`);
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
  // No two segments' file ranges may overlap (zero-filesize segments such as
  // PAGEZERO occupy no file bytes and cannot overlap anything).
  const fileSegments = segments
    .filter((seg) => seg.filesize > 0)
    .sort((a, b) => a.fileoff - b.fileoff);
  for (let i = 1; i < fileSegments.length; i += 1) {
    const prev = fileSegments[i - 1];
    const seg = fileSegments[i];
    if (seg.fileoff < prev.fileoff + prev.filesize) {
      fail(`segments ${prev.name} and ${seg.name} overlap in the file (${seg.name} starts at ${seg.fileoff}, ${prev.name} ends at ${prev.fileoff + prev.filesize})`);
    }
  }
  // Nor may their VM ranges overlap: __LINKEDIT's vmaddr/vmsize are among the
  // fields zeroed below, so a tampered __LINKEDIT vmaddr/vmsize that moved
  // its VM range on top of another segment (the signature lives in
  // __LINKEDIT, so this also covers "into the signature's segment") would be
  // hidden by the zeroing unless the ranges are validated here on each image.
  // Zero-vmsize segments occupy no VM bytes. (PAGEZERO is a real VM range
  // ending exactly where __TEXT begins in a well-formed image.)
  const vmSegments = segments
    .filter((seg) => seg.vmsize > 0)
    .sort((a, b) => a.vmaddr - b.vmaddr);
  for (let i = 1; i < vmSegments.length; i += 1) {
    const prev = vmSegments[i - 1];
    const seg = vmSegments[i];
    if (seg.vmaddr < prev.vmaddr + prev.vmsize) {
      fail(`segments ${prev.name} and ${seg.name} overlap in VM space (${seg.name} vmaddr ${seg.vmaddr}, ${prev.name} vmaddr+vmsize ${prev.vmaddr + prev.vmsize})`);
    }
  }
  // Every symtab/dyld-info/linkedit-data range must lie inside __LINKEDIT.
  for (const range of linkeditRanges) {
    if (!linkedit) {
      fail(`${range.label} at ${range.off} (${range.size} bytes) in an image without a __LINKEDIT segment`);
    } else if (range.off < linkedit.fileoff || range.off + range.size > linkedit.fileoff + linkedit.filesize || range.off + range.size > bytes.length) {
      fail(`${range.label} range ${range.off}..${range.off + range.size} lies outside __LINKEDIT (${linkedit.fileoff}..${linkedit.fileoff + linkedit.filesize})`);
    }
  }
  if (signature) {
    if (signature.off + signature.size !== bytes.length) {
      fail(`signature ends at ${signature.off + signature.size}, file is ${bytes.length} bytes (trailing data?)`);
    }
    // Entitlements are deliberately excluded from the hash: the pinned
    // source carries none, but Tauri signs sidecars with the app's
    // Entitlements.plist (allow-jit for the .NET JIT), so binding them
    // would reject every legitimate signed build. The SuperBlob is still
    // structurally validated (fail closed on malformed offsets/sizes);
    // code bytes remain bound by the truncated hash, and entitlements are
    // applied by our own trusted signing pipeline, not attacker input.
    signatureEntitlementBlobs(bytes, signature, fail);
    return sha256Bytes(copy.subarray(0, signature.off));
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

// 2. Packaged copy: read once through an open fd (fstat inode/size/mtime
//    must be identical before and after the read, so the hashed bytes are
//    one consistent snapshot of one file), then gate on those bytes: exact
//    digest where the copy is byte-for-byte (Windows); on macOS the packaged
//    bytes must bind to the verified source (see the header note) on top of
//    a strict codesign verification.
const packagedFd = openSync(binary, 'r');
let packagedBytes;
try {
  const before = fstatSync(packagedFd);
  const buf = Buffer.alloc(before.size);
  let readOff = 0;
  while (readOff < buf.length) {
    const readCount = readSync(packagedFd, buf, readOff, buf.length - readOff, readOff);
    if (readCount <= 0) break;
    readOff += readCount;
  }
  const after = fstatSync(packagedFd);
  if (
    readOff !== buf.length
    || after.dev !== before.dev || after.ino !== before.ino || after.size !== before.size
    || after.mtimeMs !== before.mtimeMs || after.ctimeMs !== before.ctimeMs
  ) {
    throw new Error(`[depotdownloader] Packaged downloader changed while it was being read (${binary}); refusing to execute it.`);
  }
  packagedBytes = buf;
} finally {
  closeSync(packagedFd);
}
const packagedDigest = sha256Bytes(packagedBytes);

// The only bytes ever codesign-checked or executed are a private temp copy
// of the verified snapshot above (O_EXCL create in a 0700 mkdtemp dir,
// re-hashed before use), never the packaged path whose digest was taken
// from a separate earlier read.
const verifyDir = mkdtempSync(join(tmpdir(), 'truongpaper-depotdownloader-verify-'));
const execBinary = join(verifyDir, isWindows ? 'DepotDownloader.exe' : 'DepotDownloader');
let result;
try {
  writeFileSync(execBinary, packagedBytes, { flag: 'wx', mode: 0o755 });
  if (sha256Bytes(readFileSync(execBinary)) !== packagedDigest) {
    throw new Error('[depotdownloader] Verified temp copy of the packaged downloader does not match the hashed bytes; refusing to execute it.');
  }
  if (packagedDigest !== pin.exeSha256) {
    if (isWindows) {
      throw new Error(
        `[depotdownloader] SHA-256 mismatch for packaged DepotDownloader executable (${binary}):\n` +
          `  expected ${pin.exeSha256}\n  got      ${packagedDigest}\n` +
          'Refusing to use or execute this binary. Delete the file and re-run the bundler.',
      );
    }
    const codesign = spawnSync('codesign', ['--verify', '--strict', execBinary], { encoding: 'utf8' });
    if (codesign.status !== 0) {
      throw new Error(
        `[depotdownloader] Packaged downloader digest mismatch (expected ${pin.exeSha256}, got ${packagedDigest}) ` +
          `and codesign verification failed: ${(codesign.stderr ?? '').trim() || codesign.error?.message || 'unknown error'}`,
      );
    }
    const packagedCodeHash = machoCodeHash(packagedBytes);
    const sourceCodeHash = machoCodeHash(sourceBytes);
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

  // Only now — after every digest gate above — may the binary be executed,
  // and only the verified temp copy of it.
  result = spawnSync(execBinary, ['-help'], { encoding: 'utf8', timeout: 20000 });
} finally {
  rmSync(verifyDir, { recursive: true, force: true });
}
const output = `${result.stdout ?? ''}\n${result.stderr ?? ''}`;
if (result.status !== 1 || !output.includes('Error: -app not specified!')) {
  throw new Error(`Bundled downloader failed its startup check (exit ${result.status}, signal ${result.signal}): ${result.error?.message ?? output.slice(0, 1000)}`);
}
console.log('Bundled DepotDownloader started and returned the expected usage error.');
