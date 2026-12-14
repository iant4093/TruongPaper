// @vitest-environment jsdom
// tests/applicationTrust.test.ts — direct applicationTrust legs (round-27
// #20): concurrent-call dedup, already-trusted-elsewhere shortcut, and the
// fingerprint-swap guard. The IPC seam and the confirm prompt are mocked
// so each leg scripts the exact trusted/fingerprint sequence the real
// backend would report.
import { beforeEach, describe, expect, it, vi } from 'vitest';

const invokeMock = vi.fn();
const confirmMock = vi.fn();
vi.mock('@tauri-apps/api/core', () => ({
  invoke: (cmd: string, args?: unknown) => invokeMock(cmd, args),
}));
vi.mock('../src/store/feedback', () => ({
  confirmAction: (...args: unknown[]) => confirmMock(...args),
}));

import { ensureApplicationTrusted, isApplicationTrusted } from '../src/components/applicationTrust';

const app = (id: string) => ({ wallpaperId: id, title: 'Desktop Aquarium (EXE)', type: 'application' as const });

type Script = {
  // Round-47 #95: unknown[] (not boolean[]) — truthy/falsy NON-boolean
  // verdicts ('yes', 1, 0, '') pin the truthiness semantics of the gate.
  trusted: unknown[]; // consumed in order; the last value repeats
  // Round-47 #95: unknown[] — non-string/blank fingerprint resolutions
  // (42, '', '   ') pin the prompt-time abort path. null = invoke THROWS.
  fingerprints: Array<unknown>; // consumed in order; the last repeats
  // Round-28 #7: when true, application_set_trusted rejects like the
  // backend's atomic fingerprint-mismatch refusal.
  setTrustedRejects?: boolean;
  // Round-40 #39: when set, application_set_trusted RESOLVES returning
  // this string (the fingerprint it claims to have trusted) instead of
  // the default null — the helper must re-verify it against the
  // prompt-time fingerprint before running.
  setTrustedReturn?: string;
  // Round-32: when true, the application_is_trusted READ itself rejects
  // (backend down) — for the initial-read propagation leg.
  isTrustedRejects?: boolean;
  // Round-33: 1-based indices of individual is_trusted reads that reject
  // (without consuming a scripted trusted value) — for the post-confirm
  // RECHECK-rejection leg, where only the second read fails.
  rejectTrustedReads?: number[];
};

function scriptBackend({ trusted, fingerprints, setTrustedRejects, setTrustedReturn, isTrustedRejects, rejectTrustedReads }: Script) {
  let trustedIdx = 0;
  let trustedReadCount = 0;
  let fpIdx = 0;
  const calls: Array<[string, unknown]> = [];
  invokeMock.mockImplementation(async (cmd: string, args?: unknown) => {
    calls.push([cmd, args]);
    if (cmd === 'application_is_trusted') {
      trustedReadCount += 1;
      if (isTrustedRejects || rejectTrustedReads?.includes(trustedReadCount)) throw new Error('is_trusted backend down');
      const v = trusted[Math.min(trustedIdx, trusted.length - 1)];
      trustedIdx += 1;
      return v;
    }
    if (cmd === 'application_fingerprint') {
      const v = fingerprints[Math.min(fpIdx, fingerprints.length - 1)];
      fpIdx += 1;
      if (v === null) throw new Error('fingerprint unreadable');
      return v;
    }
    if (cmd === 'application_set_trusted') {
      if (setTrustedRejects) throw new Error('The Application executable changed since it was reviewed; refusing to trust it');
      return setTrustedReturn ?? null;
    }
    throw new Error(`unexpected command ${cmd}`);
  });
  return calls;
}

const countCmd = (calls: Array<[string, unknown]>, cmd: string) => calls.filter(([c]) => c === cmd).length;

beforeEach(() => {
  invokeMock.mockReset();
  confirmMock.mockReset();
});

describe('applicationTrust (round-27 #20)', () => {
  it('concurrent calls for the SAME wallpaper share one prompt and one trust write (dedup)', async () => {
    // is_trusted: false (prompt gate) → false (post-confirm recheck, so the
    // write path runs) → true (final verification).
    const calls = scriptBackend({ trusted: [false, false, true], fingerprints: ['fp-reviewed'] });
    let resolveConfirm!: (ok: boolean) => void;
    confirmMock.mockImplementation(() => new Promise<boolean>((resolve) => { resolveConfirm = resolve; }));
    // Round-28 #8: DISTINCT object instances for the same wallpaperId —
    // dedup keys on the id, not object identity, so a second caller
    // holding its own wallpaper object must still share the flight.
    const first = ensureApplicationTrusted(app('workshop:app-dedup'));
    const second = ensureApplicationTrusted(app('workshop:app-dedup'));
    // The second concurrent call returns the IDENTICAL in-flight promise.
    expect(second).toBe(first);
    await vi.waitFor(() => expect(confirmMock).toHaveBeenCalledTimes(1));
    expect(confirmMock).toHaveBeenCalledWith(
      'Run “Desktop Aquarium (EXE)”?',
      'Trust and run',
      expect.stringContaining('This Application wallpaper is a program'),
    );
    resolveConfirm(true);
    await expect(first).resolves.toBe(true);
    await expect(second).resolves.toBe(true);
    // One prompt, one trust write bound to the prompt-time fingerprint.
    expect(countCmd(calls, 'application_set_trusted')).toBe(1);
    expect(calls.find(([c]) => c === 'application_set_trusted')?.[1]).toEqual({
      wallpaperId: 'workshop:app-dedup', expectedFingerprint: 'fp-reviewed',
    });
    // The final post-write is_trusted verdict was consumed (3rd read).
    expect(countCmd(calls, 'application_is_trusted')).toBe(3);
    await vi.waitFor(() => expect(confirmMock).toHaveBeenCalledTimes(1));
  });

  it('already trusted on the second check (trusted elsewhere during the prompt): shortcut returns true WITHOUT a redundant trust write', async () => {
    // is_trusted: false at prompt time, TRUE at the post-confirm recheck;
    // fingerprint unchanged since the prompt → the shortcut stands.
    const calls = scriptBackend({ trusted: [false, true], fingerprints: ['fp-same'] });
    confirmMock.mockResolvedValue(true);
    await expect(ensureApplicationTrusted(app('workshop:app-elsewhere'))).resolves.toBe(true);
    expect(confirmMock).toHaveBeenCalledTimes(1);
    expect(countCmd(calls, 'application_set_trusted')).toBe(0); // shortcut: no write
    expect(countCmd(calls, 'application_is_trusted')).toBe(2);
  });

  it('already trusted BEFORE any prompt: no prompt, no fingerprint read, no write', async () => {
    const calls = scriptBackend({ trusted: [true], fingerprints: ['fp-unused'] });
    confirmMock.mockResolvedValue(true);
    await expect(ensureApplicationTrusted(app('workshop:app-pretrusted'))).resolves.toBe(true);
    expect(confirmMock).not.toHaveBeenCalled();
    expect(countCmd(calls, 'application_fingerprint')).toBe(0);
    expect(countCmd(calls, 'application_set_trusted')).toBe(0);
    await expect(isApplicationTrusted('workshop:app-pretrusted')).resolves.toBe(true);
  });

  it('swap guard (shortcut path): executable swapped during the prompt → abort (false), even though the new bytes are trusted elsewhere', async () => {
    // Prompt-time fingerprint 'fp-reviewed'; at the recheck the wallpaper
    // reports trusted BUT the current fingerprint is 'fp-swapped' — the
    // user never reviewed those bytes, so the shortcut must NOT stand.
    const calls = scriptBackend({ trusted: [false, true], fingerprints: ['fp-reviewed', 'fp-swapped'] });
    confirmMock.mockResolvedValue(true);
    await expect(ensureApplicationTrusted(app('workshop:app-swapped'))).resolves.toBe(false);
    expect(countCmd(calls, 'application_set_trusted')).toBe(0);
  });

  it('swap guard (set path): fingerprint changed after the trust write → re-verification aborts (false)', async () => {
    // Not trusted at recheck either: the write goes out bound to the
    // prompt-time fingerprint, then the post-write fingerprint re-read
    // shows a swap — the result must be false despite the accepted write.
    // Round-28 #7: the final verdict is scripted TRUE — with the re-read
    // deleted the verdict would be consumed and resolve true, failing
    // here; only the re-read aborting first (is_trusted stays at 2)
    // keeps this false.
    const calls = scriptBackend({
      trusted: [false, false, true],
      fingerprints: ['fp-reviewed', 'fp-swapped'],
    });
    confirmMock.mockResolvedValue(true);
    await expect(ensureApplicationTrusted(app('workshop:app-swapped2'))).resolves.toBe(false);
    expect(calls.find(([c]) => c === 'application_set_trusted')?.[1]).toEqual({
      wallpaperId: 'workshop:app-swapped2', expectedFingerprint: 'fp-reviewed',
    });
    expect(countCmd(calls, 'application_is_trusted')).toBe(2); // re-read aborted before the verdict
  });

  it('round-28 #7 post-write verdict: final is_trusted DISAGREES after the set → false (verdict consumed)', async () => {
    // Sequence: false (pre) → true (post-confirm recheck, but the
    // shortcut fingerprint read FAILS, so it falls through to the write)
    // → false (final post-write verdict). Deleting the verdict
    // (`return isApplicationTrusted(...)`) and returning true instead
    // would resolve true here — only consuming the third read fails.
    const calls = scriptBackend({
      trusted: [false, true, false],
      fingerprints: ['fp-reviewed', null],
    });
    confirmMock.mockResolvedValue(true);
    await expect(ensureApplicationTrusted(app('workshop:app-verdict'))).resolves.toBe(false);
    expect(calls.find(([c]) => c === 'application_set_trusted')?.[1]).toEqual({
      wallpaperId: 'workshop:app-verdict', expectedFingerprint: 'fp-reviewed',
    });
    expect(countCmd(calls, 'application_is_trusted')).toBe(3); // final verdict consumed
    expect(calls.map(([c]) => c)).toEqual([
      'application_is_trusted', 'application_fingerprint',
      'application_is_trusted', 'application_fingerprint',
      'application_set_trusted', 'application_fingerprint',
      'application_is_trusted',
    ]);
  });

  it('round-32: null-fingerprint shortcut fallthrough with a TRUE final verdict resolves true (write path taken, verdict consumed)', async () => {
    // Twin of the false-verdict leg above: the shortcut fingerprint read
    // FAILS (null → currentFingerprint null), so the helper must FALL
    // THROUGH to the atomic set_trusted write — and with the post-write
    // fingerprint matching the prompt-time one and the final verdict
    // TRUE, the whole check resolves true. A fallthrough-to-false mutant
    // would resolve false here with no write and only 2 trusted reads.
    const calls = scriptBackend({
      trusted: [false, true, true],
      fingerprints: ['fp-reviewed', null, 'fp-reviewed'],
    });
    confirmMock.mockResolvedValue(true);
    await expect(ensureApplicationTrusted(app('workshop:app-nullfp-true'))).resolves.toBe(true);
    expect(calls.find(([c]) => c === 'application_set_trusted')?.[1]).toEqual({
      wallpaperId: 'workshop:app-nullfp-true', expectedFingerprint: 'fp-reviewed',
    });
    expect(countCmd(calls, 'application_is_trusted')).toBe(3); // final verdict consumed
    expect(countCmd(calls, 'application_fingerprint')).toBe(3); // prompt, failed shortcut read, post-write re-read
    expect(calls.map(([c]) => c)).toEqual([
      'application_is_trusted', 'application_fingerprint',
      'application_is_trusted', 'application_fingerprint',
      'application_set_trusted', 'application_fingerprint',
      'application_is_trusted',
    ]);
  });

  it('round-32: an is_trusted INITIAL-read rejection propagates (no prompt, no fingerprint read, no write)', async () => {
    const calls = scriptBackend({
      trusted: [false],
      fingerprints: ['fp-reviewed'],
      isTrustedRejects: true,
    });
    confirmMock.mockResolvedValue(true);
    // The very first read rejects: ensureApplicationTrusted must reject
    // with that backend error (callers toast IPC failures) — swallowing
    // it into a prompt/write or a false verdict would fail here.
    await expect(ensureApplicationTrusted(app('workshop:app-isreject'))).rejects.toThrow('is_trusted backend down');
    expect(confirmMock).not.toHaveBeenCalled();
    expect(countCmd(calls, 'application_is_trusted')).toBe(1);
    expect(countCmd(calls, 'application_fingerprint')).toBe(0);
    expect(countCmd(calls, 'application_set_trusted')).toBe(0);
    // Direct helper propagation too.
    await expect(isApplicationTrusted('workshop:app-isreject')).rejects.toThrow('is_trusted backend down');
  });

  it('round-28 #7: application_set_trusted rejection propagates as failure (backend atomic refusal)', async () => {
    // The backend rejects the write atomically (fingerprint changed
    // since review): the rejection must propagate to the caller — a
    // catch-and-continue mutant would resolve from the verdict instead.
    const calls = scriptBackend({
      trusted: [false, false],
      fingerprints: ['fp-reviewed'],
      setTrustedRejects: true,
    });
    confirmMock.mockResolvedValue(true);
    await expect(ensureApplicationTrusted(app('workshop:app-rejected'))).rejects.toThrow(
      'changed since it was reviewed; refusing to trust it',
    );
    expect(countCmd(calls, 'application_set_trusted')).toBe(1);
    expect(calls.find(([c]) => c === 'application_set_trusted')?.[1]).toEqual({
      wallpaperId: 'workshop:app-rejected', expectedFingerprint: 'fp-reviewed',
    });
    // Rejection propagates before any post-write re-read/verdict.
    expect(countCmd(calls, 'application_is_trusted')).toBe(2);
    // Round-31 #13: the dedup entry is cleared on reject — a retry for the
    // SAME id must start a FRESH flight (re-prompt + re-write), not return
    // the settled rejected promise. Script the backend to accept now:
    // false (pre) → false (recheck) → true (final verdict).
    const retryCalls = scriptBackend({
      trusted: [false, false, true],
      fingerprints: ['fp-reviewed'],
      setTrustedRejects: false,
    });
    await expect(ensureApplicationTrusted(app('workshop:app-rejected'))).resolves.toBe(true);
    expect(confirmMock).toHaveBeenCalledTimes(2); // re-prompted on retry
    expect(countCmd(retryCalls, 'application_set_trusted')).toBe(1);
    expect(retryCalls.find(([c]) => c === 'application_set_trusted')?.[1]).toEqual({
      wallpaperId: 'workshop:app-rejected', expectedFingerprint: 'fp-reviewed',
    });
  });

  it('round-29 #9: CONCURRENT calls for DIFFERENT wallpapers keep distinct prompts and verdicts (no global flight)', async () => {
    // Per-id backend script: A is untrusted at prompt time, false at the
    // post-confirm recheck (so the write path runs), true at the final
    // verdict; B is untrusted and its prompt will be DECLINED. A
    // global-flight mutant (one shared in-flight promise regardless of
    // id) would return A's promise for B: one prompt total, B resolving
    // with A's verdict/write.
    const trustedReads: Record<string, number> = {};
    const calls: Array<[string, unknown]> = [];
    invokeMock.mockImplementation(async (cmd: string, args?: unknown) => {
      calls.push([cmd, args]);
      const id = (args as { wallpaperId?: string } | undefined)?.wallpaperId ?? '';
      if (cmd === 'application_is_trusted') {
        trustedReads[id] = (trustedReads[id] ?? 0) + 1;
        if (id === 'workshop:app-cross-a') return trustedReads[id] >= 3; // false, false, true
        return false; // B: never trusted
      }
      if (cmd === 'application_fingerprint') return id === 'workshop:app-cross-a' ? 'fp-a' : 'fp-b';
      if (cmd === 'application_set_trusted') return null;
      throw new Error(`unexpected command ${cmd}`);
    });
    // Distinct prompts, each held open until answered by title.
    const resolvers = new Map<string, (ok: boolean) => void>();
    confirmMock.mockImplementation((title: string) => new Promise<boolean>((resolve) => { resolvers.set(title, resolve); }));
    const a = { wallpaperId: 'workshop:app-cross-a', title: 'App A', type: 'application' as const };
    const b = { wallpaperId: 'workshop:app-cross-b', title: 'App B', type: 'application' as const };
    const first = ensureApplicationTrusted(a);
    const second = ensureApplicationTrusted(b);
    // Cross-id flights are NOT shared.
    expect(second).not.toBe(first);
    await vi.waitFor(() => expect(confirmMock).toHaveBeenCalledTimes(2));
    expect(confirmMock.mock.calls.map(([title]) => String(title)).sort()).toEqual([
      'Run “App A”?', 'Run “App B”?',
    ]);
    // Answer B (decline) FIRST, while A is still pending: B resolves
    // false on its own verdict; A must remain unsettled (no cross-talk).
    let aSettled = false;
    void first.then(() => { aSettled = true; });
    resolvers.get('Run “App B”?')!(false);
    await expect(second).resolves.toBe(false);
    await Promise.resolve();
    expect(aSettled).toBe(false);
    // Now confirm A: its write binds A's own prompt-time fingerprint.
    resolvers.get('Run “App A”?')!(true);
    await expect(first).resolves.toBe(true);
    expect(aSettled).toBe(true);
    const writes = calls.filter(([c]) => c === 'application_set_trusted');
    expect(writes).toEqual([['application_set_trusted', { wallpaperId: 'workshop:app-cross-a', expectedFingerprint: 'fp-a' }]]);
  });

  it('round-30 #16: CONCURRENT calls for DIFFERENT ids with the SAME title keep distinct flights (title-keyed dedup mutant fails)', async () => {
    // Item #9 above uses distinct titles (App A/App B), so a flight map
    // keyed by TITLE (the prompt text) would still dedup correctly there.
    // Here both wallpapers share ONE title: a title-keyed mutant would
    // return the first flight for the second call — one prompt total,
    // and the second id resolving from the first id's verdict/write.
    const trustedReads: Record<string, number> = {};
    const calls: Array<[string, unknown]> = [];
    invokeMock.mockImplementation(async (cmd: string, args?: unknown) => {
      calls.push([cmd, args]);
      const id = (args as { wallpaperId?: string } | undefined)?.wallpaperId ?? '';
      if (cmd === 'application_is_trusted') {
        trustedReads[id] = (trustedReads[id] ?? 0) + 1;
        if (id === 'workshop:app-sametitle-a') return trustedReads[id] >= 3; // false, false, true
        return false; // B: never trusted
      }
      if (cmd === 'application_fingerprint') return id === 'workshop:app-sametitle-a' ? 'fp-same-a' : 'fp-same-b';
      if (cmd === 'application_set_trusted') return null;
      throw new Error(`unexpected command ${cmd}`);
    });
    // Identical prompt titles: collect resolvers in call ORDER (a
    // title-keyed resolver map would collapse them into one entry).
    const resolvers: Array<(ok: boolean) => void> = [];
    confirmMock.mockImplementation(() => new Promise<boolean>((resolve) => { resolvers.push(resolve); }));
    const a = { wallpaperId: 'workshop:app-sametitle-a', title: 'Same Title App', type: 'application' as const };
    const b = { wallpaperId: 'workshop:app-sametitle-b', title: 'Same Title App', type: 'application' as const };
    const first = ensureApplicationTrusted(a);
    const second = ensureApplicationTrusted(b);
    expect(second).not.toBe(first); // distinct flights despite identical titles
    await vi.waitFor(() => expect(confirmMock).toHaveBeenCalledTimes(2));
    expect(confirmMock.mock.calls.map(([title]) => String(title))).toEqual([
      'Run “Same Title App”?', 'Run “Same Title App”?',
    ]);
    // Decline B (the second prompt) while A is still pending: B resolves
    // false on its own verdict; A must remain unsettled.
    let aSettled = false;
    void first.then(() => { aSettled = true; });
    resolvers[1]!(false);
    await expect(second).resolves.toBe(false);
    await Promise.resolve();
    expect(aSettled).toBe(false);
    resolvers[0]!(true);
    await expect(first).resolves.toBe(true);
    expect(aSettled).toBe(true);
    // Exactly one write, bound to A's id + A's own fingerprint.
    const writes = calls.filter(([c]) => c === 'application_set_trusted');
    expect(writes).toEqual([['application_set_trusted', { wallpaperId: 'workshop:app-sametitle-a', expectedFingerprint: 'fp-same-a' }]]);
  });

  it('round-33: a post-confirm RECHECK is_trusted rejection propagates (no shortcut, no write — fail-closed)', async () => {
    // Only the SECOND read rejects: the initial read returns false (the
    // prompt runs, fingerprint captured), the user confirms, and then
    // the recheck read itself fails. The helper must reject with the
    // backend error — a catch-and-treat-as-trusted mutant would take
    // the shortcut (matching fingerprint) and resolve true with no
    // write; a catch-and-treat-as-untrusted mutant would fall through
    // to set_trusted. Both are pinned out below.
    const calls = scriptBackend({
      trusted: [false, true],
      fingerprints: ['fp-recheck-reject'],
      rejectTrustedReads: [2],
    });
    confirmMock.mockResolvedValue(true);
    await expect(ensureApplicationTrusted(app('workshop:app-recheck-reject'))).rejects.toThrow('is_trusted backend down');
    expect(confirmMock).toHaveBeenCalledTimes(1);
    expect(countCmd(calls, 'application_is_trusted')).toBe(2); // initial + rejecting recheck
    expect(countCmd(calls, 'application_fingerprint')).toBe(1); // prompt-time capture only (recheck abort precedes the shortcut read)
    expect(countCmd(calls, 'application_set_trusted')).toBe(0);
  });

  it('round-35: the FINAL post-write verdict (3rd read) rejecting propagates — no success, no run (write landed, verdict unreadable)', async () => {
    // Reads: 1 initial (false → prompt), 2 post-confirm recheck (false →
    // write path), write lands, then the FINAL verdict read (3rd) rejects.
    // The helper returns that verdict directly, so its rejection must
    // propagate: a catch-and-default-true mutant would resolve "may run"
    // with the verdict known-unreadable; a catch-and-false mutant would
    // silently deny. Both are pinned out — the caller sees the backend error.
    const calls = scriptBackend({
      trusted: [false, false],
      fingerprints: ['fp-final-reject'],
      rejectTrustedReads: [3],
    });
    confirmMock.mockResolvedValue(true);
    await expect(ensureApplicationTrusted(app('workshop:app-final-reject'))).rejects.toThrow('is_trusted backend down');
    expect(confirmMock).toHaveBeenCalledTimes(1);
    expect(countCmd(calls, 'application_is_trusted')).toBe(3); // initial + recheck + rejecting final verdict
    expect(countCmd(calls, 'application_fingerprint')).toBe(2); // prompt capture + post-write re-read
    expect(countCmd(calls, 'application_set_trusted')).toBe(1); // the write DID land before the verdict read
  });

  it('round-33 settled-dedup leak: re-calling the SAME id after a DECLINED prompt starts a FRESH flight (settled entry cleared)', async () => {
    // Phase 1: prompt declined → resolves false. If the in-flight map
    // entry leaked past settle, phase 2 would return that settled false
    // promise: no new prompt, no re-reads.
    scriptBackend({ trusted: [false], fingerprints: ['fp-settled-declined'] });
    confirmMock.mockResolvedValue(false);
    await expect(ensureApplicationTrusted(app('workshop:app-settled-declined'))).resolves.toBe(false);
    expect(confirmMock).toHaveBeenCalledTimes(1);
    // Phase 2 (same id): a fresh flight re-reads trust (false), prompts
    // AGAIN (second confirm), and the post-confirm shortcut (true +
    // unchanged fingerprint) resolves true with no write.
    const calls2 = scriptBackend({ trusted: [false, true], fingerprints: ['fp-settled-declined'] });
    confirmMock.mockResolvedValue(true);
    await expect(ensureApplicationTrusted(app('workshop:app-settled-declined'))).resolves.toBe(true);
    expect(confirmMock).toHaveBeenCalledTimes(2); // fresh prompt, not the settled decline
    expect(countCmd(calls2, 'application_is_trusted')).toBe(2);
    expect(countCmd(calls2, 'application_fingerprint')).toBe(2); // prompt capture + shortcut compare
    expect(countCmd(calls2, 'application_set_trusted')).toBe(0);
  });

  it('round-33 settled-dedup leak: re-calling the SAME id after a PRE-TRUSTED resolve starts a FRESH flight (new prompt when trust lapses)', async () => {
    // Phase 1: already trusted before any prompt → resolves true with
    // no prompt/read of fingerprint. A leaked settled entry would make
    // phase 2 (trust now lapsed) resolve stale-true with no prompt.
    scriptBackend({ trusted: [true], fingerprints: ['fp-settled-pretrusted'] });
    confirmMock.mockResolvedValue(true);
    await expect(ensureApplicationTrusted(app('workshop:app-settled-pretrusted'))).resolves.toBe(true);
    expect(confirmMock).not.toHaveBeenCalled();
    // Phase 2 (same id): trust reads false now, so a fresh flight must
    // prompt and take the write path (false → false → true verdict).
    const calls2 = scriptBackend({ trusted: [false, false, true], fingerprints: ['fp-settled-pretrusted'] });
    await expect(ensureApplicationTrusted(app('workshop:app-settled-pretrusted'))).resolves.toBe(true);
    expect(confirmMock).toHaveBeenCalledTimes(1); // fresh prompt on the re-call
    expect(calls2.find(([c]) => c === 'application_set_trusted')?.[1]).toEqual({
      wallpaperId: 'workshop:app-settled-pretrusted', expectedFingerprint: 'fp-settled-pretrusted',
    });
  });

  it('declined prompt returns false and records nothing', async () => {
    const calls = scriptBackend({ trusted: [false], fingerprints: ['fp-reviewed'] });
    confirmMock.mockResolvedValue(false);
    await expect(ensureApplicationTrusted(app('workshop:app-declined'))).resolves.toBe(false);
    expect(countCmd(calls, 'application_set_trusted')).toBe(0);
  });

  it('round-40 #38: CANONICAL parity — type " Application " (padded/cased) does NOT short-circuit: it prompts and records trust like the exact spelling', async () => {
    // ensureApplicationTrusted's non-Application short-circuit must use
    // the same canonical classifier as the store's park gate
    // (isApplicationWallpaperType: Rust-trim + ASCII-fold): the backend
    // accepts " Application " as an Application, so an exact
    // `type !== 'application'` check would resolve TRUE (may run!)
    // with no prompt and no trust write for those spellings.
    const calls = scriptBackend({ trusted: [false, false, true], fingerprints: ['fp-canonical38'] });
    confirmMock.mockResolvedValue(true);
    await expect(ensureApplicationTrusted({ wallpaperId: 'workshop:app-canonical38', title: 'Canonical App38', type: ' Application ' as never })).resolves.toBe(true);
    expect(confirmMock).toHaveBeenCalledTimes(1);
    expect(confirmMock).toHaveBeenCalledWith(
      'Run “Canonical App38”?',
      'Trust and run',
      expect.stringContaining('This Application wallpaper is a program'),
    );
    expect(calls.find(([c]) => c === 'application_set_trusted')?.[1]).toEqual({
      wallpaperId: 'workshop:app-canonical38', expectedFingerprint: 'fp-canonical38',
    });
    expect(countCmd(calls, 'application_is_trusted')).toBe(3);
  });

  it('round-40 #39: set_trusted RETURNS a different fingerprint → abort false (no re-read, no final verdict — returned mismatch decides)', async () => {
    // The write resolves Ok but returns a fingerprint that is NOT the
    // prompt-time one: refusing to run is the only safe verdict, and it
    // must come from the RETURNED mismatch alone (before any
    // current-fingerprint re-read or final is_trusted verdict).
    const calls = scriptBackend({
      trusted: [false, false, true],
      fingerprints: ['fp-reviewed39'],
      setTrustedReturn: 'fp-other39',
    });
    confirmMock.mockResolvedValue(true);
    await expect(ensureApplicationTrusted(app('workshop:app-returned-mismatch39'))).resolves.toBe(false);
    expect(countCmd(calls, 'application_set_trusted')).toBe(1);
    expect(countCmd(calls, 'application_is_trusted')).toBe(2); // initial + recheck only: no final verdict
    expect(countCmd(calls, 'application_fingerprint')).toBe(1); // prompt capture only: no post-write re-read
  });

  it('round-40 #39 twin: set_trusted returns the prompt fingerprint PADDED → trim-match proceeds (re-read + verdict consumed, resolves true)', async () => {
    // fingerprintMatches trims both sides: a returned value differing
    // only by surrounding whitespace is still the reviewed bytes, so
    // the flow proceeds to the re-read + final verdict like the null
    // return. A strict-equality return check would abort false here.
    const calls = scriptBackend({
      trusted: [false, false, true],
      fingerprints: ['fp-reviewed39twin'],
      setTrustedReturn: '  fp-reviewed39twin  ',
    });
    confirmMock.mockResolvedValue(true);
    await expect(ensureApplicationTrusted(app('workshop:app-returned-padded39'))).resolves.toBe(true);
    expect(countCmd(calls, 'application_is_trusted')).toBe(3); // final verdict consumed
    expect(countCmd(calls, 'application_fingerprint')).toBe(2); // prompt capture + post-write re-read
  });

  it('round-40 #40: dedup keys on ID alone — same id with DIFFERENT titles still shares one flight (first title prompts)', async () => {
    // Twin of the same-title dedup leg (round-30 #16 covers different
    // ids / same title): here the ID matches but the caller-held objects
    // carry different titles (stale list vs fresh detail). Dedup must
    // key on the id only — one prompt (the FIRST caller's title), one
    // write, both callers resolving together.
    const calls = scriptBackend({ trusted: [false, false, true], fingerprints: ['fp-sameid40'] });
    let resolveConfirm!: (ok: boolean) => void;
    confirmMock.mockImplementation(() => new Promise<boolean>((resolve) => { resolveConfirm = resolve; }));
    const first = ensureApplicationTrusted({ wallpaperId: 'workshop:app-sameid40', title: 'First Title40', type: 'application' });
    const second = ensureApplicationTrusted({ wallpaperId: 'workshop:app-sameid40', title: 'Second Title40', type: 'application' });
    expect(second).toBe(first);
    await vi.waitFor(() => expect(confirmMock).toHaveBeenCalledTimes(1));
    expect(confirmMock).toHaveBeenCalledWith(
      'Run “First Title40”?',
      'Trust and run',
      expect.stringContaining('This Application wallpaper is a program'),
    );
    resolveConfirm(true);
    await expect(first).resolves.toBe(true);
    await expect(second).resolves.toBe(true);
    expect(countCmd(calls, 'application_set_trusted')).toBe(1);
    expect(calls.find(([c]) => c === 'application_set_trusted')?.[1]).toEqual({
      wallpaperId: 'workshop:app-sameid40', expectedFingerprint: 'fp-sameid40',
    });
  });

  it('round-41 #27 (slice96 High): NEL-padded type "\\u0085application\\u0085" PARKS for trust (rustTrim removes NEL — an ASCII/space-only trim would blind-apply)', async () => {
    // Canonical-classifier differentiator vs rustTrim: U+0085 (NEL) IS
    // Rust whitespace, so the backend accepts this spelling as an
    // Application and the prompt/write path must run — a trim set
    // missing NEL (ASCII space only) would short-circuit TRUE (may run
    // an untrusted program!) with no prompt at all.
    const calls = scriptBackend({ trusted: [false, false, true], fingerprints: ['fp-nel41'] });
    confirmMock.mockResolvedValue(true);
    await expect(ensureApplicationTrusted({ wallpaperId: 'workshop:app-nel41', title: 'NEL App41', type: '\u0085application\u0085' as never })).resolves.toBe(true);
    expect(confirmMock).toHaveBeenCalledTimes(1);
    expect(confirmMock).toHaveBeenCalledWith(
      'Run “NEL App41”?',
      'Trust and run',
      expect.stringContaining('This Application wallpaper is a program'),
    );
    expect(calls.find(([c]) => c === 'application_set_trusted')?.[1]).toEqual({
      wallpaperId: 'workshop:app-nel41', expectedFingerprint: 'fp-nel41',
    });
  });

  it('round-41 #26 (slice96): FEFF-padded type "\\uFEFFapplication\\uFEFF" does NOT park — rustTrim keeps FEFF, so it short-circuits true with NO IPC (a JS-trim classifier would wrongly prompt)', async () => {
    // The FEFF differentiator: JS String.trim REMOVES U+FEFF, Rust trim
    // does NOT — so the backend treats this spelling as a NON-Application
    // type and no trust flow may run. A JS-trimmed classifier would
    // prompt (and write trust) for a type the backend never gates.
    scriptBackend({ trusted: [false], fingerprints: ['fp-feff41'] });
    confirmMock.mockResolvedValue(true);
    await expect(ensureApplicationTrusted({ wallpaperId: 'workshop:app-feff41', title: 'FEFF App41', type: '\uFEFFapplication\uFEFF' as never })).resolves.toBe(true);
    expect(invokeMock).not.toHaveBeenCalled();
    expect(confirmMock).not.toHaveBeenCalled();
  });

  it('non-Application wallpapers short-circuit true with no IPC at all', async () => {
    scriptBackend({ trusted: [false], fingerprints: ['fp'] });
    await expect(ensureApplicationTrusted({ wallpaperId: 'workshop:scene', title: 'Scene', type: 'scene' })).resolves.toBe(true);
    expect(invokeMock).not.toHaveBeenCalled();
    expect(confirmMock).not.toHaveBeenCalled();
  });

  it('round-48 #91 (supersedes round-47 #95): TRUTHY-NONBOOLEAN verdicts — is_trusted resolving "yes"/1/{…} is NOT trusted (===true doctrine): prompt path runs and records trust; falsy non-booleans (0/"") likewise proceed to the prompt path', async () => {
    // Boolean-exact gate (round-48 prod alignment with the store):
    // a truthy non-boolean at the INITIAL gate does NOT
    // short-circuit — fingerprint captured, prompt shown, trust
    // recorded, final strict-true verdict resolves true.
    for (const verdict of ['yes', 1, { trusted: 'hostile47' }] as const) {
      invokeMock.mockReset();
      confirmMock.mockReset();
      const calls = scriptBackend({ trusted: [verdict, verdict, true], fingerprints: ['fp-truthy48'] });
      confirmMock.mockResolvedValue(true);
      const id = `workshop:app-truthy47-${typeof verdict}`;
      await expect(ensureApplicationTrusted(app(id))).resolves.toBe(true);
      expect(countCmd(calls, 'application_is_trusted'), String(verdict)).toBe(3); // initial + recheck + final
      expect(countCmd(calls, 'application_fingerprint'), String(verdict)).toBeGreaterThanOrEqual(1);
      expect(countCmd(calls, 'application_set_trusted'), String(verdict)).toBe(1);
      expect(confirmMock, String(verdict)).toHaveBeenCalledTimes(1);
      // The raw wrapper is boolean-exact: truthy non-booleans read
      // false, only the literal backend `true` reads true.
      const rawId = `workshop:app-truthy47-raw-${typeof verdict}`;
      scriptBackend({ trusted: [verdict], fingerprints: ['fp-unused48'] });
      await expect(isApplicationTrusted(rawId)).resolves.toBe(false);
      scriptBackend({ trusted: [true], fingerprints: ['fp-unused48'] });
      await expect(isApplicationTrusted(rawId)).resolves.toBe(true);
    }
    // Falsy non-boolean at the gate does NOT short-circuit: prompt path runs.
    for (const verdict of [0, ''] as const) {
      invokeMock.mockReset();
      confirmMock.mockReset();
      const calls = scriptBackend({ trusted: [verdict, verdict, true], fingerprints: ['fp-falsy47'] });
      confirmMock.mockResolvedValue(true);
      const id = `workshop:app-falsy47-${String(verdict)}`;
      await expect(ensureApplicationTrusted(app(id))).resolves.toBe(true);
      expect(confirmMock).toHaveBeenCalledTimes(1);
      expect(countCmd(calls, 'application_set_trusted')).toBe(1);
      expect(countCmd(calls, 'application_is_trusted')).toBe(3);
    }
  });

  it('round-47 #95: prompt-time fingerprint UNREADABLE / BLANK / NON-STRING — abort BEFORE prompting (no confirm, no trust write), error names the wallpaper', async () => {
    const cases: Array<{ label: string; fingerprints: unknown[] }> = [
      { label: 'unreadable (invoke throws)', fingerprints: [null] },
      { label: 'blank empty string', fingerprints: [''] },
      { label: 'non-string number', fingerprints: [42] },
      { label: 'non-string object', fingerprints: [{ sha256: 'fp47' }] },
      // Whitespace-only: `currentFingerprint` rust-trims and reads a
      // blank result as missing (round-47 integration fix), so this
      // case aborts BEFORE prompting exactly like the unreadable and
      // blank cases above — it no longer prompts.
      { label: 'blank whitespace-only', fingerprints: ['   '] },
    ];
    for (const { label, fingerprints } of cases) {
      invokeMock.mockReset();
      confirmMock.mockReset();
      const calls = scriptBackend({ trusted: [false], fingerprints });
      confirmMock.mockResolvedValue(true);
      const id = `workshop:app-fp47-${label.length}`;
      await expect(ensureApplicationTrusted(app(id)), label).rejects.toThrow(/Could not read the current executable fingerprint/);
      // Aborted BEFORE the prompt: consent can never bind to unreadable bytes.
      expect(confirmMock, label).not.toHaveBeenCalled();
      expect(countCmd(calls, 'application_set_trusted'), label).toBe(0);
      expect(countCmd(calls, 'application_fingerprint'), label).toBe(1);
      expect(countCmd(calls, 'application_is_trusted'), label).toBe(1); // gate read only
    }
  });
});
