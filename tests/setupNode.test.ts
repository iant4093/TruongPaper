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
    // Round-41 #60: Node 25+ localStorage SHAPE tolerance — every shape
    // Node/vitest may present must be tolerated WITHOUT calling methods
    // on a non-functional shape: absent key, present-but-undefined,
    // a native functional Storage, an empty-object placeholder ({}
    // with no Storage methods — calling setItem on it would throw),
    // and an accessor whose READ throws (Node's warning-emitting
    // accessor on some builds). Only a fully functional shape (all
    // three methods are functions) is exercised.
    if (!('localStorage' in nodeGlobal)) {
      // Absent entirely (supported Node 22 CI shape).
      expect(nodeGlobal.localStorage).toBeUndefined();
      return;
    }
    let shape: unknown;
    try {
      shape = nodeGlobal.localStorage;
    } catch {
      // Access-throws shape: tolerated (the `in` probe above never
      // invoked the getter; src guards read it the same safe way).
      return;
    }
    if (shape === undefined || shape === null) return; // present-but-undefined
    const s = shape as Partial<StorageLike>;
    const functional = typeof s.getItem === 'function'
      && typeof s.setItem === 'function'
      && typeof s.removeItem === 'function';
    if (!functional) {
      // Empty-object / partial placeholder shape: tolerated as-is —
      // no method calls on a non-functional shape.
      expect(shape).toBeTypeOf('object');
      return;
    }
    const storage = s as StorageLike;
    storage.setItem('probe-key', 'probe-value');
    expect(storage.getItem('probe-key')).toBe('probe-value');
    storage.removeItem('probe-key');
    expect(storage.getItem('probe-key')).toBeNull();
  });

  it('round-41 #61: sessionStorage stub key coercion parity — String(key) on every method, key(index) truncates/coerces', () => {
    // Holds for BOTH providers (setup.ts stub on Node 22, native
    // Storage on Node 25+): Web Storage coerces keys/values to
    // strings and truncates the key() index.
    const s = nodeGlobal.sessionStorage as StorageLike;
    s.clear();
    // Numeric key/value coercion across methods.
    (s.setItem as (k: unknown, v: unknown) => void)(123, 456);
    expect(s.getItem('123')).toBe('456');
    expect((s.getItem as (k: unknown) => string | null)(123)).toBe('456');
    expect(s.length).toBe(1);
    (s.setItem as (k: unknown, v: unknown) => void)('probe-b', '2');
    // key(index): truncation toward zero + coercion; negative/NaN → null.
    expect(s.key(0)).toBe('123');
    expect(s.key(0.9)).toBe('123'); // truncates to 0
    expect(s.key(1.9)).toBe('probe-b'); // truncates to 1
    expect((s.key as (i: unknown) => string | null)('1')).toBe('probe-b');
    expect(s.key(-1)).toBeNull();
    // WebIDL coercion: NaN truncates to 0 (the first key), like native.
    expect((s.key as (i: unknown) => string | null)(Number.NaN)).toBe('123');
    expect(s.key(99)).toBeNull();
    // removeItem coerces its key too.
    (s.removeItem as (k: unknown) => void)(123);
    expect(s.getItem('123')).toBeNull();
    expect(s.length).toBe(1);
    s.clear();
    expect(s.length).toBe(0);
  });

  it('round-42 #98: sessionStorage key() ToUint32 wrap — 2^32 wraps to the first key, negatives wrap modulo 2^32, ±Infinity/NaN read as 0', () => {
    // Holds for BOTH providers (stub on Node 22, native on Node 25+):
    // WebIDL unsigned-long conversion, not trunc-and-clamp — key(2^32)
    // wraps to index 0 (a clamp/array-index read would miss), and
    // key(-2^32+1) wraps to index 1.
    const s = nodeGlobal.sessionStorage as StorageLike;
    s.clear();
    s.setItem('wrap-a', '1');
    s.setItem('wrap-b', '2');
    expect(s.key(4294967296)).toBe('wrap-a'); // 2^32 → 0
    expect(s.key(4294967297)).toBe('wrap-b'); // 2^32+1 → 1
    expect(s.key(-4294967295)).toBe('wrap-b'); // wraps modulo 2^32 → 1
    expect(s.key(-1)).toBeNull(); // wraps to 4294967295 → out of range
    expect((s.key as (i: unknown) => string | null)(Number.POSITIVE_INFINITY)).toBe('wrap-a'); // Infinity → 0
    expect((s.key as (i: unknown) => string | null)(Number.NEGATIVE_INFINITY)).toBe('wrap-a');
    expect((s.key as (i: unknown) => string | null)(Number.NaN)).toBe('wrap-a');
    s.clear();
  });

  it('round-42 #98: sessionStorage stub WebIDL TypeErrors — BigInt/Symbol key() conversions and missing/Symbol arguments on every method', () => {
    // Both providers (native Node Storage and the setup.ts stub) throw
    // TypeError on these; a permissive stub (String(key) everywhere,
    // Number(index) in key) silently accepts them instead.
    const s = nodeGlobal.sessionStorage as StorageLike;
    s.clear();
    s.setItem('probe', 'v');
    const key = s.key as (i?: unknown) => string | null;
    expect(() => key(1n)).toThrow(TypeError);
    expect(() => key(Symbol('x'))).toThrow(TypeError);
    expect(() => key()).toThrow(TypeError);
    const getItem = s.getItem as (k?: unknown) => string | null;
    expect(() => getItem()).toThrow(TypeError);
    expect(() => getItem(Symbol('x'))).toThrow(TypeError);
    const setItem = s.setItem as (k?: unknown, v?: unknown) => void;
    expect(() => setItem()).toThrow(TypeError);
    expect(() => setItem('only-key')).toThrow(TypeError);
    expect(() => setItem(Symbol('x'), 'v')).toThrow(TypeError);
    expect(() => setItem('k', Symbol('x'))).toThrow(TypeError);
    const removeItem = s.removeItem as (k?: unknown) => void;
    expect(() => removeItem()).toThrow(TypeError);
    expect(() => removeItem(Symbol('x'))).toThrow(TypeError);
    // The throwing calls changed nothing.
    expect(s.getItem('probe')).toBe('v');
    expect(s.length).toBe(1);
    s.clear();
  });

  it('round-43 #98: sessionStorage named-property fidelity — item keys are named props (get/has/ownKeys/delete) on BOTH providers', () => {
    // Native Storage is a legacy platform object: stored items surface
    // as named properties. The setup.ts stub must match exactly — a
    // plain-object stub (methods + length only) reads `s.foo` as
    // undefined and hides the item from `in`/Object.keys even though
    // getItem sees it.
    const s = nodeGlobal.sessionStorage as StorageLike & Record<string, unknown>;
    s.clear();
    s.setItem('named-a', '1');
    expect(s['named-a']).toBe('1');
    expect('named-a' in s).toBe(true);
    expect(Object.keys(s)).toContain('named-a');
    expect(Object.getOwnPropertyNames(s)).toContain('named-a');
    // Named WRITE goes through the same store as setItem.
    s['named-b'] = '2';
    expect(s.getItem('named-b')).toBe('2');
    expect(s.length).toBe(2);
    expect(s.key(1)).toBe('named-b');
    // Named DELETE removes the item (and the `in`/keys views with it).
    expect(delete s['named-a']).toBe(true);
    expect(s.getItem('named-a')).toBeNull();
    expect(s['named-a']).toBeUndefined();
    expect('named-a' in s).toBe(false);
    expect(Object.keys(s)).not.toContain('named-a');
    expect(s.length).toBe(1);
    s.clear();
    expect(s.length).toBe(0);
    expect(Object.keys(s)).toEqual([]);
  });

  it('round-43 #98: destructured Storage methods throw Illegal invocation (brand check) on BOTH providers', () => {
    // Native Storage methods require the Storage receiver: a
    // destructured call must throw TypeError, not silently operate on
    // the closure. A permissive stub (arrow methods closing over the
    // backing Map) accepts the destructured call — pin the throw.
    const s = nodeGlobal.sessionStorage as StorageLike;
    s.clear();
    s.setItem('brand-probe', 'v');
    const { getItem, setItem, removeItem, clear, key } = s;
    expect(() => (getItem as (k: string) => string | null)('brand-probe')).toThrow(TypeError);
    expect(() => (setItem as (k: string, v: string) => void)('x', 'y')).toThrow(TypeError);
    expect(() => (removeItem as (k: string) => void)('brand-probe')).toThrow(TypeError);
    expect(() => (clear as () => void)()).toThrow(TypeError);
    expect(() => (key as (i: number) => string | null)(0)).toThrow(TypeError);
    // The throwing calls changed nothing; the method-call form works.
    expect(s.getItem('brand-probe')).toBe('v');
    expect(s.length).toBe(1);
    s.clear();
  });
});
