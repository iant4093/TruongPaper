// scripts/bundle-depotdownloader.mjs
// Pinned, checksum-verified DepotDownloader v3.4.0 sidecar bundler for Steam Workshop downloads.
// Pins live in depotdownloader-pins.mjs (shared with verify-depotdownloader.mjs):
// the zip digest gates the download, and the extracted-executable digest gates
// the copy into src-tauri/bin/ — both verified before anything is executed.
import { execFileSync, spawnSync } from 'node:child_process';
import { createHash } from 'node:crypto';
import { chmodSync, copyFileSync, createReadStream, createWriteStream, existsSync, mkdirSync, readFileSync, readdirSync, renameSync, rmSync, statSync, unlinkSync } from 'node:fs';
import { dirname, join, resolve } from 'node:path';
import { fileURLToPath } from 'node:url';
import {
  DEPOTDOWNLOADER_VERSION as version,
  DEPOTDOWNLOADER_LICENSE_SHA256,
  assertFileSha256,
  pinForTarget,
  sha256Bytes,
  sha256File,
} from './depotdownloader-pins.mjs';

const root = resolve(dirname(fileURLToPath(import.meta.url)), '..');
// Hard cap for any single download (pinned zip/license are far smaller):
// a cached file over the cap is a digest mismatch, never a whole-file read.
const MAX_DOWNLOAD_BYTES = 512 * 1024 * 1024;
// Overall fetch+body deadline, and the per-chunk stall bound (no body
// bytes for this long aborts the download): a hung/trickling server
// must fail the bundle instead of hanging the build forever. The temp
// file is cleaned up on abort by the existing stream catch below.
const DOWNLOAD_DEADLINE_MS = 5 * 60 * 1000;
const DOWNLOAD_STALL_TIMEOUT_MS = 30_000;
// Consult the supplied triple ($TAURI_ENV_TARGET_TRIPLE) BEFORE probing
// rustc: when a triple is supplied the probe is skipped entirely, so a
// missing rustc cannot fail a build that already knows its target. When
// a probe IS needed it goes through $RUSTC (Cargo's own override) rather
// than a hardcoded `rustc` name.
const suppliedTriple = process.env.TAURI_ENV_TARGET_TRIPLE?.trim() || undefined;
const rustcExe = process.env.RUSTC?.trim() || 'rustc';
let host;
if (!suppliedTriple) {
  try {
    host = execFileSync(rustcExe, ['-vV'], { encoding: 'utf8', timeout: 10000 }).match(/^host: (.+)$/m)?.[1];
  } catch (err) {
    throw new Error(`Cannot determine the host target triple: ${rustcExe} -vV failed (${err instanceof Error ? err.message : String(err)}) and TAURI_ENV_TARGET_TRIPLE is not set.`);
  }
  if (!host) throw new Error(`Cannot determine the host target triple: no "host:" line in ${rustcExe} -vV output and TAURI_ENV_TARGET_TRIPLE is not set.`);
}
const target = suppliedTriple || host;

// pinForTarget throws for unconfigured targets (fail closed, no download).
const { zipName, zipSha256, exeName, exeSha256 } = pinForTarget(target);
const windows = target ? target.includes('windows') : false; // pinForTarget above already threw for an unknown target

const outDir = join(root, 'src-tauri', 'bin');
const downloadsDir = join(outDir, 'downloads');
mkdirSync(downloadsDir, { recursive: true });

/**
 * Startup sweep of orphaned download temp files: a bundle run killed
 * mid-download (SIGKILL, power loss, a hard crash the stream catch
 * cannot run for) leaves `<dest>.tmp-<pid>` files behind forever —
 * up to the 512 MiB download cap each. Remove regular files matching
 * that temp naming in `dir` at startup. The CURRENT process's own
 * temp suffix is excluded (sequential downloads in this run reuse
 * it), and every failure is best-effort: a locked or racing temp
 * must never abort the bundle before it starts.
 *
 * AGE guard: a fresh temp (mtime within the last two stall timeouts)
 * is skipped — a CONCURRENT bundle run may be writing it right now
 * (its chunks arrive at least every DOWNLOAD_STALL_TIMEOUT_MS, so a
 * live temp's mtime is never that old), and sweeping it out from
 * under that run corrupts its download. Only temps idle past the
 * guard are orphans of a dead run. (Mirrors the texture sweep's age
 * guard in generate-core-asset-textures.mjs.)
 * @param {string} dir
 */
function sweepStaleTemps(dir) {
  /** @type {string[]} */
  let entries;
  try {
    entries = readdirSync(dir);
  } catch {
    return;
  }
  const ownSuffix = `.tmp-${process.pid}`;
  for (const entry of entries) {
    if (!/\.tmp-\d+$/.test(entry) || entry.endsWith(ownSuffix)) continue;
    const path = join(dir, entry);
    try {
      const stat = statSync(path);
      if (!stat.isFile()) continue;
      if (Date.now() - stat.mtimeMs < DOWNLOAD_STALL_TIMEOUT_MS * 2) continue;
      unlinkSync(path);
    } catch { /* best effort: racing removal / locked temp */ }
  }
}
sweepStaleTemps(downloadsDir);

const destBinary = join(outDir, `DepotDownloader-${target}${windows ? '.exe' : ''}`);
let alreadyBundled = false;
if (existsSync(destBinary)) {
  // Was: exit 0 unverified. Now the already-bundled binary must match the pin.
  // The license files are still fetched/checked below (ensureLicenses), so an
  // already-bundled tree without its licenses cannot pass as complete.
  assertFileSha256(destBinary, exeSha256, 'already-bundled DepotDownloader sidecar');
  // Restore the exec bit before this counts as bundled: a copy made
  // from a Windows zip / file manager can arrive 0644, and the digest
  // check above says nothing about execute permission — the packaged
  // app would then fail to spawn the sidecar despite it verifying.
  chmodSync(destBinary, 0o755);
  if (!windows) {
    const mode = statSync(destBinary).mode;
    if ((mode & 0o111) === 0) {
      throw new Error(`[depotdownloader] Bundled DepotDownloader sidecar ${destBinary} is not executable (mode ${(mode & 0o777).toString(8).padStart(3, '0')}) after chmod 0755; refusing to bundle it.`);
    }
  }
  alreadyBundled = true;
  console.log(`[depotdownloader] Already bundled and verified: ${destBinary}`);
}

/**
 * Streaming SHA-256 check for a cached file: hashes incrementally
 * instead of reading the whole file into memory, and a file over the
 * download cap (stat first, then mid-stream) is a mismatch, never a
 * whole-file read.
 * @param {string} path
 * @param {string} expectedSha256
 * @returns {Promise<boolean>}
 */
async function cachedFileMatchesPin(path, expectedSha256) {
  try {
    if (statSync(path).size > MAX_DOWNLOAD_BYTES) return false;
    const hash = createHash('sha256');
    let total = 0;
    for await (const chunk of createReadStream(path)) {
      total += chunk.length;
      if (total > MAX_DOWNLOAD_BYTES) return false;
      hash.update(chunk);
    }
    return hash.digest('hex') === expectedSha256;
  } catch {
    return false;
  }
}

/**
 * @param {string} url
 * @param {string} destPath
 * @param {string} [expectedSha256]
 * @returns {Promise<void>}
 */
async function downloadFile(url, destPath, expectedSha256) {
  if (existsSync(destPath)) {
    if (!expectedSha256) return;
    if (await cachedFileMatchesPin(destPath, expectedSha256)) return;
    // Cached copy does not match the pin: fall through and re-download.
  }
  const controller = new AbortController();
  const deadlineTimer = setTimeout(() => {
    controller.abort(new Error(`Download deadline exceeded (${DOWNLOAD_DEADLINE_MS} ms): ${url}`));
  }, DOWNLOAD_DEADLINE_MS);
  let response;
  try {
    response = await fetch(url, { signal: controller.signal });
  } catch (err) {
    clearTimeout(deadlineTimer);
    throw err;
  }
  if (!response.ok) {
    clearTimeout(deadlineTimer);
    throw new Error(`Download failed (${response.status}): ${url}`);
  }
  if (!response.body) {
    clearTimeout(deadlineTimer);
    throw new Error(`Download failed: no response body for ${url}`);
  }
  // Stream to a sibling temp file, hashing incrementally, instead of
  // buffering the whole body in memory before the digest check. The
  // size is capped mid-stream (512 MiB — far above the pinned zip and
  // license) so a runaway or hostile body cannot fill memory or disk
  // unboundedly; the temp file is renamed over the destination only
  // after the digest verifies, so an interrupted run cannot leave a
  // truncated file that a later run mistakes for the complete download.
  const declaredLength = Number(response.headers?.get?.('content-length'));
  if (Number.isFinite(declaredLength) && declaredLength > MAX_DOWNLOAD_BYTES) {
    clearTimeout(deadlineTimer);
    throw new Error(`Download too large (${declaredLength} bytes, cap ${MAX_DOWNLOAD_BYTES}): ${url}`);
  }
  const tmpPath = `${destPath}.tmp-${process.pid}`;
  const hash = createHash('sha256');
  let total = 0;
  const out = createWriteStream(tmpPath);
  // An async stream 'error' with no listener is an uncaught exception
  // that bypasses the cleanup catch below: record the first failure
  // and surface it as a contextual reject (the catch destroys the
  // stream and removes the temp file).
  /** @type {Error | null} */
  /** @type {Error | null} */
  let streamError = null;
  out.on('error', (err) => {
    if (!streamError) streamError = err instanceof Error ? err : new Error(String(err));
  });
  const throwIfStreamFailed = () => {
    if (streamError) {
      throw new Error(`Failed writing download of ${url} to ${tmpPath}: ${streamError.message}`);
    }
  };
  // Manual body iteration so each chunk read races a stall timer: no
  // bytes for DOWNLOAD_STALL_TIMEOUT_MS aborts the fetch (and the
  // catch below removes the temp file). A web-stream reader and an
  // async iterator both yield `{ done, value }` from `next()`. The
  // `getReader()` fallback has `read()`, not `next()` — adapt it to
  // the async-iterator shape (`read()` resolves the same
  // `{ done, value }` record; `cancel()` stands in for `return()`).
  const bodyIterator = /** @type {any} */ (typeof response.body[Symbol.asyncIterator] === 'function'
    ? response.body[Symbol.asyncIterator]()
    : (() => {
        const reader = response.body.getReader();
        return {
          next: () => reader.read(),
          return: async () => {
            try { await reader.cancel(); } catch { /* best effort */ }
            return { done: true, value: undefined };
          },
        };
      })());
  const nextChunk = async () => {
    /** @type {ReturnType<typeof setTimeout> | undefined} */
    let stallTimer;
    try {
      return await Promise.race([
        bodyIterator.next(),
        new Promise((_, reject) => {
          stallTimer = setTimeout(() => {
            controller.abort(new Error(`Download stalled (no body bytes for ${DOWNLOAD_STALL_TIMEOUT_MS} ms): ${url}`));
            reject(new Error(`Download stalled (no body bytes for ${DOWNLOAD_STALL_TIMEOUT_MS} ms): ${url}`));
          }, DOWNLOAD_STALL_TIMEOUT_MS);
        }),
      ]);
    } finally {
      clearTimeout(stallTimer);
    }
  };
  try {
    for (;;) {
      const { done, value: chunk } = await nextChunk();
      if (done) break;
      throwIfStreamFailed();
      const buf = Buffer.isBuffer(chunk) ? chunk : Buffer.from(chunk);
      total += buf.length;
      if (total > MAX_DOWNLOAD_BYTES) {
        throw new Error(`Download too large (>${MAX_DOWNLOAD_BYTES} bytes): ${url}`);
      }
      hash.update(buf);
      await /** @type {Promise<void>} */ (new Promise((resolveWrite, rejectWrite) => {
        out.write(buf, (/** @type {Error | null | undefined} */ err) => (err ? rejectWrite(err) : resolveWrite()));
      }));
    }
    await /** @type {Promise<void>} */ (new Promise((resolveEnd, rejectEnd) => {
      out.end((/** @type {Error | null | undefined} */ err) => (err ? rejectEnd(err) : resolveEnd()));
    }));
    throwIfStreamFailed();
  } catch (err) {
    clearTimeout(deadlineTimer);
    try { controller.abort(); } catch { /* already aborted */ }
    // `return()` on an async iterator / stream reader returns a promise:
    // swallow its rejection too, or a failed return surfaces as an
    // unhandled rejection that masks the real download error.
    try { bodyIterator.return?.()?.catch?.(() => {}); } catch { /* best effort */ }
    // `cancel()` returns a promise: swallow its rejection too (the
    // sync catch alone left an unhandled rejection on cancel failure).
    try { response.body.cancel?.()?.catch(() => {}); } catch { /* best effort */ }
    out.destroy();
    try { unlinkSync(tmpPath); } catch { /* temp may not exist yet */ }
    if (streamError && !(/** @type {any} */ (err)?.message?.startsWith('Failed writing download'))) {
      throw new Error(`Failed writing download of ${url} to ${tmpPath}: ${(/** @type {any} */ (streamError)).message}`);
    }
    throw err;
  }
  clearTimeout(deadlineTimer);
  if (expectedSha256) {
    // Verify the downloaded bytes before they touch disk as the pinned artifact.
    const digest = hash.digest('hex');
    if (digest !== expectedSha256) {
      try { unlinkSync(tmpPath); } catch { /* best effort */ }
      throw new Error(`SHA-256 mismatch for ${url}: expected ${expectedSha256}, got ${digest}`);
    }
  }
  // Guard the final rename: on failure (destination locked on Windows,
  // transient FS error) remove the temp file instead of orphaning it,
  // and surface the original error.
  try {
    renameSync(tmpPath, destPath);
  } catch (err) {
    try { unlinkSync(tmpPath); } catch { /* best effort */ }
    throw err;
  }
}

/**
 * Fetch the GPL license text unless the pinned copy is already on disk.
 * The on-disk file must match the pinned digest for this DepotDownloader
 * version (depotdownloader-pins.mjs) and carry the GPLv2 markers — any
 * non-empty file used to pass, so a truncated or substituted "license"
 * shipped unverified. A mismatch is refetched (and the download itself is
 * digest-checked before it touches disk).
 */
async function ensureLicenses() {
  const licensesDir = join(outDir, 'licenses');
  mkdirSync(licensesDir, { recursive: true });
  // Same startup temp sweep as the downloads dir (a killed license
  // fetch orphans its `.tmp-<pid>` here too).
  sweepStaleTemps(licensesDir);
  const licensePath = join(licensesDir, 'DepotDownloader-LICENSE.txt');
  const licenseOk = () => {
    // Any stat/read failure (racing unlink, a directory in place,
    // permissions) is a mismatch that triggers the refetch below, not
    // a crash — and an over-cap file is never read whole into memory.
    try {
      const stat = statSync(licensePath);
      if (!stat.isFile() || stat.size === 0 || stat.size > MAX_DOWNLOAD_BYTES) return false;
      const bytes = readFileSync(licensePath);
      if (sha256Bytes(bytes) !== DEPOTDOWNLOADER_LICENSE_SHA256) return false;
      const text = bytes.toString('utf8');
      return text.includes('GNU GENERAL PUBLIC LICENSE') && text.includes('Version 2, June 1991');
    } catch {
      return false;
    }
  };
  if (licenseOk()) return;
  // Wrong/truncated/stale copy: refetch it rather than shipping it as the license.
  // A directory in place of the license file is removed whole (unlink
  // would throw EISDIR and abort the refetch); anything else unlinks.
  if (existsSync(licensePath)) {
    let isDir = false;
    try { isDir = statSync(licensePath).isDirectory(); } catch { /* racing removal: plain unlink below tolerates it */ }
    if (isDir) rmSync(licensePath, { recursive: true, force: true });
    else {
      // Tolerate ENOENT (a racing removal between the exists/stat
      // checks and here must not abort the refetch); surface anything
      // else.
      try { unlinkSync(licensePath); } catch (/** @type {any} */ err) {
        if (err?.code !== 'ENOENT') throw err;
      }
    }
  }
  await downloadFile(
    `https://raw.githubusercontent.com/SteamRE/DepotDownloader/DepotDownloader_${version}/LICENSE`,
    licensePath,
    DEPOTDOWNLOADER_LICENSE_SHA256,
  );
  if (!licenseOk()) {
    throw new Error(`[depotdownloader] Bundled license at ${licensePath} does not match the pinned GPLv2 digest/markers. Refusing to bundle it.`);
  }
}

if (!alreadyBundled) {
const zipPath = join(downloadsDir, `DepotDownloader_${version}_${zipName}`);
const releaseUrl = `https://github.com/SteamRE/DepotDownloader/releases/download/DepotDownloader_${version}/${zipName}`;
await downloadFile(releaseUrl, zipPath, zipSha256);
// Re-assert on the on-disk zip (covers the cached-file path as well).
assertFileSha256(zipPath, zipSha256, 'DepotDownloader zip');

if (windows) {
  // Fallback chain so a clean checkout works without a 7-Zip install
  // (CI preinstalls 7-Zip, which hid the hard requirement): 7z → the
  // Windows-inbox tar.exe (bsdtar handles zip) → PowerShell
  // Expand-Archive. Each attempt must actually produce the executable;
  // a missing/failing tool falls through to the next, and if none works
  // the error names every tool tried instead of a bare spawn ENOENT.
  const extractedPath = join(downloadsDir, exeName);
  const sevenZip = 'C:\\Program Files\\7-Zip\\7z.exe';
  const psQuote = (/** @type {string} */ p) => `'${p.replace(/'/g, "''")}'`;
  /** @type {Array<{ label: string, run: () => void }>} */
  const extractors = [
    {
      label: '7-Zip (7z)',
      run: () => {
        execFileSync(existsSync(sevenZip) ? sevenZip : '7z', ['e', zipPath, `-o${downloadsDir}`, exeName, '-y'], { stdio: 'ignore' });
      },
    },
    {
      label: 'Windows tar.exe (bsdtar)',
      run: () => {
        execFileSync('tar.exe', ['-xf', zipPath, '-C', downloadsDir, exeName], { stdio: 'ignore' });
      },
    },
    {
      label: 'PowerShell Expand-Archive',
      run: () => {
        const cmd = `Expand-Archive -LiteralPath ${psQuote(zipPath)} -DestinationPath ${psQuote(downloadsDir)} -Force`;
        const res = spawnSync('powershell.exe', ['-NoProfile', '-NonInteractive', '-Command', cmd], { stdio: 'ignore' });
        if (res.error) throw res.error;
        if (res.status !== 0) throw new Error(`powershell.exe exited ${res.status}`);
      },
    },
  ];
  const failures = [];
  let extracted = false;
  // A stale extracted exe that cannot be unlinked (Windows: the file is
  // locked by a running DepotDownloader) must not be silently treated
  // as "absent" by the per-attempt checks below — every extractor then
  // fails in misleading ways. Track it explicitly: a digest-matching
  // leftover IS the pinned exe (success without removal); a mismatching
  // or unreadable locked leftover gets its own specific error at the end.
  let lockedStalePath = null;
  // Whether the extracted exe currently on disk matches the pin. An
  // extractor can succeed in OVERWRITING a locked stale leftover even
  // though unlinking it failed (the record existed before the attempt,
  // so the appears-during-attempt check never credits it) — the digest
  // is the only reliable success signal there, checked per attempt and
  // again after the loop before any locked-stale error is thrown.
  const extractedMatchesPin = () => {
    try {
      // Streaming capped hash (`sha256File`), never a whole-file read:
      // the extracted exe is tens of MiB and a racing writer could
      // grow it past the cap mid-read (over-cap fails closed here).
      return existsSync(extractedPath)
        && statSync(extractedPath).size > 0
        && sha256File(extractedPath) === exeSha256;
    } catch {
      return false;
    }
  };
  const removeStaleExtracted = () => {
    if (!existsSync(extractedPath)) return;
    try {
      unlinkSync(extractedPath);
      lockedStalePath = null;
    } catch {
      let matches = false;
      try { matches = sha256File(extractedPath) === exeSha256; } catch { matches = false; }
      if (matches) {
        extracted = true;
      } else {
        lockedStalePath = extractedPath;
      }
    }
  };
  // Remove any stale executable BEFORE the loop: an existsSync-only success
  // check would accept a leftover from a prior run when every extractor
  // errors, skipping the remaining fallbacks and failing later with a
  // misleading SHA mismatch instead of naming the extractor failures.
  removeStaleExtracted();
  for (const extractor of extractors) {
    if (extracted) break;
    // Record absence before EACH attempt (a failed attempt may leave a
    // partial file behind): success counts only when the executable
    // APPEARS during this attempt — present afterwards with a nonzero
    // size, having been absent immediately before the run. (An mtime
    // comparison against attempt-start would be wrong here: tar/7z
    // restore the zip member's stored timestamp, not the extraction time.)
    removeStaleExtracted();
    if (extracted) break;
    const existedBeforeAttempt = existsSync(extractedPath);
    let producedSize = 0;
    try {
      extractor.run();
    } catch (err) {
      // Pin-credit immediately, regardless of exit code: an extractor
      // can produce the pinned exe and still exit nonzero (7z warning
      // exits) — credit it now, before the next attempt's
      // removeStaleExtracted() deletes the good file or `continue`
      // discards the success.
      if (extractedMatchesPin()) {
        extracted = true;
        lockedStalePath = null;
        break;
      }
      failures.push(`${extractor.label}: ${err instanceof Error ? err.message : String(err)}`);
      continue;
    }
    if (!existedBeforeAttempt && existsSync(extractedPath)) {
      try { producedSize = statSync(extractedPath).size; } catch { producedSize = 0; }
    } else if (existedBeforeAttempt && extractedMatchesPin()) {
      // The attempt overwrote the (locked) stale leftover in place:
      // credit it — the final digest matches the pin regardless of
      // the file having existed before the attempt. Guarded like the
      // branch above: the file can vanish between the pin match and
      // the stat (AV quarantine, another cleanup), and that race must
      // record this extractor as failed and continue the loop, never
      // abort the whole bundle with an uncaught ENOENT.
      try {
        producedSize = statSync(extractedPath).size;
        lockedStalePath = null;
      } catch {
        producedSize = 0;
      }
    }
    if (producedSize > 0) { extracted = true; break; }
    failures.push(`${extractor.label}: ran but did not produce ${extractedPath}`);
  }
  // Final credit check: whatever the per-attempt records say, a final
  // file whose digest matches the pin IS a successful extraction
  // (e.g. the last extractor overwrote the locked stale leftover).
  // Accept it regardless of `existedBeforeAttempt` instead of throwing
  // the locked-stale error at a file that now matches the pin.
  if (!extracted && extractedMatchesPin()) {
    extracted = true;
    lockedStalePath = null;
  }
  if (!extracted) {
    // Locked-stale is a DIFFERENT failure from extraction: no tool can
    // overwrite the locked leftover, and retrying extractors only
    // obscures that. Name it specifically (and keep the per-tool
    // failures for context) instead of a generic extraction error.
    if (lockedStalePath) {
      throw new Error(
        `[depotdownloader] Stale extracted DepotDownloader ${lockedStalePath} is locked (could not be removed or overwritten, and its digest does not match the pinned ${exeName}): close any running DepotDownloader process, delete that file, and re-run. (Extractor attempts: ${failures.join('; ') || 'none'}.)`,
      );
    }
    throw new Error(
      `[depotdownloader] Could not extract ${zipName} on Windows with any available tool (${failures.join('; ')}). ` +
        'Install 7-Zip (https://www.7-zip.org/), or use a Windows install with tar.exe (Windows 10 1803+) / Windows PowerShell 5.1+, then re-run.',
    );
  }
} else {
  try {
    execFileSync('unzip', ['-j', '-o', zipPath, exeName, '-d', downloadsDir], { stdio: 'ignore' });
  } catch (err) {
    // Pin-credit regardless of exit code (as in the Windows loop):
    // unzip can extract the pinned exe and still exit nonzero.
    const extractedPath = join(downloadsDir, exeName);
    let matches = false;
    try {
      matches = existsSync(extractedPath)
        && statSync(extractedPath).size > 0
        && (await cachedFileMatchesPin(extractedPath, exeSha256));
    } catch { matches = false; }
    if (!matches) throw err;
  }
}

const extractedExe = join(downloadsDir, exeName);
// Fail closed: the extracted executable must match its pin before it is copied
// into the bundle (and therefore before anything can execute it).
assertFileSha256(extractedExe, exeSha256, 'extracted DepotDownloader executable');
copyFileSync(extractedExe, destBinary);
chmodSync(destBinary, 0o755);
// Mirror the already-bundled check above: a chmod that silently did not
// take effect (exotic filesystem) must fail here, not at app runtime
// when the packaged sidecar cannot spawn.
if (!windows) {
  const mode = statSync(destBinary).mode;
  if ((mode & 0o111) === 0) {
    throw new Error(`[depotdownloader] Bundled DepotDownloader sidecar ${destBinary} is not executable (mode ${(mode & 0o777).toString(8).padStart(3, '0')}) after chmod 0755 on the fresh copy; refusing to bundle it.`);
  }
}
const digest = assertFileSha256(destBinary, exeSha256, 'bundled DepotDownloader sidecar');
console.log(`[depotdownloader] Bundled DepotDownloader ${version} for ${target} (sha256: ${digest})`);
}

await ensureLicenses();
