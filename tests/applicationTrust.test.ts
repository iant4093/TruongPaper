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
  trusted: boolean[]; // consumed in order; the last value repeats
  fingerprints: Array<string | null>; // consumed in order; the last repeats
};

function scriptBackend({ trusted, fingerprints }: Script) {
  let trustedIdx = 0;
  let fpIdx = 0;
  const calls: Array<[string, unknown]> = [];
  invokeMock.mockImplementation(async (cmd: string, args?: unknown) => {
    calls.push([cmd, args]);
    if (cmd === 'application_is_trusted') {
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
    if (cmd === 'application_set_trusted') return null;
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
    const w = app('workshop:app-dedup');
    const first = ensureApplicationTrusted(w);
    const second = ensureApplicationTrusted(w);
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
    const calls = scriptBackend({
      trusted: [false, false],
      fingerprints: ['fp-reviewed', 'fp-swapped'],
    });
    confirmMock.mockResolvedValue(true);
    await expect(ensureApplicationTrusted(app('workshop:app-swapped2'))).resolves.toBe(false);
    expect(calls.find(([c]) => c === 'application_set_trusted')?.[1]).toEqual({
      wallpaperId: 'workshop:app-swapped2', expectedFingerprint: 'fp-reviewed',
    });
  });

  it('declined prompt returns false and records nothing', async () => {
    const calls = scriptBackend({ trusted: [false], fingerprints: ['fp-reviewed'] });
    confirmMock.mockResolvedValue(false);
    await expect(ensureApplicationTrusted(app('workshop:app-declined'))).resolves.toBe(false);
    expect(countCmd(calls, 'application_set_trusted')).toBe(0);
  });

  it('non-Application wallpapers short-circuit true with no IPC at all', async () => {
    scriptBackend({ trusted: [false], fingerprints: ['fp'] });
    await expect(ensureApplicationTrusted({ wallpaperId: 'workshop:scene', title: 'Scene', type: 'scene' })).resolves.toBe(true);
    expect(invokeMock).not.toHaveBeenCalled();
    expect(confirmMock).not.toHaveBeenCalled();
  });
});
