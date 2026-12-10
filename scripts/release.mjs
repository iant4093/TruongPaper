#!/usr/bin/env node
// scripts/release.mjs
// One-command release build:
//   1. bundles DepotDownloader sidecar into src-tauri/bin/ (digest-pinned, see
//      depotdownloader-pins.mjs; the bundled binary is re-verified before it is
//      executed in step 2b)
//   2. builds with Tauri, signing the updater archive with your private key
//   3. writes latest.json (the manifest the in-app updater reads)
//
// Usage: npm run app:build [-- --notes "What changed"] [--target <triple>] [-- <extra tauri build args>]
// Signing key: $TAURI_SIGNING_PRIVATE_KEY, or ~/.tauri/truongpaper.key (created by `tauri signer generate`).
//
// Every failure path exits nonzero: a failed release must never look successful.

import { execFileSync, spawnSync } from 'node:child_process';
import { copyFileSync, existsSync, readFileSync, readdirSync, renameSync, statSync, writeFileSync } from 'node:fs';
import { homedir } from 'node:os';
import { basename, dirname, join, resolve } from 'node:path';
import { fileURLToPath } from 'node:url';
import { hostTargetTriple } from './depotdownloader-pins.mjs';

/** @param {string} message @returns {never} */
function fail(message) {
  console.error(`[release] ${message}`);
  process.exit(1);
}

const root = resolve(dirname(fileURLToPath(import.meta.url)), '..');
// Artifacts produced by this run must be newer than the run itself; an
// archive left over from an earlier build (versioned or not) is stale.
const startedAt = Date.now();
const args = [...process.argv.slice(2)];

// --- Argument parsing (validated; unknown shapes fail instead of being ignored) ---
// `--notes` is release-only and is removed from the args forwarded to Tauri.
// `--target`/`--config` stay in `args` (the Tauri CLI needs them); they are
// only read here for validation.
/** @param {string} flag @returns {string | undefined} */
function peekValueFlag(flag) {
  const eq = args.find((a) => a.startsWith(`${flag}=`));
  if (eq !== undefined) return eq.slice(flag.length + 1);
  const idx = args.indexOf(flag);
  if (idx < 0) return undefined;
  const value = args[idx + 1];
  if (value === undefined || value.startsWith('--')) {
    fail(`${flag} requires a value.`);
  }
  return value;
}

/** @param {string} flag */
function removeFlag(flag) {
  const eq = args.findIndex((a) => a.startsWith(`${flag}=`));
  if (eq >= 0) {
    args.splice(eq, 1);
    return;
  }
  const idx = args.indexOf(flag);
  if (idx >= 0) args.splice(idx, 2);
}

const notes = peekValueFlag('--notes') ?? '';
removeFlag('--notes');
const targetArg = peekValueFlag('--target');
// Tauri accepts `--config`, its `-c` alias, and `--config=<json>`, and merges
// repeated occurrences in order (later values win). Mirror that here: collect
// EVERY occurrence, validate each one (Tauri would reject a malformed config
// anywhere in the list), deep-merge them in order, and extract version /
// endpoint from the merged result — otherwise the manifest's version could
// name a different release than the archive Tauri actually built (the
// archive-version check below would catch that only after a full build).
/** @returns {string[]} */
function collectConfigValues() {
  /** @type {string[]} */
  const values = [];
  for (let i = 0; i < args.length; i += 1) {
    const a = args[i];
    if (a === '--config' || a === '-c') {
      const value = args[i + 1];
      if (value === undefined || value.startsWith('--')) {
        fail('--config requires a value.');
      }
      values.push(value);
      i += 1;
    } else if (a.startsWith('--config=')) {
      values.push(a.slice('--config='.length));
    }
  }
  return values;
}
/**
 * Deep-merge `source` into `target`: plain objects merge key by key, every
 * other value (scalars, arrays, null) replaces — later configs win.
 * @param {Record<string, unknown>} target
 * @param {Record<string, unknown>} source
 * @returns {Record<string, unknown>}
 */
function mergeConfig(target, source) {
  for (const [key, value] of Object.entries(source)) {
    const existing = target[key];
    if (
      value !== null && typeof value === 'object' && !Array.isArray(value)
      && existing !== null && typeof existing === 'object' && !Array.isArray(existing)
    ) {
      mergeConfig(/** @type {Record<string, unknown>} */ (existing), /** @type {Record<string, unknown>} */ (value));
    } else {
      target[key] = value;
    }
  }
  return target;
}
/** @type {Record<string, unknown>} */
let mergedOverride = {};
for (const configArg of collectConfigValues()) {
  if (!configArg.trim().startsWith('{')) {
    fail('--config must be an inline JSON object (e.g. --config \'{"version":"1.2.3"}\').');
  }
  /** @type {unknown} */
  let parsed;
  try {
    parsed = JSON.parse(configArg);
  } catch (err) {
    fail(`--config is not valid JSON: ${err instanceof Error ? err.message : String(err)}`);
  }
  if (parsed === null || typeof parsed !== 'object' || Array.isArray(parsed)) {
    fail('--config must be a JSON object.');
  }
  mergedOverride = mergeConfig(mergedOverride, /** @type {Record<string, unknown>} */ (parsed));
}
/** @type {{ version?: string, plugins?: { updater?: { endpoints?: string[] } } }} */
const override = /** @type {{ version?: string, plugins?: { updater?: { endpoints?: string[] } } }} */ (mergedOverride);

const conf = JSON.parse(readFileSync(join(root, 'src-tauri', 'tauri.conf.json'), 'utf8'));
const version = override.version ?? conf.version;
if (!/^\d+\.\d+\.\d+(?:[-+][0-9A-Za-z.-]+)?$/.test(String(version))) {
  fail(`Invalid version "${version}": expected <major>.<minor>.<patch> (optional -prerelease/+build).`);
}
const endpoint = override.plugins?.updater?.endpoints?.[0] ?? conf.plugins?.updater?.endpoints?.[0] ?? '';

// --- Target / platform validation ---
// The manifest platform key must be derived from a validated target triple,
// never guessed from the host arch with a silent x86_64 fallback.
/** @type {Record<string, string>} */
const PLATFORM_BY_TARGET = {
  'aarch64-apple-darwin': 'darwin-aarch64',
  'x86_64-apple-darwin': 'darwin-x86_64',
  'x86_64-pc-windows-msvc': 'windows-x86_64',
  'aarch64-pc-windows-msvc': 'windows-aarch64',
};
let targetTriple = targetArg ?? process.env.TAURI_ENV_TARGET_TRIPLE ?? hostTargetTriple();
// Object.hasOwn, not a truthiness read: PLATFORM_BY_TARGET['__proto__'] /
// ['constructor'] / ['toString'] resolve through the prototype chain and
// must not pass as a supported target.
if (!targetTriple || !Object.hasOwn(PLATFORM_BY_TARGET, targetTriple)) {
  fail(
    `Unsupported or missing target triple "${targetTriple ?? '(none)'}". ` +
      `Pass --target one of: ${Object.keys(PLATFORM_BY_TARGET).join(', ')}.`,
  );
}
const platformKey = PLATFORM_BY_TARGET[targetTriple];
const isWindowsTarget = targetTriple.includes('windows');

// 1. Bundle DepotDownloader sidecar (pinned digests; exits nonzero on mismatch).
//    Propagate the validated target triple so a --target build bundles (and
//    later verifies) the sidecar for that triple, not the host's.
execFileSync(process.execPath, [join(root, 'scripts', 'bundle-depotdownloader.mjs')], {
  stdio: 'inherit',
  env: { ...process.env, TAURI_ENV_TARGET_TRIPLE: targetTriple },
});

// 2. Signing key for updater artifacts
const env = { ...process.env };
if (!env.TAURI_SIGNING_PRIVATE_KEY) {
  const keyFile = join(homedir(), '.tauri', 'truongpaper.key');
  if (!existsSync(keyFile)) {
    fail('No signing key. Run: npx tauri signer generate -w ~/.tauri/truongpaper.key');
  }
  env.TAURI_SIGNING_PRIVATE_KEY = readFileSync(keyFile, 'utf8');
  env.TAURI_SIGNING_PRIVATE_KEY_PASSWORD ??= '';
}

// Run the local Tauri CLI through Node: `npx` is `npx.cmd` on Windows, which spawnSync cannot
// start without a shell.
const tauriCli = join(root, 'node_modules', '@tauri-apps', 'cli', 'tauri.js');
const build = spawnSync(process.execPath, [tauriCli, 'build', ...args], { cwd: root, env, stdio: 'inherit' });
if (build.error) fail(`Failed to run the Tauri build: ${build.error.message}`);
if (build.status !== 0) process.exit(build.status ?? 1);

// Tauri writes builds for an explicit (or TAURI_ENV_TARGET_TRIPLE) triple
// under target/<triple>/release/ and native host builds under target/release/.
// Key the release dir on the resolved triple's SOURCE — the same rule
// verify-depotdownloader.mjs uses — not on whether --target was typed: an
// env-supplied triple with no --target flag must not look in target/release/.
const targetReleaseDir = (targetArg ?? process.env.TAURI_ENV_TARGET_TRIPLE)
  ? join(root, 'src-tauri', 'target', targetTriple, 'release')
  : join(root, 'src-tauri', 'target', 'release');

// 2b. Catch signing/runtime failures in the actual bundled downloader before delivery.
// verify-depotdownloader.mjs re-checks the pinned SHA-256 before executing anything.
// Tauri writes cross-target (--target) builds under target/<triple>/release/
// and native builds under target/release/; pass that exact directory so the
// verifier checks the copy this build packaged, with the pin for this triple.
execFileSync(process.execPath, [join(root, 'scripts', 'verify-depotdownloader.mjs')], {
  cwd: root,
  stdio: 'inherit',
  env: {
    ...process.env,
    TAURI_ENV_TARGET_TRIPLE: targetTriple,
    TRUONGPAPER_PACKAGED_RELEASE_DIR: targetReleaseDir,
  },
});

// 3. latest.json — upload it plus the (version-named) archive next to it to GitHub release v<version>.
const bundleDir = join(targetReleaseDir, 'bundle');
const downloadBase = endpoint.includes('/releases/latest/download/')
  ? endpoint.replace(/\/releases\/latest\/download\/.*$/, `/releases/download/v${version}/`)
  : '';
if (!endpoint.trim()) {
  fail('Updater endpoint is empty (tauri.conf plugins.updater.endpoints[0]); refusing to build a manifest with no download URL.');
}
if (!downloadBase) {
  fail(`Updater endpoint does not look like a GitHub latest-download URL, refusing to build a manifest for it: ${endpoint}`);
}

const archives = [];
for (const sub of ['macos', 'nsis', 'msi', 'appimage']) {
  const dir = join(bundleDir, sub);
  if (!existsSync(dir)) continue;
  for (const f of readdirSync(dir)) {
    if (f.endsWith('.sig')) {
      const sigPath = join(dir, f);
      archives.push({ file: f.slice(0, -4), dir, sig: readFileSync(sigPath, 'utf8').trim(), sigMtime: statSync(sigPath).mtimeMs });
    }
  }
}
if (!archives.length) {
  fail('No signed updater archives found (is createUpdaterArtifacts enabled?)');
}
// The Windows updater installs the NSIS setup, never the MSI. Never fall
// back to whatever archive happens to be first (e.g. an MSI): if the
// preferred artifact for this target is missing, the build failed — refuse.
let pick = isWindowsTarget
  ? archives.find((a) => a.dir.endsWith('nsis'))
  : archives.find((a) => a.dir.endsWith('macos'));
if (!pick) {
  fail(
    `No signed ${isWindowsTarget ? 'NSIS' : 'macOS'} updater archive found for target ${targetTriple} ` +
      `(found: ${archives.map((a) => a.file).join(', ') || 'none'}); refusing to publish a different artifact.`,
  );
}
// A stale archive must never be published as this release: when the filename
// carries a version, it has to be this version; and either way the file must
// have been produced by this run (macOS archives are unversioned by name,
// e.g. TruongPaper.app.tar.gz, so the version check alone cannot catch a
// leftover from an earlier build).
const fileVersion = basename(pick.file).match(/(\d+\.\d+\.\d+(?:[-+][0-9A-Za-z.-]+)?)/)?.[1];
if (fileVersion && fileVersion !== String(version)) {
  fail(`Signed archive ${pick.file} is for version ${fileVersion}, not ${version}; refusing to publish a stale artifact.`);
}
const pickMtime = statSync(join(pick.dir, pick.file)).mtimeMs;
if (pickMtime < startedAt) {
  fail(
    `Signed archive ${pick.file} predates this build (modified ${new Date(pickMtime).toISOString()}); ` +
      'refusing to publish a stale artifact. Delete old bundle output and rebuild.',
  );
}
// The .sig is half of the published artifact (it lands in latest.json): a
// fresh archive beside a stale signature would publish the old signature
// for the new archive, so it gets the same mtime freshness gate.
if (pick.sigMtime < startedAt) {
  fail(
    `Signature ${pick.file}.sig predates this build (modified ${new Date(pick.sigMtime).toISOString()}); ` +
      'refusing to publish a stale signature. Delete old bundle output and rebuild.',
  );
}
// Versioned archive name so artifacts from different releases cannot collide
// when collected/uploaded side by side (e.g. TruongPaper.app.tar.gz has no
// version in its name). The manifest URL points at the versioned name, which
// is the file to upload.
let uploadFile = pick.file;
if (!pick.file.includes(String(version))) {
  const ext = pick.file.endsWith('.app.tar.gz')
    ? '.app.tar.gz'
    : pick.file.endsWith('.tar.gz')
      ? '.tar.gz'
      : (pick.file.match(/\.[^.]+$/)?.[0] ?? '');
  const stem = ext ? pick.file.slice(0, -ext.length) : pick.file;
  uploadFile = `${stem}_v${version}${ext}`;
  const srcPath = join(pick.dir, pick.file);
  const destPath = join(bundleDir, uploadFile);
  if (resolve(srcPath) !== resolve(destPath)) copyFileSync(srcPath, destPath);
  console.log(`[release] Versioned updater archive: ${uploadFile}`);
}
const manifest = {
  version,
  notes: notes || `TruongPaper ${version}`,
  pub_date: new Date().toISOString(),
  platforms: {
    [platformKey]: { signature: pick.sig, url: `${downloadBase}${encodeURIComponent(uploadFile)}` },
  },
};
// Atomic manifest write: complete temp file in the same directory, then rename
// over latest.json so a reader never sees a partial manifest.
const out = join(bundleDir, 'latest.json');
const tmpOut = `${out}.tmp-${process.pid}`;
writeFileSync(tmpOut, JSON.stringify(manifest, null, 2) + '\n');
renameSync(tmpOut, out);
console.log(`\n[release] ${uploadFile} and latest.json are in ${bundleDir} (signature is embedded in latest.json)`);
console.log(`[release] Upload ${uploadFile} and latest.json to the GitHub release “v${version}”.`);
