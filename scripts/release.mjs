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
/** First `--` terminator: flags after it are Tauri's, not ours, and must not
 *  be parsed here (a `--config`/`--target`/`--notes` after `--` stays forwarded
 *  verbatim and must not drive this script's manifest decisions). */
function flagEndIndex() {
  const idx = args.indexOf('--');
  return idx < 0 ? args.length : idx;
}

/** @param {string} flag @returns {string | undefined} */
function peekValueFlag(flag) {
  const end = flagEndIndex();
  const eq = args.slice(0, end).find((a) => a.startsWith(`${flag}=`));
  if (eq !== undefined) return eq.slice(flag.length + 1);
  const idx = args.indexOf(flag);
  if (idx < 0 || idx >= end) return undefined;
  const value = args[idx + 1];
  if (value === undefined || value.startsWith('--')) {
    fail(`${flag} requires a value.`);
  }
  return value;
}

/** @param {string} flag */
function removeFlag(flag) {
  const end = flagEndIndex();
  const eq = args.slice(0, end).findIndex((a) => a.startsWith(`${flag}=`));
  if (eq >= 0) {
    args.splice(eq, 1);
    return;
  }
  const idx = args.indexOf(flag);
  if (idx >= 0 && idx < end) args.splice(idx, 2);
}

const notes = peekValueFlag('--notes') ?? '';
removeFlag('--notes');
/**
 * The target triple as typed, in ANY form the Tauri CLI accepts: `--target v`,
 * `--target=v`, `-t v`, `-tv`, `-t=v`, and boolean-short clusters carrying `-t`
 * (`-dtv`, `-dt v`). The first occurrence before `--` wins here (the CLI itself
 * rejects a repeated `--target`); a value-taking short (`-t`) owns the rest of
 * its cluster, so `-tc…` is a target value, never a config.
 * @returns {string | undefined}
 */
function peekTargetFlag() {
  const end = flagEndIndex();
  /** @param {number} idx @returns {string} */
  const separateValue = (idx) => {
    const value = args[idx + 1];
    if (value === undefined || value.startsWith('--')) {
      fail('--target requires a value.');
    }
    return value;
  };
  for (let i = 0; i < end; i += 1) {
    const a = args[i];
    if (a === '--target') return separateValue(i);
    if (a.startsWith('--target=')) return a.slice('--target='.length);
    if (a.startsWith('-') && !a.startsWith('--') && a.length > 1) {
      const cluster = a.slice(1);
      for (let j = 0; j < cluster.length; j += 1) {
        const ch = cluster[j];
        if (ch === 't') {
          const rest = cluster.slice(j + 1);
          if (rest.startsWith('=')) return rest.slice(1);
          if (rest.length > 0) return rest;
          return separateValue(i);
        }
        // Only known boolean shorts may precede `-t` in a cluster; any other
        // short owns the rest of the arg as its value (or is rejected by the
        // CLI later), so the scan stops there.
        if (ch !== 'd' && ch !== 'v') break;
      }
    }
  }
  return undefined;
}
const targetArg = peekTargetFlag();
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
  const end = flagEndIndex();
  for (let i = 0; i < end; i += 1) {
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
    } else if (a.startsWith('-') && !a.startsWith('--') && a.length > 1) {
      // Short forms the CLI accepts: `-c<json>`, `-c=<json>`, and boolean-short
      // clusters carrying `-c` (`-dc<json>`, `-dc <json>`). A `-t` earlier in
      // the cluster owns the rest as ITS value, so `-tc…` is never a config.
      const cluster = a.slice(1);
      for (let j = 0; j < cluster.length; j += 1) {
        const ch = cluster[j];
        if (ch === 'c') {
          const rest = cluster.slice(j + 1);
          if (rest.startsWith('=')) {
            values.push(rest.slice(1));
          } else if (rest.length > 0) {
            values.push(rest);
          } else {
            const value = args[i + 1];
            if (value === undefined || value.startsWith('--')) {
              fail('--config requires a value.');
            }
            values.push(value);
            i += 1;
          }
          break;
        }
        if (ch !== 'd' && ch !== 'v') break;
      }
    }
  }
  return values;
}
/** Keys that must never be merged: assigning/merging through them walks the
 *  prototype chain (`target["__proto__"]`, `target.constructor.prototype`)
 *  and would pollute every object in the process. Tauri config files never
 *  legitimately carry them at merge depth. */
const PROTO_KEYS = new Set(['__proto__', 'constructor', 'prototype']);
/**
 * Deep-merge `source` into `target` with RFC 7396 (JSON Merge Patch)
 * semantics: plain objects merge key by key, `null` DELETES the key from the
 * target, every other value (scalars, arrays) replaces — later configs win.
 * Prototype-polluting keys are skipped at every depth, and object branches
 * are copied through the merge (never aliased from the parsed source), so a
 * hostile inline config cannot mutate `Object.prototype` or smuggle shared
 * references into the effective config.
 * @param {Record<string, unknown>} target
 * @param {Record<string, unknown>} source
 * @returns {Record<string, unknown>}
 */
function mergeConfig(target, source) {
  for (const [key, value] of Object.entries(source)) {
    if (PROTO_KEYS.has(key)) continue;
    if (value === null) {
      delete target[key];
      continue;
    }
    const existing = target[key];
    if (typeof value === 'object' && !Array.isArray(value)) {
      if (existing !== null && typeof existing === 'object' && !Array.isArray(existing)) {
        mergeConfig(/** @type {Record<string, unknown>} */ (existing), /** @type {Record<string, unknown>} */ (value));
      } else {
        target[key] = mergeConfig({}, /** @type {Record<string, unknown>} */ (value));
      }
    } else {
      target[key] = value;
    }
  }
  return target;
}
/** The triple whose platform config (if any) Tauri would merge for this build.
 *  Resolved once here (validation happens below) because the effective-config
 *  extraction needs the platform even when the triple turns out unsupported. */
const requestedTriple = targetArg ?? process.env.TAURI_ENV_TARGET_TRIPLE ?? hostTargetTriple();
/**
 * Effective config = tauri.conf.json, merged with the platform config
 * (`tauri.macos|windows|linux.conf.json` beside it, which the Tauri CLI
 * auto-merges for the target platform), then patched in order by every
 * `--config` value (RFC 7396: `null` deletes from the effective config, so a
 * nulled `version` falls through to Cargo.toml and an explicit empty
 * `endpoints: []` does NOT resurrect the base endpoint).
 * @type {Record<string, unknown>}
 */
const effectiveConf = JSON.parse(readFileSync(join(root, 'src-tauri', 'tauri.conf.json'), 'utf8'));
{
  const platformSlug = requestedTriple?.includes('windows')
    ? 'windows'
    : requestedTriple?.includes('darwin')
      ? 'macos'
      : requestedTriple?.includes('linux')
        ? 'linux'
        : null;
  if (platformSlug) {
    const platformPath = join(root, 'src-tauri', `tauri.${platformSlug}.conf.json`);
    if (existsSync(platformPath)) {
      /** @type {unknown} */
      let platformConf;
      try {
        platformConf = JSON.parse(readFileSync(platformPath, 'utf8'));
      } catch (err) {
        fail(`Platform config ${platformPath} is not valid JSON: ${err instanceof Error ? err.message : String(err)}`);
      }
      if (platformConf === null || typeof platformConf !== 'object' || Array.isArray(platformConf)) {
        fail(`Platform config ${platformPath} must be a JSON object.`);
      }
      mergeConfig(effectiveConf, /** @type {Record<string, unknown>} */ (platformConf));
    }
  }
}
for (const configArg of collectConfigValues()) {
  /** @type {string} */
  let configText;
  /** @type {string} */
  let configLabel;
  if (configArg.trim().startsWith('{')) {
    configText = configArg;
    configLabel = 'inline --config value';
  } else {
    // File-path form (the CLI resolves it against the working directory,
    // which the build below pins to the repo root — mirror that here).
    const configPath = resolve(root, configArg);
    if (!existsSync(configPath)) {
      fail(`--config file not found: ${configArg} (looked at ${configPath}). Pass an inline JSON object or a path to a config file.`);
    }
    if (!configPath.toLowerCase().endsWith('.json')) {
      const ext = configPath.match(/\.[^.]+$/)?.[0] ?? '(no extension)';
      fail(
        `--config file "${configArg}" is ${ext}: release.mjs only reads .json config files. ` +
        'The Tauri CLI also accepts .json5/.toml files — convert the file to JSON and pass that path instead.',
      );
    }
    configText = readFileSync(configPath, 'utf8');
    configLabel = `--config file "${configArg}"`;
  }
  /** @type {unknown} */
  let parsed;
  try {
    parsed = JSON.parse(configText);
  } catch (err) {
    fail(`${configLabel} is not valid JSON: ${err instanceof Error ? err.message : String(err)}`);
  }
  if (parsed === null || typeof parsed !== 'object' || Array.isArray(parsed)) {
    fail(`${configLabel} must be a JSON object.`);
  }
  mergeConfig(effectiveConf, /** @type {Record<string, unknown>} */ (parsed));
}
/** `[package].version` from src-tauri/Cargo.toml: the fallback Tauri itself
 *  uses when the effective config carries no version (absent, or deleted by
 *  an RFC 7396 `null` patch). */
function cargoPackageVersion() {
  try {
    const cargo = readFileSync(join(root, 'src-tauri', 'Cargo.toml'), 'utf8');
    return cargo.match(/^\[package\][\s\S]*?^version\s*=\s*"([^"]+)"/m)?.[1];
  } catch {
    return undefined;
  }
}
const version = effectiveConf.version ?? cargoPackageVersion();
if (!/^\d+\.\d+\.\d+(?:[-+][0-9A-Za-z.-]+)?$/.test(String(version))) {
  fail(`Invalid version "${version}": expected <major>.<minor>.<patch> (optional -prerelease/+build).`);
}
const effectiveUpdater = /** @type {{ endpoints?: unknown } | undefined} */ (
  /** @type {{ plugins?: { updater?: { endpoints?: unknown } } }} */ (effectiveConf).plugins?.updater
);
let endpoint = '';
if (effectiveUpdater != null && typeof effectiveUpdater === 'object' && Object.hasOwn(effectiveUpdater, 'endpoints') && effectiveUpdater.endpoints !== undefined) {
  // Present in the EFFECTIVE config (base, platform or any --config patch):
  // it replaces the base list wholesale. An explicit [] therefore yields ''
  // (refused below) instead of resurrecting the base endpoint Tauri did not
  // build this archive with.
  if (!Array.isArray(effectiveUpdater.endpoints)) {
    fail('Invalid updater endpoints in the effective config: plugins.updater.endpoints must be an array of strings.');
  }
  const first = effectiveUpdater.endpoints[0];
  if (first !== undefined && typeof first !== 'string') {
    fail('Invalid updater endpoints in the effective config: plugins.updater.endpoints must be an array of strings.');
  }
  endpoint = first ?? '';
}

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
let targetTriple = requestedTriple;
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
