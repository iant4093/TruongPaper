// tests/setupNode.test.ts — NODE-env storage pins (round-40 #44).
// NO environment pragma: this suite runs in vitest's default
// node environment, the twin of tests/setup.test.tsx (jsdom). Together
// they pin the per-env typeof behavior of the storage globals:
//  - jsdom suites: localStorage/sessionStorage are jsdom's window
//    Storage instances (setup.test.tsx; setup.ts stub must NOT fire).
//  - node suites: no window at all; sessionStorage is a functional
//    Storage-shaped global — Node 25+'s native webstorage when present,
//    else the guarded in-memory stub tests/setup.ts defines when the
//    key is absent (supported Node 22). localStorage is deliberately
//    NOT stubbed in node suites (src guards it; covered below).
import { afterEach, describe, expect, it } from 'vitest';

type StorageLike = {
  getItem: (key: string) => string | null;
  setItem: (key: string, value: string) => void;
  removeItem: (key: string) => void;
  clear: () => void;
  key: (index: number) => string | null;
  readonly length: number;
};

const nodeGlobal = globalThis as unknown as {
  window?: unknown;
  sessionStorage?: StorageLike;
  localStorage?: StorageLike;
};

afterEach(() => {
  nodeGlobal.sessionStorage?.clear();
});

describe('node-env storage globals (no jsdom window)', () => {
  it('has no window global (this is the node-environment twin pin)', () => {
    expect(typeof nodeGlobal.window).toBe('undefined');
  });

  it('sessionStorage is a functional object (native Node 25+ or the setup stub on Node 22)', () => {
    const storage = nodeGlobal.sessionStorage;
    expect(storage).toBeTypeOf('object');
    expect(storage).not.toBeNull();
    const s = storage as StorageLike;
    // Full Storage-shaped behavior, whichever implementation provided it:
    // a non-functional placeholder (plain {} / throwing accessor) fails.
    expect(s.getItem('probe-absent')).toBeNull();
    s.setItem('probe-key', 'probe-value');
    expect(s.getItem('probe-key')).toBe('probe-value');
    expect(s.length).toBeGreaterThanOrEqual(1);
    expect(s.key(0)).toBeTypeOf('string');
    s.removeItem('probe-key');
    expect(s.getItem('probe-key')).toBeNull();
    s.setItem('probe-a', '1');
    s.setItem('probe-b', '2');
    expect(s.length).toBe(s.length); // readable, no throw
    s.clear();
    expect(s.length).toBe(0);
    expect(s.getItem('probe-a')).toBeNull();
  });

  it('localStorage is NOT stubbed in node suites: absent, or Node-native functional when present', () => {
    // setup.ts deliberately defines no localStorage stub (src guards
    // `typeof localStorage !== 'undefined'`; a fabricated global would
    // flip those guarded paths in node suites). So the pin is: EITHER
    // the key is absent (Node 22 / Node without --localstorage-file —
    // the supported CI shape), OR Node itself provides a functional
    // native Storage (newer Node with the flag/file configured). A
    // present-but-broken (throwing/placeholder) value fails here.
    if (!('localStorage' in nodeGlobal) || typeof nodeGlobal.localStorage === 'undefined') {
      expect(nodeGlobal.localStorage).toBeUndefined();
      return;
    }
    const s = nodeGlobal.localStorage as StorageLike;
    expect(s).toBeTypeOf('object');
    s.setItem('probe-key', 'probe-value');
    expect(s.getItem('probe-key')).toBe('probe-value');
    s.removeItem('probe-key');
    expect(s.getItem('probe-key')).toBeNull();
  });
});
