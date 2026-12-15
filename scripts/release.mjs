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
import { copyFileSync, existsSync, readFileSync, readdirSync, renameSync, statSync, unlinkSync, writeFileSync } from 'node:fs';
import { homedir } from 'node:os';
import { basename, dirname, join, resolve } from 'node:path';
import { fileURLToPath } from 'node:url';
import { assertSidecarExecutableOnHost, effectiveHostTargetTriple, hostTargetTriple } from './depotdownloader-pins.mjs';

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

/** First occurrence IN ARGV ORDER wins (either form): a repeated flag's
 *  later values are consumed (see removeAllFlagOccurrences) but never
 *  override the first.
 *  @param {string} flag @returns {string | undefined} */
function peekValueFlag(flag) {
  const end = flagEndIndex();
  for (let i = 0; i < end; i += 1) {
    const a = args[i];
    if (a.startsWith(`${flag}=`)) return a.slice(flag.length + 1);
    if (a === flag) {
      const value = args[i + 1];
      // A help/version token is never consumed as the separate value
      // (clap semantics — see the passthrough scan below), so it counts
      // as missing here too, not as the flag's value.
      if (value === undefined || value.startsWith('--') || isHelpVersionToken(value)) {
        fail(`${flag} requires a value.`);
      }
      return value;
    }
  }
  return undefined;
}

/** Whether `a` is a help/version token (exact `-h`/`--help`/`-V`/`--version`
 *  or a short cluster carrying `h`/`V` at a flag position, e.g. `-vh`):
 *  clap never consumes such a token as a preceding required-value flag's
 *  separate value, so value-removal must leave it in place.
 *  @param {string} a @returns {boolean} */
function isHelpVersionToken(a) {
  if (a === '-h' || a === '--help' || a === '-V' || a === '--version') return true;
  if (!a.startsWith('-') || a.startsWith('--') || a.length <= 1) return false;
  for (const ch of a.slice(1)) {
    if (ch === 'h' || ch === 'V') return true;
    if (ch === 'r' || ch === 't' || ch === 'c' || ch === 'f' || ch === 'b') return false;
    if (ch === 'd' || ch === 'v') continue;
    return false;
  }
  return false;
}

/** Remove EVERY occurrence of a value flag before `--` (both `--flag=v`
 *  and `--flag v` forms), so a duplicate can never leak into the args
 *  forwarded to the Tauri CLI. A valueless trailing occurrence loses only
 *  itself, never the token after it — and a help/version token after it
 *  is never its value (clap semantics), so it survives removal.
 *  @param {string} flag */
function removeAllFlagOccurrences(flag) {
  for (;;) {
    const end = flagEndIndex();
    let removed = false;
    for (let i = 0; i < end; i += 1) {
      const a = args[i];
      if (a.startsWith(`${flag}=`)) {
        args.splice(i, 1);
        removed = true;
        break;
      }
      if (a === flag) {
        const hasValue = i + 1 < end && !args[i + 1].startsWith('--') && !isHelpVersionToken(args[i + 1]);
        args.splice(i, hasValue ? 2 : 1);
        removed = true;
        break;
      }
    }
    if (!removed) return;
  }
}

// `--help`/`-h`/`-V`/`--version` (including clustered shorts, before
// the `--` terminator, so a runner
// arg's help flag stays forwarded to Cargo) pass straight through to
// the Tauri CLI and exit with its status — BEFORE any `--notes`
// validation (a valueless `--notes` next to `--help` must not fail
// here; the flag is still stripped below), config/target validation,
// the signing-key check, or the DepotDownloader bundle
// step below, none of which a help/version print needs (and all of
// which would otherwise run, then fail the missing-archive check
// after the CLI already answered). The forwarded args are the same
// `tauri build …args` shape the real build spawns at the bundle site.
{
  const end = flagEndIndex();
  // The exact standalone tokens `-h`/`--help`/`-V`/`--version`
  // passthrough, and so does any short CLUSTER carrying `h`/`V` at a
  // flag position (`-vh`, `-dh`, `-hd`, `-ht<triple>`, `-hx`): the
  // cluster is scanned left to right exactly like the peek helpers
  // below — booleans (`d` debug, `v` verbose) pass through, an `h`/`V`
  // met before anything else IS the help/version request (the CLI
  // answers it there, whatever follows in the cluster), a
  // value-taking short (`r`/`t`/`c` required-value, `f`/`b`
  // optional-value) owns the REST of the cluster as its value so an
  // `h`/`V` after it is data (`-th`, `-ch` are target/config values,
  // never help), and an unknown short stops the scan (it owns the
  // rest or the CLI rejects it, like `-xh`). The old every-char-known-
  // boolean rule missed `-ht…`/`-hx`-style clusters the CLI answers
  // as help. An attached value (`--notes=-h`) is likewise not a help
  // request, and a token consumed as a value-taking flag's separate
  // value is data, not a flag — except help/version tokens
  // themselves: clap does not consume a following `-h`/`-V` (or a
  // short cluster carrying one at a flag position, `-vh`) as a
  // required-value flag's value — help short-circuits there — so
  // `--notes -h` passthroughs exactly like a valueless `--notes`
  // next to `--help`. The
  // separate-value skip covers exact flags and required-value shorts
  // at a cluster's end (`-dt <v>`), mirroring `peekTargetFlag`. A
  // following token starting `--` is likewise never consumed as a
  // value (mirroring `peekValueFlag`).
  const HELP_VERSION_TOKENS = new Set(['-h', '--help', '-V', '--version']);
  const VALUE_FLAGS = new Set(['--notes', '--target', '--config', '--runner', '-c', '-t', '-r']);
  const REQUIRED_VALUE_SHORTS = new Set(['r', 't', 'c']);
  const OPTIONAL_VALUE_SHORTS = new Set(['f', 'b']);
  /** @param {string} a @returns {boolean} `h`/`V` at a flag position in this short cluster */
  const clusterHelpVersion = (/** @type {string} */ a) => {
    if (!a.startsWith('-') || a.startsWith('--') || a.length <= 1) return false;
    for (const ch of a.slice(1)) {
      if (ch === 'h' || ch === 'V') return true;
      if (REQUIRED_VALUE_SHORTS.has(ch) || OPTIONAL_VALUE_SHORTS.has(ch)) return false;
      if (ch === 'd' || ch === 'v') continue;
      return false;
    }
    return false;
  };
  /** @param {string} a @returns {boolean} whether `a` consumes the NEXT token as its separate value */
  const consumesNextAsValue = (/** @type {string} */ a) => {
    if (VALUE_FLAGS.has(a)) return true;
    if (!a.startsWith('-') || a.startsWith('--') || a.length <= 1) return false;
    const cluster = [...a.slice(1)];
    for (let j = 0; j < cluster.length; j += 1) {
      const ch = cluster[j];
      if (REQUIRED_VALUE_SHORTS.has(ch)) return j === cluster.length - 1;
      if (OPTIONAL_VALUE_SHORTS.has(ch)) return false;
      if (ch === 'd' || ch === 'v' || ch === 'h' || ch === 'V') continue;
      return false;
    }
    return false;
  };
  let passthrough = false;
  for (let i = 0; i < end; i += 1) {
    const a = args[i];
    if (consumesNextAsValue(a)) {
      const next = args[i + 1];
      // Clap semantics: a help/version token (exact, or a short
      // cluster carrying h/V at a flag position) after a
      // required-value flag is NOT consumed as its value — it
      // stays a help request (see above).
      const nextIsHelp = next !== undefined && (HELP_VERSION_TOKENS.has(next) || clusterHelpVersion(next));
      if (next !== undefined && !next.startsWith('--') && !nextIsHelp) i += 1; // its value: data
      continue;
    }
    if (HELP_VERSION_TOKENS.has(a) || clusterHelpVersion(a)) {
      passthrough = true;
      break;
    }
  }
  if (passthrough) {
    removeAllFlagOccurrences('--notes');
    const tauriCli = join(root, 'node_modules', '@tauri-apps', 'cli', 'tauri.js');
    const helpBuild = spawnSync(process.execPath, [tauriCli, 'build', ...args], { cwd: root, stdio: 'inherit' });
    if (helpBuild.error) fail(`Failed to run the Tauri CLI: ${helpBuild.error.message}`);
    process.exit(helpBuild.status ?? 1);
  }
}
const notes = peekValueFlag('--notes') ?? '';
removeAllFlagOccurrences('--notes');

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
    if (value === undefined || value.startsWith('--') || isHelpVersionToken(value)) {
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
      if (value === undefined || value.startsWith('--') || isHelpVersionToken(value)) {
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
            if (value === undefined || value.startsWith('--') || isHelpVersionToken(value)) {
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
/** Deep-merge two `--config` PATCH objects among themselves, preserving
 *  explicit `null`s (plain deep merge, later wins). This is phase one of
 *  the two-phase RFC 7396 application below: nulls must survive the
 *  patch-on-patch merge so the single RFC merge into base+platform can
 *  delete the keys they target — merging each patch straight into the
 *  effective config would let an intermediate patch's survivor values
 *  (re)materialize keys a later patch nulled (and vice versa).
 *  @param {Record<string, unknown>} target
 *  @param {Record<string, unknown>} source
 *  @returns {Record<string, unknown>} */
function mergeConfigPatches(target, source) {
  for (const [key, value] of Object.entries(source)) {
    if (PROTO_KEYS.has(key)) continue;
    const existing = target[key];
    if (value !== null && typeof value === 'object' && !Array.isArray(value)) {
      if (existing !== null && typeof existing === 'object' && !Array.isArray(existing)) {
        mergeConfigPatches(/** @type {Record<string, unknown>} */ (existing), /** @type {Record<string, unknown>} */ (value));
      } else {
        target[key] = mergeConfigPatches({}, /** @type {Record<string, unknown>} */ (value));
      }
    } else if (Array.isArray(value)) {
      target[key] = [...value];
    } else {
      // Scalars AND nulls: later wins, nulls preserved verbatim.
      target[key] = value;
    }
  }
  return target;
}

/** One TOML string-scan step at `text[i]`: quote state is `''` (outside any
 *  string), `"`/`'` (single-line basic/literal), or `"""`/`'''` (multiline).
 *  Returns the next state and how many chars to advance. Escapes consume the
 *  next char inside basic strings only (literal strings have none); a
 *  multiline string closes only on its matching triple delimiter, so a
 *  lone `'`/`"` inside `'''…'''`/`"""…"""` content never toggles state.
 *  @param {string} quote @param {string} text @param {number} i
 *  @returns {[string, number]} */
function tomlQuoteStep(quote, text, i) {
  const ch = text[i];
  if (quote === '"""' || quote === "'''") {
    if (ch === quote[0]) {
      // A run at the end of a multiline string: 3 quotes close it, but
      // 4-5 trailing quotes are 1-2 CONTENT quotes plus the closing
      // triple (`'''x''''` ends with a literal `'`). Consume the whole
      // 4/5 run as the close — leaving the extra quote(s) outside would
      // re-open a phantom string and swallow the rest of the line. A
      // run of 6+ closes at the first triple (the rest re-opens).
      let run = 0;
      while (text[i + run] === ch) run += 1;
      if (run >= 3) return ['', run >= 6 ? 3 : run];
    }
    if (quote === '"""' && ch === '\\' && i + 1 < text.length) return [quote, 2];
    return [quote, 1];
  }
  if (quote) {
    if (ch === '\\' && quote === '"') return [quote, i + 1 < text.length ? 2 : 1];
    if (ch === quote) return ['', 1];
    return [quote, 1];
  }
  if (text.startsWith('"""', i)) return ['"""', 3];
  if (text.startsWith("'''", i)) return ["'''", 3];
  if (ch === '"' || ch === "'") return [ch, 1];
  return ['', 1];
}
/** Split `text` on `separator` occurrences that sit outside strings and
 *  nested brackets — the TOML array/inline-table splitter.
 *  @param {string} text @param {string} separator @returns {string[]} */
function splitTopLevel(text, separator) {
  const parts = [];
  let depth = 0;
  let quote = '';
  let start = 0;
  for (let i = 0; i < text.length; i += 1) {
    const ch = text[i];
    if (quote) {
      const [nextQuote, advance] = tomlQuoteStep(quote, text, i);
      quote = nextQuote;
      i += advance - 1;
      continue;
    }
    if (ch === '"' || ch === "'") {
      const [nextQuote, advance] = tomlQuoteStep(quote, text, i);
      quote = nextQuote;
      i += advance - 1;
    }
    else if (ch === '[' || ch === '{') depth += 1;
    else if (ch === ']' || ch === '}') depth -= 1;
    else if (ch === separator && depth === 0) {
      parts.push(text.slice(start, i));
      start = i + 1;
    }
  }
  parts.push(text.slice(start));
  return parts;
}
/** @param {string} text @returns {unknown} */
function parseTomlScalarOrComposite(text) {
  const value = text.trim();
  if (!value) throw new Error('unsupported TOML empty value (minimal TOML subset)');
  // Multiline literal string: content between the triple quotes is taken
  // verbatim (no escapes); an immediate newline after the opening
  // delimiter is trimmed (TOML spec). Checked before the single-line
  // literal branch, which would otherwise peel only one quote each side.
  if (value.startsWith("'''")) {
    if (value.length < 6 || !value.endsWith("'''")) {
      throw new Error(`unsupported TOML multiline literal string ${value} (unterminated or trailing content, minimal TOML subset)`);
    }
    let inner = value.slice(3, -3);
    if (inner.startsWith('\r\n')) inner = inner.slice(2);
    else if (inner.startsWith('\n')) inner = inner.slice(1);
    return inner;
  }
  if (value.startsWith('"')) {
    try { return JSON.parse(value); } catch { throw new Error(`unsupported TOML string ${value} (minimal TOML subset)`); }
  }
  if (value.startsWith("'")) {
    // Single-line literal: the closing quote must be the last char and
    // the content may not contain a quote (a quote inside means the
    // string already closed and the rest is trailing junk).
    if (value.length < 2 || !value.endsWith("'") || value.slice(1, -1).includes("'")) {
      throw new Error(`unsupported TOML string ${value} (unterminated or trailing content, minimal TOML subset)`);
    }
    return value.slice(1, -1);
  }
  if (value === 'true') return true;
  if (value === 'false') return false;
  if (value.startsWith('[')) {
    if (!value.endsWith(']')) {
      throw new Error(`unsupported TOML array ${value} (truncated or trailing content, minimal TOML subset)`);
    }
    const inner = value.slice(1, -1).trim();
    if (!inner) return [];
    const parts = splitTopLevel(inner, ',').map((p) => p.trim());
    // A trailing comma yields one final empty part (allowed in TOML
    // arrays); any other empty element (`[1,,2]`, `[,1]`) is an error.
    if (parts.length > 0 && parts[parts.length - 1] === '') parts.pop();
    if (parts.some((p) => p.length === 0)) {
      throw new Error(`unsupported TOML array ${value} (empty element, minimal TOML subset)`);
    }
    return parts.map(parseTomlScalarOrComposite);
  }
  if (value.startsWith('{')) {
    if (!value.endsWith('}')) {
      throw new Error(`unsupported TOML inline table ${value} (truncated or trailing content, minimal TOML subset)`);
    }
    const inner = value.slice(1, -1).trim();
    /** @type {Record<string, unknown>} */
    const out = {};
    if (inner) {
      for (const part of splitTopLevel(inner, ',')) {
        // Quote-aware `=` search (mirrors the top-level key=value scan
        // in parseTomlMinimal): a quoted key may itself contain `=`
        // (`"a=b" = 1`), so the separator is the first `=` OUTSIDE any
        // quoted string. Basic strings (") escape with backslash;
        // literal strings (') do not.
        let eq = -1;
        let eqQuote = '';
        for (let ei = 0; ei < part.length; ei += 1) {
          const ech = part[ei];
          if (eqQuote) {
            const [nextQuote, advance] = tomlQuoteStep(eqQuote, part, ei);
            eqQuote = nextQuote;
            ei += advance - 1;
            continue;
          }
          if (ech === '"' || ech === "'") {
            const [nextQuote, advance] = tomlQuoteStep(eqQuote, part, ei);
            eqQuote = nextQuote;
            ei += advance - 1;
            continue;
          }
          if (ech === '=') { eq = ei; break; }
        }
        if (eq < 0) throw new Error(`unsupported TOML inline-table entry "${part.trim()}" (minimal TOML subset)`);
        // No quote pre-strip here: stripping a whole-key quoted
        // spelling (`"a.b" = 1`) before the segment split would turn
        // the single literal dotted key into nested tables.
        // `assignTomlKeys`/`tomlKeySegments` split quote-aware and
        // decode each segment (see `decodeTomlKeySegment`).
        const key = part.slice(0, eq).trim();
        assignTomlKeys(out, key, parseTomlScalarOrComposite(part.slice(eq + 1)));
      }
    }
    return out;
  }
  // Prefixed integers (0x/0o/0b): strip ALL underscores in the digit part
  // (stripping only the first truncated 0xff_ff_ff… at the second `_`).
  // Underscores must sit BETWEEN digits (TOML rule): a leading, trailing
  // or doubled underscore (`0x_`, `0x1__2`, `0x1_`) is an invalid number,
  // never a silent NaN/`parseInt` truncation — the digit-part pattern
  // `d(_?d)*` enforces exactly that.
  const prefixedInt = /^([+-]?)(0x[0-9a-fA-F](?:_?[0-9a-fA-F])*|0o[0-7](?:_?[0-7])*|0b[01](?:_?[01])*)$/.exec(value);
  if (prefixedInt) {
    const radix = prefixedInt[2][1] === 'x' ? 16 : prefixedInt[2][1] === 'o' ? 8 : 2;
    const magnitude = Number.parseInt(prefixedInt[2].slice(2).replaceAll('_', ''), radix);
    return prefixedInt[1] === '-' ? -magnitude : magnitude;
  }
  if (/^[+-]?\d(?:_?\d)*(?:\.\d(?:_?\d)*)?(?:[eE][+-]?\d(?:_?\d)*)?$/.test(value)) return Number(value.replaceAll('_', ''));
  // Numeric-looking but invalid (bad underscore placement: `_`, `1__2`,
  // `1_`, `1_.5`, `0x_`, `0o8`, …): reject outright instead of falling
  // through to the bare-token literal below, which would silently keep
  // the misspelling as a string/config value.
  if (/^[+-]?(?:0[xob][\dA-Za-z_]*|[\d_][\d_]*(?:\.[\d_]*)?(?:[eE][+-]?[\d_]*)?)$/.test(value)) {
    throw new Error(`unsupported TOML number ${value} (invalid digit/underscore placement, minimal TOML subset)`);
  }
  // Bare tokens (datetimes and other TOML scalars a config may carry):
  // keep the literal text rather than guessing a conversion — but only a
  // single bare token: whitespace inside the value is trailing junk
  // (`1 garbage`, `true false`), except the space separator of an
  // RFC 3339 datetime (`1979-05-27 07:32:00`).
  if (/\s/.test(value)) {
    if (/^\d{4}-\d{2}-\d{2}[Tt ]\d{2}:\d{2}:\d{2}(?:\.\d+)?(?:[Zz]|[+-]\d{2}:\d{2})?$/.test(value)) return value;
    throw new Error(`unsupported TOML value ${value} (trailing content after the value, minimal TOML subset)`);
  }
  if (!/^[A-Za-z0-9_+.:-]+$/.test(value)) {
    throw new Error(`unsupported TOML value ${value} (minimal TOML subset)`);
  }
  return value;
}
/** One dotted-key segment, quote-decoded: a basic-string segment
 *  (`"a.b"`, `"a\"b"`, `"\u0061"`) decodes its TOML escapes instead
 *  of keeping the raw backslashes, a literal-string segment
 *  (`'a.b'`) is verbatim, and a bare segment passes through. A
 *  quoted segment must span the whole segment (a closing quote
 *  before the end, an unterminated quote, or an invalid escape is
 *  unsupported rather than silently kept as data).
 *  @param {string} rawSeg @returns {string} */
function decodeTomlKeySegment(rawSeg) {
  const seg = rawSeg.trim();
  if (seg.startsWith('"')) {
    let closed = -1;
    for (let i = 1; i < seg.length; i += 1) {
      if (seg[i] === '\\') { i += 1; continue; }
      if (seg[i] === '"') { closed = i; break; }
    }
    if (closed !== seg.length - 1) {
      throw new Error(`unsupported TOML key segment "${seg}" (unterminated or trailing content, minimal TOML subset)`);
    }
    const inner = seg.slice(1, -1);
    let out = '';
    for (let j = 0; j < inner.length; j += 1) {
      const ch = inner[j];
      if (ch !== '\\') { out += ch; continue; }
      const esc = inner[j + 1];
      const simple = { b: '\b', t: '\t', n: '\n', f: '\f', r: '\r', '"': '"', '\\': '\\' }[esc];
      if (simple !== undefined) { out += simple; j += 1; continue; }
      if (esc === 'u' || esc === 'U') {
        const digits = esc === 'u' ? 4 : 8;
        const hex = inner.slice(j + 2, j + 2 + digits);
        if (hex.length !== digits || !/^[0-9a-fA-F]+$/.test(hex)) {
          throw new Error(`unsupported TOML key segment "${seg}" (invalid \\${esc} escape, minimal TOML subset)`);
        }
        const cp = Number.parseInt(hex, 16);
        if (cp > 0x10ffff || (cp >= 0xd800 && cp <= 0xdfff)) {
          throw new Error(`unsupported TOML key segment "${seg}" (invalid \\${esc} codepoint, minimal TOML subset)`);
        }
        out += String.fromCodePoint(cp);
        j += 1 + digits;
        continue;
      }
      throw new Error(`unsupported TOML key segment "${seg}" (invalid escape \\${esc ?? ''}, minimal TOML subset)`);
    }
    return out;
  }
  if (seg.startsWith("'")) {
    if (seg.length < 2 || !seg.endsWith("'") || seg.slice(1, -1).includes("'")) {
      throw new Error(`unsupported TOML key segment "${seg}" (unterminated or trailing content, minimal TOML subset)`);
    }
    return seg.slice(1, -1);
  }
  return seg;
}
/** @param {string} dottedKey @returns {string[]} */
function tomlKeySegments(dottedKey) {
  const segments = splitTopLevel(dottedKey, '.').map((k) => decodeTomlKeySegment(k));
  // An empty segment (`a..b`, `.a`, `a.`, `a. .b`, a quoted `""`) is an
  // invalid TOML key — filtering it out silently rewrites the key the
  // config actually carries. Reject instead.
  if (segments.some((k) => k.length === 0)) {
    throw new Error(`unsupported TOML key "${dottedKey}" (empty TOML key segment, minimal TOML subset)`);
  }
  return segments;
}
/** @param {Record<string, unknown>} target @param {string} dottedKey @param {unknown} value */
function assignTomlKeys(target, dottedKey, value) {
  const keys = tomlKeySegments(dottedKey);
  if (!keys.length) throw new Error('unsupported empty TOML key (minimal TOML subset)');
  // Prototype-polluting segments are skipped whole, exactly like the JSON
  // merge above: walking `__proto__`/`constructor.prototype` here would
  // mutate Object.prototype for the whole process.
  if (keys.some((k) => PROTO_KEYS.has(k))) return;
  let node = target;
  for (const key of keys.slice(0, -1)) {
    let existing = node[key];
    // An ARRAY intermediate (from a `[[a.b]]` header) descends into its
    // LAST element — TOML dotted keys after an array-of-tables header
    // address the newest element, not a fresh table replacing the array.
    if (Array.isArray(existing)) {
      if (!existing.length) existing.push({});
      node = /** @type {Record<string, unknown>} */ (existing[existing.length - 1]);
      continue;
    }
    if (existing === null || typeof existing !== 'object') node[key] = {};
    node = /** @type {Record<string, unknown>} */ (node[key]);
  }
  node[keys[keys.length - 1]] = value;
}
/** Resolve (creating if needed) the table for a `[a.b]` header WITHOUT
 *  clobbering an existing table: `[a.b]` already populated `a`, so a later
 *  `[a]` header must merge into that object, not replace it. An ARRAY
 *  intermediate (from a `[[a.b]]` header) descends into its LAST element,
 *  like TOML: `[fruits.physical]` after `[[fruits]]` addresses the newest
 *  fruit's physical table, never a replacement object that would orphan
 *  the array. A header with a prototype-polluting segment is rejected
 *  outright — silently skipping it would spill its following keys into
 *  the previous scope.
 *  @param {Record<string, unknown>} target @param {string} dottedKey
 *  @returns {Record<string, unknown>} */
function ensureTomlTable(target, dottedKey) {
  const keys = tomlKeySegments(dottedKey);
  if (!keys.length) throw new Error('unsupported empty TOML table header (minimal TOML subset)');
  if (keys.some((k) => PROTO_KEYS.has(k))) {
    throw new Error(`unsupported TOML table header "${dottedKey}": prototype-polluting segments are rejected`);
  }
  let node = target;
  for (const key of keys) {
    const existing = node[key];
    if (Array.isArray(existing)) {
      if (!existing.length) existing.push({});
      const last = existing[existing.length - 1];
      if (last === null || typeof last !== 'object' || Array.isArray(last)) node[key] = [{}];
      node = /** @type {Record<string, unknown>} */ ((/** @type {unknown[]} */ (node[key]))[(/** @type {unknown[]} */ (node[key])).length - 1]);
      continue;
    }
    if (existing === null || typeof existing !== 'object') node[key] = {};
    node = /** @type {Record<string, unknown>} */ (node[key]);
  }
  return node;
}
/** Resolve (creating/appending as needed) the newest element for a
 *  `[[a.b]]` array-of-tables header: the final segment is an ARRAY that
 *  grows one fresh object per header occurrence, and intermediate
 *  segments walk into the LAST element when they are arrays (so
 *  `[[fruits]]` followed by `[[fruits.variety]]` nests under the latest
 *  fruit). A header with a prototype-polluting segment is rejected,
 *  like table headers. Returns the new element as the current scope.
 *  @param {Record<string, unknown>} target @param {string} dottedKey
 *  @returns {Record<string, unknown>} */
function ensureTomlArrayTable(target, dottedKey) {
  const keys = tomlKeySegments(dottedKey);
  if (!keys.length) throw new Error('unsupported empty TOML array-of-tables header (minimal TOML subset)');
  if (keys.some((k) => PROTO_KEYS.has(k))) {
    throw new Error(`unsupported TOML array-of-tables header "${dottedKey}": prototype-polluting segments are rejected`);
  }
  /** @param {unknown} node @returns {Record<string, unknown>} */
  const asTable = (node) => {
    if (Array.isArray(node)) {
      if (!node.length) node.push({});
      const last = node[node.length - 1];
      if (last === null || typeof last !== 'object' || Array.isArray(last)) throw new Error(`unsupported TOML array-of-tables header "${dottedKey}": array element is not a table (minimal TOML subset)`);
      return /** @type {Record<string, unknown>} */ (last);
    }
    if (node === null || typeof node !== 'object') throw new Error(`unsupported TOML array-of-tables header "${dottedKey}": intermediate value is not a table (minimal TOML subset)`);
    return /** @type {Record<string, unknown>} */ (node);
  };
  let node = target;
  for (const key of keys.slice(0, -1)) {
    const existing = node[key];
    if (existing === undefined) node[key] = {};
    node = asTable(node[key]);
  }
  const lastKey = keys[keys.length - 1];
  const existing = node[lastKey];
  if (existing === undefined) {
    /** @type {Array<Record<string, unknown>>} */
    const arr = [{}];
    node[lastKey] = arr;
    return arr[0];
  }
  if (Array.isArray(existing)) {
    /** @type {Record<string, unknown>} */
    const obj = {};
    existing.push(obj);
    return obj;
  }
  throw new Error(`unsupported TOML array-of-tables header "${dottedKey}": "${lastKey}" is already a ${existing === null ? 'null' : typeof existing}, not an array of tables (minimal TOML subset)`);
}
/** Strip a `#` comment that sits outside any string (per physical line).
 *  `state.triple` carries an open multiline delimiter (`"""`/`'''`) across
 *  lines: content lines of a multiline string are kept verbatim (a `#`
 *  there is string content, never a comment), and scanning resumes after
 *  the closing triple on the line that carries it.
 *  @param {string} line @param {{ triple: string }} state @returns {string} */
function stripTomlComment(line, state) {
  let quote = '';
  let triple = state.triple;
  for (let i = 0; i < line.length; i += 1) {
    const ch = line[i];
    if (triple) {
      if (line.startsWith(triple, i)) {
        // Consume a 4-5 quote trailing run whole (content quotes plus
        // the closing triple), mirroring `tomlQuoteStep`.
        let run = 0;
        while (line[i + run] === triple[0]) run += 1;
        triple = '';
        i += (run >= 6 ? 3 : run) - 1;
      }
      continue;
    }
    if (quote) {
      const [nextQuote, advance] = tomlQuoteStep(quote, line, i);
      quote = nextQuote;
      i += advance - 1;
      continue;
    }
    if (line.startsWith('"""', i) || line.startsWith("'''", i)) {
      triple = line.slice(i, i + 3);
      i += 2;
      continue;
    }
    if (ch === '"' || ch === "'") quote = ch;
    else if (ch === '#') { state.triple = triple; return line.slice(0, i); }
  }
  state.triple = triple;
  return line;
}
/** Minimal TOML subset sufficient for Tauri config files: table headers
 *  (`[a.b]`), `key = value` with strings/numbers/booleans/arrays/inline
 *  tables (possibly spanning lines), dotted keys, and `#` comments.
 *  Anything outside that subset fails with an explicit limitation error
 *  instead of being silently misread.
 *  @param {string} text @param {string} label @returns {Record<string, unknown>} */
function parseTomlMinimal(text, label) {
  /** @type {Record<string, unknown>} */
  const root = {};
  let current = root;
  const commentState = { triple: '' };
  const lines = text.split(/\r?\n/).map((line) => stripTomlComment(line, commentState));
  let pending = '';
  /** @param {string} line */
  const flushLine = (line) => {
    const trimmed = line.trim();
    if (!trimmed) return;
    if (trimmed.startsWith('[[') && trimmed.endsWith(']]')) {
      // Array-of-tables: APPEND a fresh element (never clobber prior ones).
      current = ensureTomlArrayTable(root, trimmed.slice(2, -2).trim());
      return;
    }
    if (trimmed.startsWith('[') && trimmed.endsWith(']')) {
      // Merge into the existing table object when the header re-opens one
      // already populated by a subtable/dotted keys — never clobber it.
      current = ensureTomlTable(root, trimmed.slice(1, -1).trim());
      return;
    }
    // Quote-aware `=` search: a quoted key may itself contain `=`
    // (`"a=b" = 1`, `'a=b' = 1`) — the first `=` OUTSIDE any quoted
    // string is the key/value separator. Basic strings (") escape
    // with backslash; literal strings (') do not.
    let eq = -1;
    let eqQuote = '';
    for (let ei = 0; ei < trimmed.length; ei += 1) {
      const ech = trimmed[ei];
      if (eqQuote) {
        const [nextQuote, advance] = tomlQuoteStep(eqQuote, trimmed, ei);
        eqQuote = nextQuote;
        ei += advance - 1;
        continue;
      }
      if (ech === '"' || ech === "'") {
        const [nextQuote, advance] = tomlQuoteStep(eqQuote, trimmed, ei);
        eqQuote = nextQuote;
        ei += advance - 1;
        continue;
      }
      if (ech === '=') { eq = ei; break; }
    }
    if (eq < 0) throw new Error(`${label}: unsupported TOML line "${trimmed}" (minimal TOML subset)`);
    assignTomlKeys(current, trimmed.slice(0, eq).trim(), parseTomlScalarOrComposite(trimmed.slice(eq + 1)));
  };
  for (const line of lines) {
    pending = pending ? `${pending}\n${line}` : line;
    // A logical line is complete only when brackets balance outside strings.
    let depth = 0;
    let quote = '';
    for (let i = 0; i < pending.length; i += 1) {
      const ch = pending[i];
      if (quote) {
        const [nextQuote, advance] = tomlQuoteStep(quote, pending, i);
        quote = nextQuote;
        i += advance - 1;
        continue;
      }
      if (ch === '"' || ch === "'") {
        const [nextQuote, advance] = tomlQuoteStep(quote, pending, i);
        quote = nextQuote;
        i += advance - 1;
      }
      else if (ch === '[' || ch === '{') depth += 1;
      else if (ch === ']' || ch === '}') depth -= 1;
    }
    if (depth < 0) {
      throw new Error(`${label}: unbalanced TOML brackets/braces in "${pending.trim()}" (minimal TOML subset)`);
    }
    if (depth <= 0 && !quote) {
      flushLine(pending);
      pending = '';
    }
  }
  // Anything left unflushed is truncated by definition (the loop above
  // only carries a line forward while a bracket depth is open or a
  // string is unterminated): an explicit error, never a bare-token
  // flush that silently misreads `[1, 2` or `'abc` as a literal value.
  if (pending.trim()) {
    throw new Error(`${label}: truncated TOML value (unterminated string or unbalanced brackets): "${pending.trim()}" (minimal TOML subset)`);
  }
  return root;
}
/** Minimal JSON5 fallback: strip comments (string-aware), drop trailing
 *  commas, convert single-quoted strings and unquoted keys, then strict
 *  JSON.parse. Input outside that subset fails with an explicit
 *  limitation error rather than a bare JSON syntax error.
 *  @param {string} text @param {string} label @returns {unknown} */
function parseJson5Minimal(text, label) {
  // A leading BOM (U+FEFF, from a UTF-8 editor) is not JSON/JSON5
  // syntax: strip it up front so the strict parse and every subset
  // transform below see the same text.
  if (text.charCodeAt(0) === 0xFEFF) text = text.slice(1);
  try { return JSON.parse(text); } catch { /* fall through to the subset transforms */ }
  let withoutComments = '';
  let quote = '';
  for (let i = 0; i < text.length; i += 1) {
    const ch = text[i];
    const next = text[i + 1] ?? '';
    if (quote) {
      withoutComments += ch;
      if (ch === '\\') { withoutComments += next; i += 1; }
      else if (ch === quote) quote = '';
      continue;
    }
    if (ch === '"' || ch === "'") { quote = ch; withoutComments += ch; continue; }
    if (ch === '/' && next === '/') { while (i < text.length && text[i] !== '\n') i += 1; withoutComments += '\n'; continue; }
    if (ch === '/' && next === '*') {
      i += 2;
      while (i < text.length && !(text[i] === '*' && text[i + 1] === '/')) i += 1;
      if (i >= text.length) {
        throw new Error(`${label}: unterminated block comment in JSON5 (minimal subset)`);
      }
      i += 1;
      withoutComments += ' ';
      continue;
    }
    withoutComments += ch;
  }
  // Scanner-based subset transforms (NOT regexes over the whole text):
  // a regex pass cannot tell string content from syntax — `'(?:...)*'`
  // matches apostrophes INSIDE double-quoted strings ("it's"), and the
  // trailing-comma / unquoted-key patterns rewrite commas and
  // `word:`-shaped text inside string values ("a,}", "{k: v}"). Both
  // passes below track double-quoted strings and only transform outside
  // them.
  let noSingleQuotes = '';
  for (let i = 0; i < withoutComments.length; i += 1) {
    const ch = withoutComments[i];
    if (ch === '"') {
      // Double-quoted string: copy through, DECODING the JSON5-only
      // escapes JSON.parse rejects (\xHH, \v, \u{...}, \' and \0) into
      // JSON-safe spellings in place; strict-JSON escapes (\n, \uHHHH,
      // \\, \") pass through verbatim. Previously these were copied
      // verbatim, so valid JSON5 like "a\x41b" or "a\vb" failed the
      // final JSON.parse even though the single-quoted decoder below
      // already handled the same escape set.
      noSingleQuotes += ch;
      i += 1;
      while (i < withoutComments.length) {
        const c = withoutComments[i];
        if (c === '\\' && i + 1 < withoutComments.length) {
          const esc = withoutComments[i + 1];
          if (esc === 'v') { noSingleQuotes += '\\u000b'; i += 2; continue; }
          if (esc === 'x') {
            const hex = withoutComments.slice(i + 2, i + 4);
            if (!/^[0-9a-fA-F]{2}$/.test(hex)) throw new Error(`${label}: invalid JSON5 \\x escape in a double-quoted string (minimal subset)`);
            noSingleQuotes += `\\u00${hex.toLowerCase()}`;
            i += 4;
            continue;
          }
          if (esc === 'u' && withoutComments[i + 2] === '{') {
            const close = withoutComments.indexOf('}', i + 3);
            const hex = close < 0 ? '' : withoutComments.slice(i + 3, close);
            const cp = /^[0-9a-fA-F]+$/.test(hex) ? Number.parseInt(hex, 16) : NaN;
            if (close < 0 || !Number.isFinite(cp) || cp > 0x10ffff) throw new Error(`${label}: invalid JSON5 \\u{...} escape in a double-quoted string (minimal subset)`);
            noSingleQuotes += JSON.stringify(String.fromCodePoint(cp)).slice(1, -1);
            i = close + 1;
            continue;
          }
          if (esc === "'") { noSingleQuotes += "'"; i += 2; continue; }
          if (esc === '0' && !/[0-9]/.test(withoutComments[i + 2] ?? '')) { noSingleQuotes += '\\u0000'; i += 2; continue; }
          if (esc === '\n' || esc === '\u2028' || esc === '\u2029') { i += 2; continue; } // line continuation: dropped
          if (esc === '\r') { i += withoutComments[i + 2] === '\n' ? 3 : 2; continue; }
          if (/[0-9]/.test(esc)) {
            // DecimalDigit escapes are EscapeCharacters, not
            // NonEscapeCharacters (only \0 — handled above, and only
            // when not followed by a digit — is valid): \1..\9 remain
            // invalid in a double-quoted string, exactly as the
            // single-quoted path below rejects them.
            throw new Error(`${label}: invalid JSON5 \\${esc} escape in a double-quoted string (minimal subset)`);
          }
          if (!'"\\/bfnrtu'.includes(esc)) {
            // JSON5 NonEscapeCharacter: a backslash before any other
            // character stands for that character literally (\a, \e,
            // \q, …). Emit it JSON-safely instead of copying the
            // backslash through for strict JSON.parse to reject.
            noSingleQuotes += JSON.stringify(esc).slice(1, -1);
            i += 2;
            continue;
          }
          noSingleQuotes += c + esc;
          i += 2;
          continue;
        }
        noSingleQuotes += c;
        i += 1;
        if (c === '"') break;
      }
      i -= 1;
      continue;
    }
    if (ch === "'") {
      // Single-quoted string (outside any double-quoted string): decode
      // the subset escapes and re-emit as a JSON string.
      let value = '';
      i += 1;
      let closed = false;
      while (i < withoutComments.length) {
        const c = withoutComments[i];
        if (c === "'") { closed = true; break; }
        if (c === '\\' && i + 1 < withoutComments.length) {
          // Full JSON5 single-quote escape set: \b \f \n \r \t \v \0
          // (not followed by a digit), \xHH, \uHHHH, \u{H...}, line
          // continuations (backslash + LF/CR/CRLF/LS/PS dropped), and
          // any other escaped char as itself (\' \\ \/ …).
          const esc = withoutComments[i + 1];
          if (esc === 'b') { value += '\b'; i += 2; }
          else if (esc === 'f') { value += '\f'; i += 2; }
          else if (esc === 'n') { value += '\n'; i += 2; }
          else if (esc === 'r') { value += '\r'; i += 2; }
          else if (esc === 't') { value += '\t'; i += 2; }
          else if (esc === 'v') { value += '\v'; i += 2; }
          else if (esc === '0') {
            // JSON5: \0 is only the NUL escape when NOT followed by a
            // digit (`'\01'`/`'\08'` are octal-style escapes JSON5
            // forbids) — reject instead of silently decoding NUL + digit.
            if (/[0-9]/.test(withoutComments[i + 2] ?? '')) throw new Error(`${label}: invalid JSON5 \\0 escape followed by a digit in a single-quoted string (minimal subset)`);
            value += '\u0000'; i += 2;
          }
          else if (esc === 'x') {
            const hex = withoutComments.slice(i + 2, i + 4);
            if (!/^[0-9a-fA-F]{2}$/.test(hex)) throw new Error(`${label}: invalid JSON5 \\x escape in a single-quoted string (minimal subset)`);
            value += String.fromCharCode(Number.parseInt(hex, 16));
            i += 4;
          } else if (esc === 'u' && withoutComments[i + 2] === '{') {
            const close = withoutComments.indexOf('}', i + 3);
            const hex = close < 0 ? '' : withoutComments.slice(i + 3, close);
            const cp = /^[0-9a-fA-F]+$/.test(hex) ? Number.parseInt(hex, 16) : NaN;
            if (close < 0 || !Number.isFinite(cp) || cp > 0x10ffff) throw new Error(`${label}: invalid JSON5 \\u{...} escape in a single-quoted string (minimal subset)`);
            value += String.fromCodePoint(cp);
            i = close + 1;
          } else if (esc === 'u') {
            const hex = withoutComments.slice(i + 2, i + 6);
            if (!/^[0-9a-fA-F]{4}$/.test(hex)) throw new Error(`${label}: invalid JSON5 \\u escape in a single-quoted string (minimal subset)`);
            value += String.fromCharCode(Number.parseInt(hex, 16));
            i += 6;
          } else if (esc === '\n' || esc === '\u2028' || esc === '\u2029') {
            i += 2; // line continuation: dropped
          } else if (esc === '\r') {
            i += withoutComments[i + 2] === '\n' ? 3 : 2; // CRLF/CR continuation: dropped
          } else if (/[1-9]/.test(esc)) {
            // JSON5 has no octal/backreference escapes: \1..\9 are
            // EscapeCharacter digits, not NonEscapeCharacters, so
            // they are invalid in a string (as strict JSON rejects
            // them in the double-quoted path via JSON.parse).
            throw new Error(`${label}: invalid JSON5 \\${esc} escape in a single-quoted string (minimal subset)`);
          } else {
            value += esc;
            i += 2;
          }
          continue;
        }
        value += c;
        i += 1;
      }
      noSingleQuotes += closed ? JSON.stringify(value) : `'${value}`;
      continue;
    }
    noSingleQuotes += ch;
  }
  let normalized = '';
  let lastSignificant = '';
  for (let i = 0; i < noSingleQuotes.length; i += 1) {
    const ch = noSingleQuotes[i];
    if (ch === '"') {
      // String content is never rewritten (commas, `key:` shapes, …).
      normalized += ch;
      i += 1;
      while (i < noSingleQuotes.length) {
        const c = noSingleQuotes[i];
        normalized += c;
        if (c === '\\' && i + 1 < noSingleQuotes.length) { normalized += noSingleQuotes[i + 1]; i += 2; continue; }
        i += 1;
        if (c === '"') break;
      }
      i -= 1;
      lastSignificant = '"';
      continue;
    }
    if (ch === ',') {
      // Trailing comma (outside strings): drop when the next
      // non-whitespace char closes an object/array.
      let j = i + 1;
      while (j < noSingleQuotes.length && /\s/.test(noSingleQuotes[j])) j += 1;
      if (noSingleQuotes[j] === '}' || noSingleQuotes[j] === ']') continue;
      normalized += ch;
      lastSignificant = ch;
      continue;
    }
    if (/[A-Za-z_$]/.test(ch) && (lastSignificant === '' || lastSignificant === '{' || lastSignificant === ',')) {
      // Candidate unquoted key: identifier followed (after optional
      // whitespace) by ':'. Quote it; anything else passes through.
      let j = i;
      while (j < noSingleQuotes.length && /[A-Za-z0-9_$]/.test(noSingleQuotes[j])) j += 1;
      let k = j;
      while (k < noSingleQuotes.length && /\s/.test(noSingleQuotes[k])) k += 1;
      if (noSingleQuotes[k] === ':') {
        normalized += JSON.stringify(noSingleQuotes.slice(i, j));
        lastSignificant = '"';
        i = j - 1;
        continue;
      }
    }
    normalized += ch;
    if (!/\s/.test(ch)) lastSignificant = ch;
  }
  try {
    return JSON.parse(normalized);
  } catch (err) {
    fail(`${label} is not valid JSON/JSON5: ${err instanceof Error ? err.message : String(err)} (release.mjs reads JSON5 via a minimal subset: comments, trailing commas, single-quoted strings, unquoted keys — convert exotic JSON5 to JSON).`);
  }
}
/** Parse a config file's text by extension (`.json` JSON5-first like
 *  `.json5` — the Tauri CLI parses config files as JSON5 in either
 *  spelling, strict JSON included via the subset's fast path — and
 *  `.toml` via the minimal subset above), failing explicitly otherwise.
 *  @param {string} text @param {string} ext @param {string} label @returns {unknown} */
function parseConfigTextByExt(text, ext, label) {
  if (ext === '.toml') {
    try {
      return parseTomlMinimal(text, label);
    } catch (err) {
      fail(`${label} is not valid TOML: ${err instanceof Error ? err.message : String(err)} (release.mjs reads TOML via a minimal subset: tables, key=value scalars/arrays/inline tables — convert exotic TOML to JSON).`);
    }
  }
  if (ext === '.json5' || ext === '.json') return parseJson5Minimal(text, label);
  fail(`${label} has unsupported config extension "${ext}": release.mjs reads .json/.json5/.toml config files.`);
}
/** Cargo config files in Cargo's lookup order: walking up from the crate
 *  dir (`src-tauri`) through the repo root and EVERY ancestor above it to
 *  the filesystem root, then `$CARGO_HOME` (default `~/.cargo`). Within
 *  each directory the choice is EXCLUSIVE: the extensionless
 *  `.cargo/config`, when present, shadows `.cargo/config.toml` in that
 *  directory ENTIRELY (Cargo reads only the extensionless file there) —
 *  merging keys across the pair would let a shadowed `.toml` supply a
 *  `target-dir` the extensionless file never declared. */
function cargoConfigCandidates() {
  /** @type {string[]} */
  const candidates = [];
  /** @param {string} cargoDir */
  const pushExclusive = (cargoDir) => {
    const plain = join(cargoDir, 'config');
    candidates.push(existsSync(plain) ? plain : join(cargoDir, 'config.toml'));
  };
  let dir = join(root, 'src-tauri');
  for (;;) {
    pushExclusive(join(dir, '.cargo'));
    const parent = dirname(dir);
    if (parent === dir) break;
    dir = parent;
  }
  const cargoHomeEnv = process.env.CARGO_HOME?.trim();
  // A relative CARGO_HOME resolves against the src-tauri dir (Cargo's
  // working dir for this build), not this script's invocation CWD.
  const cargoHome = cargoHomeEnv ? resolve(join(root, 'src-tauri'), cargoHomeEnv) : join(homedir(), '.cargo');
  pushExclusive(cargoHome);
  return [...new Set(candidates)];
}
/** `include` entries declared by a parsed Cargo config, in the shapes
 *  Cargo accepts: a top-level `include = ["…", …]` array, an
 *  `[include] path = "…"` / `path = ["…", …]` table, or an array of
 *  inline tables carrying `path` and optional `optional = true`.
 *  Relative paths resolve against the including file's directory.
 *  `~/` is NOT expanded to the home directory: Cargo treats it as a
 *  literal relative path (`<dir>/~/…`), and so does this resolver.
 *  `optional: true` entries are
 *  honoured by the caller: a MISSING optional file is silently skipped
 *  instead of failing the build (Cargo semantics).
 *  @param {Record<string, unknown>} parsed @param {string} fromPath
 *  @returns {Array<{ path: string, optional: boolean }>} */
function cargoConfigIncludePaths(parsed, fromPath) {
  /** @type {Array<{ path: string, optional: boolean }>} */
  const entries = [];
  /** @param {string} raw @param {boolean} optional */
  const push = (raw, optional) => {
    const trimmed = raw.trim();
    // Literal join, like Cargo: `~/…` stays a relative `~` component
    // under the including file's directory (no home expansion).
    entries.push({ path: resolve(dirname(fromPath), trimmed), optional });
  };
  /** @param {unknown} value @param {boolean} [inheritedOptional] */
  const collect = (value, inheritedOptional = false) => {
    if (typeof value === 'string') {
      if (value.trim()) push(value, inheritedOptional);
    } else if (Array.isArray(value)) {
      for (const entry of value) collect(entry, inheritedOptional);
    } else if (value && typeof value === 'object') {
      const table = /** @type {Record<string, unknown>} */ (value);
      collect(table.path, inheritedOptional || table.optional === true);
    }
  };
  collect(parsed.include);
  return entries;
}
/** `build.target` / `build.target-dir` from Cargo config files, read with
 *  the minimal TOML subset. Each key is resolved independently in lookup
 *  order (a closer file that omits a key does not block a farther file
 *  that sets it — Cargo merges config files); `build.target` may be an
 *  ARRAY (Cargo builds every listed triple) — Tauri builds one, so the
 *  first entry is the one this manifest can name. A relative
 *  `build.target-dir` resolves against the parent of the `.cargo`
 *  directory the value came from (Cargo's config-relative paths; for
 *  `$CARGO_HOME/config` that is CARGO_HOME's parent). */
function cargoConfigBuildValues() {
  /** @type {string | undefined} */
  let target;
  /** @type {{ value: string, baseDir: string } | undefined} */
  let targetDir;
  // Lookup queue: candidates in Cargo order, with each file's `include`
  // targets inserted immediately behind it (the including file's own keys
  // win over its includes, includes win over farther candidates — the
  // same nearest-wins resolution). A seen-set bounds include cycles.
  const queue = cargoConfigCandidates();
  const seen = new Set();
  for (let qi = 0; qi < queue.length; qi += 1) {
    const path = queue[qi];
    if (target !== undefined && targetDir !== undefined) break;
    if (seen.has(path)) continue;
    seen.add(path);
    if (!existsSync(path)) continue;
    /** @type {{ build?: { target?: unknown, 'target-dir'?: unknown }, include?: unknown }} */
    let parsed;
    try {
      parsed = /** @type {{ build?: { target?: unknown, 'target-dir'?: unknown }, include?: unknown }} */ (
        parseTomlMinimal(readFileSync(path, 'utf8'), `Cargo config ${path}`)
      );
    } catch (err) {
      // A malformed cargo config is NOT silent: Cargo would refuse the
      // build on it anyway, so surface the path + parse error here
      // instead of resolving as if the file declared nothing (which
      // could silently pick the wrong target dir).
      fail(`Cargo config ${path} is not valid TOML: ${err instanceof Error ? err.message : String(err)} (release.mjs reads it via a minimal TOML subset: tables, key=value scalars/arrays/inline tables).`);
    }
    // Follow `include`: queued includes are real config Cargo merges, so
    // their build.target/target-dir must be visible here too. A missing
    // REQUIRED include target is surfaced (never skipped silently); a
    // missing OPTIONAL (`optional = true`) one is skipped, per Cargo.
    const includes = cargoConfigIncludePaths(/** @type {Record<string, unknown>} */ (parsed), path);
    /** @type {string[]} */
    const presentIncludes = [];
    for (const include of includes) {
      if (!existsSync(include.path)) {
        if (include.optional) continue;
        fail(`Cargo config ${path} includes ${include.path}, which does not exist.`);
      }
      presentIncludes.push(include.path);
    }
    // Include precedence (Cargo): files load LEFT-TO-RIGHT with LATER
    // files taking precedence over earlier ones, recursing into nested
    // includes, and the INCLUDER's own keys win over all of them. This
    // queue is nearest/highest-precedence-first (the first file to set
    // a key wins below), and the includer was just processed ahead of
    // its includes — so splice the includes in REVERSE order: later
    // includes are examined first (they win), nested includes land
    // behind their own includer (the includer wins over nested), and
    // the whole include subtree still precedes farther candidates.
    queue.splice(qi + 1, 0, ...presentIncludes.reverse());
    const build = parsed.build;
    if (!build || typeof build !== 'object' || Array.isArray(build)) continue;
    if (target === undefined) {
      const raw = Array.isArray(build.target)
        ? build.target.find((v) => typeof v === 'string' && v.trim())
        : build.target;
      if (typeof raw === 'string' && raw.trim()) target = raw.trim();
    }
    if (targetDir === undefined && typeof build['target-dir'] === 'string' && build['target-dir'].trim()) {
      targetDir = { value: build['target-dir'].trim(), baseDir: dirname(dirname(path)) };
    }
  }
  return { target, targetDir };
}
const cargoConfigBuild = cargoConfigBuildValues();
const cargoConfigTargetDir = cargoConfigBuild.targetDir;
/** `build.target` under the TAURI CLI's OWN cargo-config loader semantics —
 *  deliberately SEPARATE from the Cargo-metadata resolution above (which
 *  governs target-dir, because Cargo itself performs the build):
 *  the CLI loader walks ancestors from `src-tauri` upward and the FIRST
 *  file that declares `build.target` wins WHOLE-FILE (no per-key merging
 *  with farther files, and no `include` following — the CLI loader does
 *  not honour includes); `$CARGO_HOME` participates ONLY when the
 *  `CARGO_HOME` env var is actually set (no `~/.cargo` default guess).
 *  Per-directory the extensionless `.cargo/config` shadows
 *  `.cargo/config.toml` entirely, as in Cargo. A malformed file met
 *  BEFORE any winner surfaces (same refusal as the metadata pass);
 *  malformed files past the winner are never read. */
function tauriCliCargoTarget() {
  /** @type {string[]} */
  const candidates = [];
  /** @param {string} cargoDir */
  const pushExclusive = (cargoDir) => {
    const plain = join(cargoDir, 'config');
    candidates.push(existsSync(plain) ? plain : join(cargoDir, 'config.toml'));
  };
  let dir = join(root, 'src-tauri');
  for (;;) {
    pushExclusive(join(dir, '.cargo'));
    const parent = dirname(dir);
    if (parent === dir) break;
    dir = parent;
  }
  const cargoHomeEnv = process.env.CARGO_HOME?.trim();
  if (cargoHomeEnv) pushExclusive(resolve(join(root, 'src-tauri'), cargoHomeEnv));
  for (const path of candidates) {
    if (!existsSync(path)) continue;
    /** @type {{ build?: { target?: unknown } }} */
    let parsed;
    try {
      parsed = /** @type {{ build?: { target?: unknown } }} */ (
        parseTomlMinimal(readFileSync(path, 'utf8'), `Cargo config ${path}`)
      );
    } catch (err) {
      fail(`Cargo config ${path} is not valid TOML: ${err instanceof Error ? err.message : String(err)} (release.mjs reads it via a minimal TOML subset: tables, key=value scalars/arrays/inline tables).`);
    }
    const build = parsed.build;
    if (!build || typeof build !== 'object' || Array.isArray(build)) continue;
    const raw = Array.isArray(build.target)
      ? build.target.find((v) => typeof v === 'string' && v.trim())
      : build.target;
    if (typeof raw === 'string' && raw.trim()) return raw.trim(); // first file with build.target wins, whole-file
  }
  return undefined;
}
/** The `--target` for TRIPLE purposes, from the environment / the Tauri
 *  CLI's cargo loader (NOT the Cargo-metadata merge above, which remains
 *  authoritative for target-dir): CARGO_BUILD_TARGET wins over the CLI
 *  loader's first-wins `build.target`. Host/native builds (neither set)
 *  produce no `<triple>/` output segment. */
const cargoConfigTarget = (() => {
  // The Tauri CLI's cargo loader takes the FIRST whitespace-separated
  // token of CARGO_BUILD_TARGET (trailing junk/flags after the triple
  // are not part of it); mirror that instead of treating the whole
  // value as one (invalid) triple.
  const fromEnv = process.env.CARGO_BUILD_TARGET?.trim().split(/\s+/, 1)[0];
  return fromEnv ? fromEnv : tauriCliCargoTarget();
})();

/** The triple whose platform config (if any) Tauri would merge for this build.
 *  Resolved once here (validation happens below) because the effective-config
 *  extraction needs the platform even when the triple turns out unsupported.
 *  Precedence mirrors the CLI/Cargo: explicit `--target`, then
 *  CARGO_BUILD_TARGET / `.cargo` `build.target`, then the host triple.
 *  `TAURI_ENV_TARGET_TRIPLE` is deliberately NOT an input: the Tauri CLI
 *  SETS it for hook commands (and the cargo subprocess) as an output, so a
 *  stale export from an earlier hook run must never masquerade as the
 *  requested target — see the env scrub at the CLI spawn below. */
const requestedTriple = targetArg ?? cargoConfigTarget ?? hostTargetTriple();
/** The triple whose PLATFORM config the CLI merges: explicit `--target`
 *  or the host platform ONLY. A Cargo-resolved triple
 *  (CARGO_BUILD_TARGET / `.cargo` build.target) must NOT divert the
 *  platform selection — the CLI picks the platform file from the
 *  requested/host target, so a stray cargo target for another OS would
 *  otherwise merge the wrong platform's config into this build. */
const platformTriple = targetArg ?? hostTargetTriple();
/**
 * Effective config = tauri.conf.json, merged with the platform config
 * beside it, then patched by every `--config` value in TWO phases:
 * the patches are first merged among themselves preserving `null`s
 * (mergeConfigPatches), then the combined patch is RFC-7396-merged ONCE
 * into base+platform (mergeConfig: `null` deletes from the effective
 * config, so a nulled `version` falls through to Cargo.toml and an
 * explicit empty `endpoints: []` does NOT resurrect the base endpoint).
 * @type {Record<string, unknown>}
 */
/** Base config = the SOLE base file, first present wins — the same
 *  chain the platform config below uses: `tauri.conf.json`, else
 *  `tauri.conf.json5`, else `Tauri.toml`, each parsed JSON5-first (the
 *  CLI reads config files as JSON5 in either spelling). Hardcoding the
 *  `.json` spelling would silently ignore a repo whose base config is
 *  `.json5`/`Tauri.toml` (or crash with a bare ENOENT). */
const effectiveConf = (() => {
  const baseCandidates = ['tauri.conf.json', 'tauri.conf.json5', 'Tauri.toml'];
  for (const fileName of baseCandidates) {
    const basePath = join(root, 'src-tauri', fileName);
    if (!existsSync(basePath)) continue;
    const ext = fileName.toLowerCase().match(/\.[^.]+$/)?.[0] ?? '';
    const parsed = parseConfigTextByExt(readFileSync(basePath, 'utf8'), ext, `Base config ${basePath}`);
    if (parsed === null || typeof parsed !== 'object' || Array.isArray(parsed)) {
      fail(`Base config ${basePath} must be a JSON object.`);
    }
    return /** @type {Record<string, unknown>} */ (parsed);
  }
  fail(`No base Tauri config found in src-tauri (looked for ${baseCandidates.join(', ')}).`);
})();
{
  const platformSlug = platformTriple?.includes('windows')
    ? 'windows'
    : platformTriple?.includes('darwin')
      ? 'macos'
      : platformTriple?.includes('linux')
        ? 'linux'
        : null;
  if (platformSlug) {
    // The CLI also looks up the JSON5/TOML spellings: when the .json
    // platform file is absent, a sole `tauri.<platform>.conf.json5` or
    // `Tauri.<platform>.toml` must still be merged (first present wins),
    // parsed via the minimal subsets above — never silently ignored.
    const platformCandidates = [
      `tauri.${platformSlug}.conf.json`,
      `tauri.${platformSlug}.conf.json5`,
      `Tauri.${platformSlug}.toml`,
    ];
    for (const fileName of platformCandidates) {
      const platformPath = join(root, 'src-tauri', fileName);
      if (!existsSync(platformPath)) continue;
      const ext = fileName.toLowerCase().match(/\.[^.]+$/)?.[0] ?? '';
      const platformConf = parseConfigTextByExt(readFileSync(platformPath, 'utf8'), ext, `Platform config ${platformPath}`);
      if (platformConf === null || typeof platformConf !== 'object' || Array.isArray(platformConf)) {
        fail(`Platform config ${platformPath} must be a JSON object.`);
      }
      mergeConfig(effectiveConf, /** @type {Record<string, unknown>} */ (platformConf));
      break;
    }
  }
}
/** Phase one accumulator: every `--config` patch merged among themselves
 *  (nulls preserved), applied to the effective config in phase two. */
const combinedConfigPatch = /** @type {Record<string, unknown>} */ ({});
for (const configArg of collectConfigValues()) {
  /** @type {string} */
  let configText;
  /** @type {string} */
  let configLabel;
  /** @type {string} */
  let configExt;
  if (configArg.trim().startsWith('{')) {
    configText = configArg;
    configLabel = 'inline --config value';
    configExt = '.json5';
  } else {
    // File-path form (the CLI resolves it against the working directory,
    // which the build below pins to the repo root — mirror that here).
    const configPath = resolve(root, configArg);
    if (!existsSync(configPath)) {
      fail(`--config file not found: ${configArg} (looked at ${configPath}). Pass an inline JSON object or a path to a config file.`);
    }
    configExt = configPath.toLowerCase().match(/\.[^.]+$/)?.[0] ?? '';
    if (!['.json', '.json5', '.toml'].includes(configExt)) {
      fail(
        `--config file "${configArg}" is ${configExt || '(no extension)'}: release.mjs reads .json/.json5/.toml config files (minimal subsets). ` +
        'Convert the file to JSON and pass that path instead.',
      );
    }
    configText = readFileSync(configPath, 'utf8');
    configLabel = `--config file "${configArg}"`;
  }
  const parsed = parseConfigTextByExt(configText, configExt, configLabel);
  if (parsed === null || typeof parsed !== 'object' || Array.isArray(parsed)) {
    fail(`${configLabel} must be a JSON object.`);
  }
  mergeConfigPatches(combinedConfigPatch, /** @type {Record<string, unknown>} */ (parsed));
}
// Phase two: ONE RFC 7396 merge of the combined patch into base+platform.
mergeConfig(effectiveConf, combinedConfigPatch);
/** `[package].version` from src-tauri/Cargo.toml: the fallback Tauri itself
 *  uses when the effective config carries no version (absent, or deleted by
 *  an RFC 7396 `null` patch). */
function cargoPackageVersion() {
  /** Line-start offsets in `text` that sit OUTSIDE any TOML string or
   *  comment, scanned with the shared `tomlQuoteStep` state: a `[table]`
   *  header or a `version =` line inside a multiline string value (or
   *  after a `#` comment opener with quotes in it) is string/comment
   *  content, never a header/key — a regex over the raw text cannot
   *  tell the difference and mis-slices the section at the first `[`
   *  line inside a description string.
   *  @param {string} text @returns {number[]} */
  // Line starts outside strings/comments, each with the bracket
  // nesting depth (`[`/`{` minus `]`/`}`) in effect AT that line
  // start. Depth > 0 means the line sits inside a multi-line array
  // or inline-table VALUE: a `[` there (a nested-array element on
  // its own line) is data, never a table header, and a `version =`
  // there is not a key — header/key scans must only trust depth-0
  // lines. (Table-header lines themselves are balanced, so they
  // start and end at depth 0.)
  /** @returns {{ start: number, depth: number }[]} */
  const outsideLineInfo = (/** @type {string} */ text) => {
    /** @type {{ start: number, depth: number }[]} */
    const info = [{ start: 0, depth: 0 }];
    let quote = '';
    let depth = 0;
    let i = 0;
    while (i < text.length) {
      const ch = text[i];
      if (quote) {
        const [nextQuote, advance] = tomlQuoteStep(quote, text, i);
        quote = nextQuote;
        i += advance;
        continue;
      }
      if (ch === '#') {
        while (i < text.length && text[i] !== '\n') i += 1;
        continue;
      }
      if (ch === '\n') {
        info.push({ start: i + 1, depth });
        i += 1;
        continue;
      }
      if (ch === '"' || ch === "'") {
        const [nextQuote, advance] = tomlQuoteStep(quote, text, i);
        quote = nextQuote;
        i += advance;
        continue;
      }
      if (ch === '[' || ch === '{') depth += 1;
      else if (ch === ']' || ch === '}') depth = Math.max(0, depth - 1);
      i += 1;
    }
    return info;
  };
  /** The single physical line starting at `start` in `text` (no `\n`). */
  const lineAt = (/** @type {string} */ text, /** @type {number} */ start) => {
    const nl = text.indexOf('\n', start);
    return text.slice(start, nl < 0 ? text.length : nl).replace(/\r$/, '');
  };
  /** First `=` in `text` outside any quoted string (the key/value
   *  separator scan shared by the version and inheritance probes:
   *  a quoted key segment may itself contain `=`). */
  const findEqOutsideQuotes = (/** @type {string} */ text) => {
    let quote = '';
    for (let i = 0; i < text.length; i += 1) {
      const ch = text[i];
      if (quote) {
        const [nextQuote, advance] = tomlQuoteStep(quote, text, i);
        quote = nextQuote;
        i += advance - 1;
        continue;
      }
      if (ch === '"' || ch === "'") {
        const [nextQuote, advance] = tomlQuoteStep(quote, text, i);
        quote = nextQuote;
        i += advance - 1;
        continue;
      }
      if (ch === '=') return i;
    }
    return -1;
  };
  /** Decoded dotted-key segments of a `[header]` line, or `null` when
   *  the line is not a plain table header. Quote-aware: the closing
   *  bracket is found outside quoted key segments, segments decode
   *  through `tomlKeySegments` (so `["package"]`, `['workspace' .
   *  "package"]`, and escaped spellings count), whitespace inside the
   *  brackets is allowed as TOML permits, `[[array]]` headers and a
   *  trailing comment are handled. Leading whitespace before `[` is
   *  legal TOML — the scan does not demand column 0.
   *  @param {string} line @returns {string[] | null} */
  const headerSegmentsOfLine = (/** @type {string} */ line) => {
    let i = 0;
    while (i < line.length && (line[i] === ' ' || line[i] === '\t')) i += 1;
    if (line[i] !== '[' || line[i + 1] === '[') return null;
    let quote = '';
    for (let j = i + 1; j < line.length; j += 1) {
      const ch = line[j];
      if (quote) {
        const [nextQuote, advance] = tomlQuoteStep(quote, line, j);
        quote = nextQuote;
        j += advance - 1;
        continue;
      }
      if (ch === '"' || ch === "'") {
        const [nextQuote, advance] = tomlQuoteStep(quote, line, j);
        quote = nextQuote;
        j += advance - 1;
        continue;
      }
      if (ch === '#') return null;
      if (ch === ']') {
        const after = line.slice(j + 1).trim();
        if (after !== '' && !after.startsWith('#')) return null;
        try {
          return tomlKeySegments(line.slice(i + 1, j).trim());
        } catch {
          return null;
        }
      }
    }
    return null;
  };
  /** The body of the `[header]` table (segments compared decoded, so
   *  quoted spellings count), up to the next table header — both
   *  located only at outside-string line starts (see above).
   *  @param {string} text @param {string[]} headerSegments @returns {string | undefined} */
  const sectionBody = (text, headerSegments) => {
    const lines = outsideLineInfo(text);
    for (let s = 0; s < lines.length; s += 1) {
      const { start, depth } = lines[s];
      if (depth !== 0 || start >= text.length) continue;
      const segs = headerSegmentsOfLine(lineAt(text, start));
      if (!segs || segs.length !== headerSegments.length || segs.some((seg, idx) => seg !== headerSegments[idx])) continue;
      const nl = text.indexOf('\n', start);
      const bodyStart = nl < 0 ? text.length : nl + 1;
      for (let t = s + 1; t < lines.length; t += 1) {
        const next = lines[t];
        if (next.start >= text.length) break;
        // Array-aware: a `[` line inside a multi-line array/inline
        // value (depth > 0) is data, not the next table header.
        if (next.depth === 0 && /^[ \t]*\[/.test(lineAt(text, next.start))) return text.slice(bodyStart, next.start);
      }
      return text.slice(bodyStart);
    }
    return undefined;
  };
  /** Decode a TOML multiline basic string's raw content (escapes
   *  included): an immediate first newline is trimmed, simple and
   *  `\u`/`\U` escapes decode like `decodeTomlKeySegment`, and a
   *  line-ending backslash trims all following whitespace (incl.
   *  newlines) up to the next non-whitespace char. Throws on an
   *  invalid escape (the caller treats the line as no version).
   *  @param {string} raw @returns {string} */
  const decodeMultilineBasic = (raw) => {
    let inner = raw;
    if (inner.startsWith('\r\n')) inner = inner.slice(2);
    else if (inner.startsWith('\n')) inner = inner.slice(1);
    let out = '';
    for (let j = 0; j < inner.length; j += 1) {
      const ch = inner[j];
      if (ch !== '\\') { out += ch; continue; }
      const esc = inner[j + 1];
      if (esc === undefined) throw new Error('unterminated TOML escape');
      // Line-ending backslash: backslash, optional spaces/tabs, a
      // newline, then all whitespace/newlines up to the next
      // non-whitespace character are trimmed (TOML spec).
      let k = j + 1;
      while (inner[k] === ' ' || inner[k] === '\t') k += 1;
      if (inner[k] === '\n' || (inner[k] === '\r' && inner[k + 1] === '\n')) {
        k += inner[k] === '\r' ? 2 : 1;
        while (inner[k] === ' ' || inner[k] === '\t' || inner[k] === '\n' || inner[k] === '\r') k += 1;
        j = k - 1;
        continue;
      }
      const simple = { b: '\b', t: '\t', n: '\n', f: '\f', r: '\r', '"': '"', '\\': '\\' }[esc];
      if (simple !== undefined) { out += simple; j += 1; continue; }
      if (esc === 'u' || esc === 'U') {
        const digits = esc === 'u' ? 4 : 8;
        const hex = inner.slice(j + 2, j + 2 + digits);
        if (hex.length !== digits || !/^[0-9a-fA-F]+$/.test(hex)) {
          throw new Error('invalid unicode escape in TOML multiline string');
        }
        const cp = Number.parseInt(hex, 16);
        if (cp > 0x10ffff || (cp >= 0xd800 && cp <= 0xdfff)) {
          throw new Error('invalid unicode codepoint in TOML multiline string');
        }
        out += String.fromCodePoint(cp);
        j += 1 + digits;
        continue;
      }
      throw new Error(`invalid escape \\${esc} in TOML multiline string`);
    }
    return out;
  };
  /** The decoded TOML string value starting at `pos` in `body`
   *  (single-line basic/literal, or multiline basic/literal when a
   *  triple delimiter opens it — the multiline forms may span lines,
   *  so the scan runs over the whole body text, not one physical
   *  line). Single-line basic values decode through
   *  `decodeTomlKeySegment`, so escapes (`"1\u002e2.3"`, `"\""`) yield
   *  the string Cargo actually reads instead of the raw backslashes
   *  (and an escaped quote no longer truncates the value).
   *  @param {string} body @param {number} pos @returns {string | undefined} */
  const tomlStringValueAt = (body, pos) => {
    const triple = body.startsWith('"""', pos) ? '"""' : body.startsWith("'''", pos) ? "'''" : null;
    if (triple) {
      let quote = triple;
      let i = pos + 3;
      while (i < body.length) {
        const [nextQuote, advance] = tomlQuoteStep(quote, body, i);
        if (nextQuote === '') {
          // Advance is the closing run length (4-5 trailing quotes
          // are content quotes plus the closing triple).
          const raw = body.slice(pos + 3, i + Math.max(0, advance - 3));
          try {
            const decoded = triple === '"""' ? decodeMultilineBasic(raw) : (raw.startsWith('\r\n') ? raw.slice(2) : raw.startsWith('\n') ? raw.slice(1) : raw);
            return decoded.length > 0 ? decoded : undefined;
          } catch { return undefined; }
        }
        quote = nextQuote;
        i += advance;
      }
      return undefined;
    }
    const q = body[pos];
    if (q !== '"' && q !== "'") return undefined;
    const nl = body.indexOf('\n', pos);
    const limit = nl < 0 ? body.length : nl;
    for (let i = pos + 1; i < limit; i += 1) {
      if (q === '"' && body[i] === '\\') { i += 1; continue; }
      if (body[i] === q) {
        try {
          const decoded = decodeTomlKeySegment(body.slice(pos, i + 1));
          return decoded.length > 0 ? decoded : undefined;
        } catch { return undefined; }
      }
    }
    return undefined;
  };
  /** A `version = "…"` / `version = '…'` (basic or literal TOML string,
   *  single-line or multiline, escape-decoded) at an outside-string
   *  line start within a section body. The key is decoded through
   *  `tomlKeySegments` like the inheritance probe, so quoted
   *  spellings (`"version" = …`, `'version' = …`, escaped basic keys)
   *  count; dotted keys (`version.workspace = …`) are not the direct
   *  version and are skipped here.
   *  @param {string | undefined} body @returns {string | undefined} */
  const versionIn = (body) => {
    if (body === undefined) return undefined;
    for (const { start, depth } of outsideLineInfo(body)) {
      if (depth !== 0 || start >= body.length) continue;
      const line = lineAt(body, start);
      const eq = findEqOutsideQuotes(line);
      if (eq < 0) continue;
      /** @type {string[]} */
      let keys;
      try {
        keys = tomlKeySegments(line.slice(0, eq).trim());
      } catch { continue; }
      if (keys.length !== 1 || keys[0] !== 'version') continue;
      let valuePos = start + eq + 1;
      while (body[valuePos] === ' ' || body[valuePos] === '\t') valuePos += 1;
      const decoded = tomlStringValueAt(body, valuePos);
      if (decoded !== undefined) return decoded;
    }
    return undefined;
  };
  try {
    const cargo = readFileSync(join(root, 'src-tauri', 'Cargo.toml'), 'utf8');
    const packageBody = sectionBody(cargo, ['package']);
    const direct = versionIn(packageBody);
    if (direct !== undefined) return direct;
    // Workspace inheritance: `version.workspace = true` (dotted) or
    // `version = { workspace = true }` (inline) in [package] defers to
    // [workspace.package].version — same file first, then ancestor
    // workspace manifests walking up from src-tauri.
    // Quote/depth-aware inheritance probe: only depth-0 outside-
    // string lines count (a lookalike line inside a multi-line
    // string or array value is data, not a key), quoted key
    // segments decode (`"version"."workspace"`, `'version' = {...}`
    // count), and the inline-table form is scanned with brace
    // depth so a nested table's `}` cannot hide a later
    // `workspace = true` entry (or a string's contents fake one).
    // (`findEqOutsideQuotes` is defined once above, shared with `versionIn`.)
    /** @param {string | undefined} body @returns {boolean} */
    const packageBodyInherited = (body) => {
      if (body === undefined) return false;
      for (const { start, depth } of outsideLineInfo(body)) {
        if (depth !== 0 || start >= body.length) continue;
        const line = lineAt(body, start);
        const eq = findEqOutsideQuotes(line);
        if (eq < 0) continue;
        /** @type {string[]} */
        let keys;
        try {
          keys = tomlKeySegments(line.slice(0, eq).trim());
        } catch { continue; }
        const valueText = line.slice(eq + 1);
        if (keys.length === 2 && keys[0] === 'version' && keys[1] === 'workspace') {
          const v = stripTomlComment(valueText, { triple: '' }).trim();
          if (/^true\b/.test(v)) return true;
          continue;
        }
        if (keys.length === 1 && keys[0] === 'version') {
          // Inline-table form, scanned quote/depth-aware from the
          // value start IN THE BODY (it may span lines and nest
          // tables — scanning only the first line's remainder missed
          // a table whose closing brace lands on a later line).
          let valuePos = start + eq + 1;
          while (body[valuePos] === ' ' || body[valuePos] === '\t') valuePos += 1;
          if (body[valuePos] !== '{') continue;
          const rest = body.slice(valuePos);
          let braceDepth = 0;
          let quote = '';
          let end = -1;
          for (let i = 0; i < rest.length; i += 1) {
            const ch = rest[i];
            if (quote) {
              const [nextQuote, advance] = tomlQuoteStep(quote, rest, i);
              quote = nextQuote;
              i += advance - 1;
              continue;
            }
            if (ch === '#') {
              const nl = rest.indexOf('\n', i);
              if (nl < 0) break;
              i = nl;
              continue;
            }
            if (ch === '"' || ch === "'") {
              const [nextQuote, advance] = tomlQuoteStep(quote, rest, i);
              quote = nextQuote;
              i += advance - 1;
              continue;
            }
            if (ch === '{' || ch === '[') braceDepth += 1;
            else if (ch === '}' || ch === ']') {
              braceDepth -= 1;
              if (braceDepth === 0) { end = i; break; }
            }
          }
          if (end < 0) continue;
          for (const entry of splitTopLevel(rest.slice(1, end), ',')) {
            const entryEq = findEqOutsideQuotes(entry);
            if (entryEq < 0) continue;
            /** @type {string[]} */
            let entryKeys;
            try {
              entryKeys = tomlKeySegments(entry.slice(0, entryEq).trim());
            } catch { continue; }
            if (entryKeys.length === 1 && entryKeys[0] === 'workspace') {
              const v = stripTomlComment(entry.slice(entryEq + 1), { triple: '' }).trim();
              if (/^true\b/.test(v)) return true;
            }
          }
        }
      }
      return false;
    };
    const inherited = packageBodyInherited(packageBody);
    if (!inherited) return undefined;
    // Dotted headers allow whitespace around the dot (`[ workspace . package ]`)
    // and quoted segments (`[ "workspace" . 'package' ]`) — both decode
    // through `tomlKeySegments` in `sectionBody`.
    const ownWorkspace = versionIn(sectionBody(cargo, ['workspace', 'package']));
    if (ownWorkspace !== undefined) return ownWorkspace;
    let dir = dirname(join(root, 'src-tauri'));
    for (;;) {
      try {
        const ancestor = versionIn(sectionBody(readFileSync(join(dir, 'Cargo.toml'), 'utf8'), ['workspace', 'package']));
        if (ancestor !== undefined) return ancestor;
      } catch { /* no manifest at this level: keep walking */ }
      const parent = dirname(dir);
      if (parent === dir) return undefined;
      dir = parent;
    }
  } catch {
    return undefined;
  }
}
/** Tauri also accepts a `version` that is a PATH to a JSON file holding
 *  the real version (resolved relative to the tauri config in src-tauri/,
 *  e.g. `"../package.json"`). Resolve it here so the manifest names the
 *  version Tauri actually built — a missing/unreadable target fails
 *  instead of falling through to Cargo with the wrong version.
 *  @param {unknown} rawVersion @returns {unknown} */
function resolveVersionValue(rawVersion) {
  if (typeof rawVersion !== 'string') return rawVersion;
  const trimmed = rawVersion.trim();
  if (!/\.json$/i.test(trimmed) && !trimmed.includes('/') && !trimmed.includes('\\')) return rawVersion;
  const versionPath = resolve(join(root, 'src-tauri'), trimmed);
  /** @type {unknown} */
  let parsed;
  try {
    parsed = JSON.parse(readFileSync(versionPath, 'utf8'));
  } catch (err) {
    fail(`Config version path "${rawVersion}" (resolved to ${versionPath}, relative to src-tauri/) could not be read as JSON: ${err instanceof Error ? err.message : String(err)}`);
  }
  if (parsed === null || typeof parsed !== 'object') {
    fail(`Config version path "${rawVersion}" (${versionPath}) does not carry a string "version" field.`);
  }
  const fromFile = /** @type {{ version?: unknown }} */ (parsed).version;
  if (typeof fromFile !== 'string' || !fromFile) {
    fail(`Config version path "${rawVersion}" (${versionPath}) does not carry a string "version" field.`);
  }
  return fromFile;
}
const version = resolveVersionValue(effectiveConf.version) ?? cargoPackageVersion();
if (!/^\d+\.\d+\.\d+(?:-[0-9A-Za-z.-]+)?(?:\+[0-9A-Za-z.-]+)?$/.test(String(version))) {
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
  endpoint = (first ?? '').trim();
}
// Fail fast, before the sidecar bundle and the signed Tauri build below: an
// empty or non-GitHub endpoint can never yield a publishable manifest, so
// refuse now (next to the version validation above) instead of after the
// expensive build has already run.
if (!endpoint.trim()) {
  fail('Updater endpoint is empty (tauri.conf plugins.updater.endpoints[0]); refusing to build a manifest with no download URL.');
}
if (!endpoint.includes('/releases/latest/download/')) {
  fail(`Updater endpoint does not look like a GitHub latest-download URL, refusing to build a manifest for it: ${endpoint}`);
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

// Cross-arch fail-fast BEFORE bundling/building (round-20 #4): an arm64
// target on an x86_64 host (or any target for a different OS) can never
// pass verify-depotdownloader.mjs's mandatory startup spawn. Prefer any
// arm64 host indication (rustc triple, process.arch, or a Rosetta
// translation probe via effectiveHostTargetTriple — sysctl
// sysctl.proc_translated=1 covers the both-x86_64 Node/rustc-under-Rosetta
// case where neither other candidate exists) so a Rosetta-hosted x64
// Node on arm64 hardware is not falsely rejected; the x86_64-on-arm64
// direction stays allowed here (Rosetta/emulation may run it) and the
// verifier's same-arch spawn remains mandatory either way.
{
  const effectiveHostTriple = effectiveHostTargetTriple();
  try {
    assertSidecarExecutableOnHost(targetTriple, effectiveHostTriple);
  } catch (err) {
    fail(err instanceof Error ? err.message : String(err));
  }
}

// 1. Bundle DepotDownloader sidecar (pinned digests; exits nonzero on mismatch).
//    Propagate the validated target triple so a --target build bundles (and
//    later verifies) the sidecar for that triple, not the host's.
execFileSync(process.execPath, [join(root, 'scripts', 'bundle-depotdownloader.mjs')], {
  stdio: 'inherit',
  env: { ...process.env, TAURI_ENV_TARGET_TRIPLE: targetTriple },
});

// 2. Signing key for updater artifacts
const env = { ...process.env };
// TAURI_ENV_TARGET_TRIPLE is set BY the Tauri CLI for its hook commands and
// cargo subprocess; scrub any stale inherited value so the CLI computes the
// triple from the requested target instead of a previous run's export.
delete env.TAURI_ENV_TARGET_TRIPLE;
// TAURI_CONFIG is likewise a CLI INPUT (an inherited export would merge
// an extra config into the Tauri build that this script's effectiveConf
// — files + CLI --config values only — never accounted for, so the
// manifest would diverge from the artifacts actually built). Scrub it
// unconditionally: with no --config it must not leak in, and with one
// the CLI's own --config handling overwrites the env value anyway.
delete env.TAURI_CONFIG;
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

// Cargo's output dir is governed by MORE than the typed --target: the
// target-dir base comes from `--target-dir` (a runner arg after `--`),
// else CARGO_TARGET_DIR / CARGO_BUILD_TARGET_DIR, else `.cargo`
// `build.target-dir`, else src-tauri/target; a relative CLI/env value
// resolves against src-tauri (where Tauri runs Cargo), a relative config
// value against the config file's parent-of-.cargo directory (Cargo's
// config-relative rule). The `<triple>/` segment appears whenever the
// triple came from --target / CARGO_BUILD_TARGET / `.cargo` build.target
// (NOT for a plain native host build, and never from the CLI-output
// TAURI_ENV_TARGET_TRIPLE), and the profile segment is the Cargo profile
// dir (`--profile`, else `debug` for a Tauri `-d/--debug` build, else
// `release`) — with Cargo's `dev` profile landing in `debug/`. Resolve
// all three the way Cargo does instead of assuming
// src-tauri/target[/<triple>]/release.
/** First `--flag value` / `--flag=value` anywhere in the forwarded args
 *  (runner args after `--` included); undefined when absent/valueless.
 *  @param {string} flag @returns {string | undefined} */
function findAnywhereFlagValue(flag) {
  for (let i = 0; i < args.length; i += 1) {
    const a = args[i];
    if (a.startsWith(`${flag}=`)) return a.slice(flag.length + 1);
    if (a === flag) {
      const value = args[i + 1];
      return value !== undefined && !value.startsWith('--') ? value : undefined;
    }
  }
  return undefined;
}
const cargoTargetDirArg = findAnywhereFlagValue('--target-dir');
const cargoTargetDirEnv = process.env.CARGO_TARGET_DIR?.trim() || process.env.CARGO_BUILD_TARGET_DIR?.trim() || undefined;
const srcTauriDir = join(root, 'src-tauri');
const targetDirBase = cargoTargetDirArg
  ? resolve(srcTauriDir, cargoTargetDirArg)
  : cargoTargetDirEnv
    ? resolve(srcTauriDir, cargoTargetDirEnv)
    : cargoConfigTargetDir
      ? resolve(cargoConfigTargetDir.baseDir, cargoConfigTargetDir.value)
      : join(srcTauriDir, 'target');
/** Token-aware scan for the Tauri `-d/--debug` flag and the Cargo
 *  `--profile` value. A regex/cluster scan misreads VALUE tokens:
 *  `-cdebug.json`, `-fdebug`, `-rdebug` carry the letter `d` inside a
 *  `-c`/`-f`/`-r` VALUE (attached or separate), and a `--profile` that is
 *  itself the value of `--config`/`-c` is not a profile either. This
 *  walk consumes known value-taking flags' values (`-c`/`-t`/`-f`/`-r`
 *  attached, `-c=v`, or the following token in separate form; long
 *  `--config`/`--target`/`--features`/`--runner`/`--target-dir`
 *  likewise) so a `d` or `--profile` inside a value can never count.
 *  `-d` counts only before the `--` terminator (a runner arg's `-d` is
 *  Cargo's, not Tauri's); `--profile` is read anywhere (before `--` is
 *  Tauri-shaped, after it is the Cargo runner's). After `--`, `-r` is
 *  likewise Cargo's boolean `--release` (not Tauri's value-taking
 *  `--runner`), so it consumes no following token there. */
function scanDebugAndProfile() {
  const valueShorts = new Set(['c', 't', 'f', 'r']);
  const valueLongs = new Set(['--config', '--features', '--runner', '--target', '--target-dir']);
  let debug = false;
  /** @type {string | undefined} */
  let profile;
  const end = flagEndIndex();
  for (let i = 0; i < args.length; i += 1) {
    const a = args[i];
    if (a.startsWith('--profile=')) {
      if (profile === undefined) profile = a.slice('--profile='.length);
      continue;
    }
    if (a === '--profile') {
      const value = args[i + 1];
      if (profile === undefined && value !== undefined && !value.startsWith('--')) profile = value;
      if (value !== undefined && !value.startsWith('--')) i += 1; // consume the value token
      continue;
    }
    if (a === '--debug') {
      if (i < end) debug = true;
      continue;
    }
    if (a === '--features') {
      // `--features` takes an OPTIONAL value in the Tauri CLI: a following
      // `-d`/`--debug` (or any dash token) is that FLAG, not a features
      // value — consume the next token only when it is not dash-leading.
      // `--features=…` needs no consumption (value attached).
      const next = args[i + 1];
      if (next !== undefined && !next.startsWith('-')) i += 1;
      continue;
    }
    if (valueLongs.has(a)) {
      // Consume the separate value token (even if it looks like a flag
      // value such as `debug`/`--profile`, it is data here, not a flag).
      if (i + 1 < args.length) i += 1;
      continue;
    }
    if (a.startsWith('-') && !a.startsWith('--') && a.length > 1) {
      const cluster = a.slice(1);
      for (let j = 0; j < cluster.length; j += 1) {
        const ch = cluster[j];
        if (ch === 'd') {
          if (i < end) debug = true;
          continue;
        }
        if (ch === 'v') continue;
        // After the `--` terminator the token is a CARGO runner arg,
        // where `-r` is Cargo's boolean `--release` flag, not Tauri's
        // value-taking `--runner`: it consumes NO following token
        // (swallowing one would hide a following `--profile`/`-d`
        // from this scan) and the rest of the cluster stays flags.
        if (ch === 'r' && i >= end) continue;
        if (valueShorts.has(ch)) {
          // Rest of the cluster (after an optional '=') is the attached
          // value; with no rest, the NEXT token is the value. Either
          // way the walk stops here — characters inside the value are
          // never flags. EXCEPT `-f` (features, optional value like its
          // long form): a dash-leading next token is a flag (`-f -d`
          // leaves `-d` a debug flag), not the features value.
          if (cluster.slice(j + 1).length === 0 && i + 1 < args.length) {
            const next = args[i + 1];
            if (ch !== 'f' || !next.startsWith('-')) i += 1;
          }
          break;
        }
        // Unknown short: stop the cluster walk (it may own an attached
        // value the CLI will judge) rather than guessing further flags.
        break;
      }
    }
  }
  return { debug, profile };
}
const { debug: tauriDebugBuild, profile: scannedProfile } = scanDebugAndProfile();
// Cargo's built-in profiles write to segments that differ from
// their names: `dev` and `test` (which inherits dev) land in
// `debug/`, while `bench` (which inherits release) and `release`
// land in `release/`. Custom profiles keep their own name.
const cargoProfileArg = scannedProfile ?? (tauriDebugBuild ? 'debug' : 'release');
const cargoProfile =
  cargoProfileArg === 'dev' || cargoProfileArg === 'test'
    ? 'debug'
    : cargoProfileArg === 'bench'
      ? 'release'
      : cargoProfileArg;
const tripleSourced = targetArg ?? cargoConfigTarget;
const targetReleaseDir = tripleSourced
  ? join(targetDirBase, targetTriple, cargoProfile)
  : join(targetDirBase, cargoProfile);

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
// Empty / non-GitHub endpoints were already refused fail-fast above, before
// the sidecar bundle and signed build.

const archives = [];
const preferredDirSuffix = isWindowsTarget ? 'nsis' : 'macos';
for (const sub of ['macos', 'nsis', 'msi', 'appimage']) {
  const dir = join(bundleDir, sub);
  if (!existsSync(dir)) continue;
  for (const f of readdirSync(dir)) {
    if (f.endsWith('.sig')) {
      const sigPath = join(dir, f);
      // A directory named `*.sig`, or an unreadable signature in a
      // NON-preferred bundle dir, must not abort collection (and with
      // it the release): skip it with a note. The preferred dir's
      // signature is half the published artifact, so a failure there
      // still surfaces instead of being silently skipped.
      try {
        const sigStat = statSync(sigPath);
        if (!sigStat.isFile()) throw new Error(`not a regular file`);
        archives.push({ file: f.slice(0, -4), dir, sig: readFileSync(sigPath, 'utf8').trim(), sigMtime: sigStat.mtimeMs });
      } catch (/** @type {any} */ err) {
        if (dir.endsWith(preferredDirSuffix)) throw err;
        console.error(`[release] Skipping unreadable signature ${sigPath}: ${err?.message ?? String(err)}`);
      }
    }
  }
}
if (!archives.length) {
  fail('No signed updater archives found (is createUpdaterArtifacts enabled?)');
}
// The Windows updater installs the NSIS setup, never the MSI. Never fall
// back to whatever archive happens to be first (e.g. an MSI): if the
// preferred artifact for this target is missing, the build failed — refuse.
// Selection is filtered to THIS release first (preferred bundle dir +
// filename version absent-or-current + archive AND signature fresh from
// this run + non-blank signature), then the NEWEST surviving archive
// wins — readdir order is unspecified, and a stale leftover from an
// earlier build must be skipped in favour of the current one rather
// than poisoning the pick (the freshness/version gates below then
// re-verify the winner as a belt-and-braces check).
const archiveFileVersion = (/** @type {string} */ file) => basename(file).match(/(\d+\.\d+\.\d+(?:-[0-9A-Za-z.-]+)?(?:\+[0-9A-Za-z.-]+)?)/)?.[1];
const pickCandidates = archives
  // An orphan .sig whose archive was deleted must not abort the release:
  // filter it out before statSync, so a fresh valid archive can still win.
  // The archive must be a regular FILE (the existsSync-only filter let a
  // DIRECTORY named like the archive through: its mtime won the pick and
  // the copy/manifest then pointed at a directory). One stat validates
  // and timestamps; any stat failure (deleted in the gap) drops only
  // that candidate.
  .flatMap((a) => {
    try {
      const stat = statSync(join(a.dir, a.file));
      return stat.isFile() ? [{ ...a, mtimeMs: stat.mtimeMs }] : [];
    } catch {
      return [];
    }
  })
  .filter((a) => a.dir.endsWith(preferredDirSuffix)
    && (!archiveFileVersion(a.file) || archiveFileVersion(a.file) === String(version))
    && a.mtimeMs >= startedAt
    && a.sigMtime >= startedAt
    && a.sig.trim())
  .sort((x, y) => (y.mtimeMs - x.mtimeMs) || (y.sigMtime - x.sigMtime) || x.file.localeCompare(y.file));
let pick = pickCandidates[0];
if (!pick) {
  fail(
    `No signed ${isWindowsTarget ? 'NSIS' : 'macOS'} updater archive for version ${version} produced by this build ` +
      `found for target ${targetTriple} (found: ${archives.map((a) => a.file).join(', ') || 'none'}); refusing to publish a different or stale artifact.`,
  );
}
// The signature is half the published artifact: an empty/whitespace-only
// .sig would land in latest.json as an empty signature the updater must
// reject (or worse, trust nothing). Refuse before any staleness checks.
if (!pick.sig.trim()) {
  fail(`Signed archive ${pick.file} has an empty signature (${pick.file}.sig is blank after trimming); refusing to publish a manifest with no signature.`);
}
// A stale archive must never be published as this release: when the filename
// carries a version, it has to be this version; and either way the file must
// have been produced by this run (macOS archives are unversioned by name,
// e.g. TruongPaper.app.tar.gz, so the version check alone cannot catch a
// leftover from an earlier build).
const fileVersion = basename(pick.file).match(/(\d+\.\d+\.\d+(?:-[0-9A-Za-z.-]+)?(?:\+[0-9A-Za-z.-]+)?)/)?.[1];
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
// over latest.json so a reader never sees a partial manifest. On any
// failure the temp file is removed (best effort) and the error surfaces,
// so a failed write never orphans `latest.json.tmp-<pid>` beside the
// bundle.
const out = join(bundleDir, 'latest.json');
const tmpOut = `${out}.tmp-${process.pid}`;
try {
  writeFileSync(tmpOut, JSON.stringify(manifest, null, 2) + '\n');
  renameSync(tmpOut, out);
} catch (err) {
  try { unlinkSync(tmpOut); } catch { /* best effort */ }
  throw err;
}
console.log(`\n[release] ${uploadFile} and latest.json are in ${bundleDir} (signature is embedded in latest.json)`);
console.log(`[release] Upload ${uploadFile} and latest.json to the GitHub release “v${version}”.`);
