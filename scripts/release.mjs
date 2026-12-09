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
import { copyFileSync, existsSync, readFileSync, readdirSync, renameSync, writeFileSync } from 'node:fs';
import { homedir } from 'node:os';
import { basename, dirname, join, resolve } from 'node:path';
import { fileURLToPath } from 'node:url';
import { hostTargetTriple } from './depotdownloader-pins.mjs';

function fail(message) {
  console.error(`[release] ${message}`);
  process.exit(1);
}

const root = resolve(dirname(fileURLToPath(import.meta.url)), '..');
const args = [...process.argv.slice(2)];

// --- Argument parsing (validated; unknown shapes fail instead of being ignored) ---
// `--notes` is release-only and is removed from the args forwarded to Tauri.
// `--target`/`--config` stay in `args` (the Tauri CLI needs them); they are
// only read here for validation.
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
const configArg = peekValueFlag('--config');
let override = {};
if (configArg !== undefined) {
  if (!configArg.trim().startsWith('{')) {
    fail('--config must be an inline JSON object (e.g. --config \'{"version":"1.2.3"}\').');
  }
  try {
    override = JSON.parse(configArg);
  } catch (err) {
    fail(`--config is not valid JSON: ${err?.message ?? err}`);
  }
  if (override === null || typeof override !== 'object' || Array.isArray(override)) {
    fail('--config must be a JSON object.');
  }
}

const conf = JSON.parse(readFileSync(join(root, 'src-tauri', 'tauri.conf.json'), 'utf8'));
const version = override.version ?? conf.version;
if (!/^\d+\.\d+\.\d+(?:[-+][0-9A-Za-z.-]+)?$/.test(String(version))) {
  fail(`Invalid version "${version}": expected <major>.<minor>.<patch> (optional -prerelease/+build).`);
}
const endpoint = override.plugins?.updater?.endpoints?.[0] ?? conf.plugins?.updater?.endpoints?.[0] ?? '';

// --- Target / platform validation ---
// The manifest platform key must be derived from a validated target triple,
// never guessed from the host arch with a silent x86_64 fallback.
const PLATFORM_BY_TARGET = {
  'aarch64-apple-darwin': 'darwin-aarch64',
  'x86_64-apple-darwin': 'darwin-x86_64',
  'x86_64-pc-windows-msvc': 'windows-x86_64',
  'aarch64-pc-windows-msvc': 'windows-aarch64',
};
let targetTriple = targetArg ?? process.env.TAURI_ENV_TARGET_TRIPLE ?? hostTargetTriple();
if (!targetTriple || !PLATFORM_BY_TARGET[targetTriple]) {
  fail(
    `Unsupported or missing target triple "${targetTriple ?? '(none)'}". ` +
      `Pass --target one of: ${Object.keys(PLATFORM_BY_TARGET).join(', ')}.`,
  );
}
const platformKey = PLATFORM_BY_TARGET[targetTriple];
const isWindowsTarget = targetTriple.includes('windows');

// 1. Bundle DepotDownloader sidecar (pinned digests; exits nonzero on mismatch)
execFileSync(process.execPath, [join(root, 'scripts', 'bundle-depotdownloader.mjs')], { stdio: 'inherit' });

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

// 2b. Catch signing/runtime failures in the actual bundled downloader before delivery.
// verify-depotdownloader.mjs re-checks the pinned SHA-256 before executing anything.
execFileSync(process.execPath, [join(root, 'scripts', 'verify-depotdownloader.mjs')], { cwd: root, stdio: 'inherit' });

// 3. latest.json — upload it plus the (version-named) archive next to it to GitHub release v<version>.
// Tauri writes cross-target builds under target/<triple>/release/, native ones under target/release/.
const bundleDir = targetArg
  ? join(root, 'src-tauri', 'target', targetTriple, 'release', 'bundle')
  : join(root, 'src-tauri', 'target', 'release', 'bundle');
const downloadBase = endpoint.includes('/releases/latest/download/')
  ? endpoint.replace(/\/releases\/latest\/download\/.*$/, `/releases/download/v${version}/`)
  : '';
if (endpoint && !downloadBase) {
  fail(`Updater endpoint does not look like a GitHub latest-download URL, refusing to build a manifest for it: ${endpoint}`);
}

const archives = [];
for (const sub of ['macos', 'nsis', 'msi', 'appimage']) {
  const dir = join(bundleDir, sub);
  if (!existsSync(dir)) continue;
  for (const f of readdirSync(dir)) {
    if (f.endsWith('.sig')) archives.push({ file: f.slice(0, -4), dir, sig: readFileSync(join(dir, f), 'utf8').trim() });
  }
}
if (!archives.length) {
  fail('No signed updater archives found (is createUpdaterArtifacts enabled?)');
}
// The Windows updater installs the NSIS setup, never the MSI.
let pick = isWindowsTarget
  ? archives.find((a) => a.dir.endsWith('nsis')) ?? archives[0]
  : archives.find((a) => a.dir.endsWith('macos')) ?? archives[0];
// A stale archive from another version must never be published as this release:
// when the filename carries a version, it has to be this version.
const fileVersion = basename(pick.file).match(/(\d+\.\d+\.\d+(?:[-+][0-9A-Za-z.-]+)?)/)?.[1];
if (fileVersion && fileVersion !== String(version)) {
  fail(`Signed archive ${pick.file} is for version ${fileVersion}, not ${version}; refusing to publish a stale artifact.`);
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
