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
import { afterEach, describe, expect, it, vi } from 'vitest';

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

  it('round-44 #98: reserved names — interface members win over items (named get/has/keys/descriptor exclude reserved; items reachable via Map only) on BOTH providers', () => {
    // Native Storage is a legacy platform object: `length`, the Storage
    // methods and Object.prototype members shadow same-named items for
    // named reads, own-key enumeration and ownership — the items exist
    // only through getItem. A stub that routes named reads to the Map
    // first would serve the item value for `s.length`/`s.toString`.
    const s = nodeGlobal.sessionStorage as StorageLike & Record<string, unknown>;
    s.clear();
    const reserved = ['length', 'getItem', 'setItem', 'removeItem', 'clear', 'key', 'toString', 'constructor', '__proto__', 'hasOwnProperty', 'valueOf'];
    for (const name of reserved) s.setItem(name, `item:${name}`);
    s.setItem('probe-normal', 'normal-value');
    // Interface reads still win.
    expect(s.length).toBe(reserved.length + 1);
    for (const method of ['getItem', 'setItem', 'removeItem', 'clear', 'key']) {
      expect(typeof s[method], method).toBe('function');
    }
    expect(typeof s.toString).toBe('function');
    expect(typeof s.constructor).toBe('function');
    expect(typeof s.hasOwnProperty).toBe('function');
    // __proto__ named read is the prototype, untouched by the item.
    expect(s.__proto__).toBe(Object.getPrototypeOf(s));
    // Items are reachable via getItem only.
    for (const name of reserved) expect(s.getItem(name), name).toBe(`item:${name}`);
    // Own-key views exclude every reserved item, include the normal one.
    expect(Object.keys(s)).toEqual(['probe-normal']);
    expect(Object.prototype.hasOwnProperty.call(s, 'probe-normal')).toBe(true);
    for (const name of reserved) {
      expect(Object.prototype.hasOwnProperty.call(s, name), name).toBe(false);
      expect(Object.getOwnPropertyDescriptor(s, name), name).toBeUndefined();
    }
    expect(Object.getOwnPropertyDescriptor(s, 'probe-normal')).toMatchObject({ value: 'normal-value', enumerable: true, configurable: true, writable: true });
    // `in` still sees the interface members (and the normal item).
    expect('length' in s).toBe(true);
    expect('probe-normal' in s).toBe(true);
    s.clear();
    expect(s.length).toBe(0);
  });

  it('round-44 #98: named SET coerces every string prop into an item (reserved names included) without disturbing the interface, on BOTH providers', () => {
    const s = nodeGlobal.sessionStorage as StorageLike & Record<string, unknown>;
    // Computed-key writes avoid the intersection's readonly/method
    // member types (the runtime behavior is what's under test).
    const setNamed = (key: string | symbol, value: unknown) => {
      (s as unknown as Record<string | symbol, unknown>)[key] = value;
    };
    s.clear();
    const protoBefore = Object.getPrototypeOf(s);
    // `length` assignment is an item write, not a resize.
    setNamed('length', '99');
    expect(s.getItem('length')).toBe('99');
    expect(s.length).toBe(1);
    // Method/Object.prototype names: item stored, member keeps winning.
    setNamed('toString', 'item-toString');
    expect(s.getItem('toString')).toBe('item-toString');
    expect(typeof s.toString).toBe('function');
    setNamed('constructor', 'item-constructor');
    expect(s.getItem('constructor')).toBe('item-constructor');
    expect(typeof s.constructor).toBe('function');
    setNamed('__proto__', 'item-proto');
    expect(s.getItem('__proto__')).toBe('item-proto');
    expect(Object.getPrototypeOf(s)).toBe(protoBefore);
    expect(s.__proto__).toBe(protoBefore);
    setNamed('getItem', 'item-getItem');
    expect(s.getItem('getItem')).toBe('item-getItem');
    expect(typeof s.getItem).toBe('function');
    // Numeric named write coerces key and value; symbol VALUE throws.
    setNamed('123', 456);
    expect(s.getItem('123')).toBe('456');
    expect(s['123']).toBe('456');
    expect(() => { setNamed('sym-value', Symbol('v')); }).toThrow(TypeError);
    // Symbol-NAMED write is silently ignored (no item, no throw).
    const lengthBefore = s.length;
    setNamed(Symbol('ignored'), 'v');
    expect(s.length).toBe(lengthBefore);
    expect(Object.keys(s)).not.toContain('Symbol(ignored)');
    // Reserved items stay out of the own-key views throughout.
    expect(Object.keys(s)).toEqual(['123']);
    s.clear();
    expect(s.length).toBe(0);
  });

  it('round-44 #98: defineProperty routes to item creation (reserved + normal, value coercion) on BOTH providers', () => {
    const s = nodeGlobal.sessionStorage as StorageLike & Record<string, unknown>;
    s.clear();
    Object.defineProperty(s, 'length', { value: 'def-length', enumerable: true, configurable: true, writable: true });
    expect(s.getItem('length')).toBe('def-length');
    expect(s.length).toBe(1); // interface length still the item count
    Object.defineProperty(s, 'toString', { value: 'def-toString', enumerable: true, configurable: true, writable: true });
    expect(s.getItem('toString')).toBe('def-toString');
    expect(typeof s.toString).toBe('function');
    expect(Object.getOwnPropertyDescriptor(s, 'toString')).toBeUndefined();
    // Bare value descriptor (configurable/enumerable default false) also
    // just creates the item natively.
    Object.defineProperty(s, 'bare-reserved', { value: 'bare' });
    expect(s.getItem('bare-reserved')).toBe('bare');
    // Normal name: item + named read + own-key views all see it, coerced.
    Object.defineProperty(s, 'def-normal', { value: 123, enumerable: true, configurable: true, writable: true });
    expect(s.getItem('def-normal')).toBe('123');
    expect(s['def-normal']).toBe('123');
    expect(Object.keys(s)).toContain('def-normal');
    expect(Object.getOwnPropertyDescriptor(s, 'def-normal')).toMatchObject({ value: '123', enumerable: true });
    // Deleting a reserved item removes the item only (interface stays).
    expect(delete (s as unknown as Record<string, unknown>)['length']).toBe(true);
    expect(s.getItem('length')).toBeNull();
    expect(typeof s.length).toBe('number');
    s.clear();
    expect(s.length).toBe(0);
  });

  it('round-45 #98: preventExtensions/seal/freeze throw TypeError and leave the storage fully functional on BOTH providers', () => {
    // Native Storage (Node 25+) and jsdom's refuse to be made
    // non-extensible; the setup.ts stub must match via its
    // preventExtensions trap. A permissive Proxy stub (default trap
    // forwards to a plain target) silently ACCEPTS preventExtensions,
    // after which named writes/descriptors diverge from native.
    const s = nodeGlobal.sessionStorage as StorageLike & Record<string, unknown>;
    s.clear();
    s.setItem('probe', 'v');
    expect(() => Object.preventExtensions(s)).toThrow(TypeError);
    expect(() => Object.seal(s)).toThrow(TypeError);
    expect(() => Object.freeze(s)).toThrow(TypeError);
    // Nothing changed: still extensible, items intact, every write
    // path (setItem, named, defineProperty, delete) still works.
    expect(Object.isExtensible(s)).toBe(true);
    expect(Object.isSealed(s)).toBe(false);
    expect(Object.isFrozen(s)).toBe(false);
    expect(s.getItem('probe')).toBe('v');
    s.setItem('after', '2');
    expect(s.getItem('after')).toBe('2');
    s['named-after'] = '3';
    expect(s.getItem('named-after')).toBe('3');
    Object.defineProperty(s, 'def-after', { value: '4', enumerable: true, configurable: true });
    expect(s.getItem('def-after')).toBe('4');
    expect(delete (s as unknown as Record<string, unknown>)['probe']).toBe(true);
    expect(s.getItem('probe')).toBeNull();
    // A second attempt still throws (no one-time poisoned state).
    expect(() => Object.preventExtensions(s)).toThrow(TypeError);
    s.clear();
    expect(s.length).toBe(0);
  });

  it('round-45 #98: proto/ctor/instanceof parity — Storage-shaped prototype, illegal constructor, methods on the prototype (BOTH providers)', () => {
    const s = nodeGlobal.sessionStorage as StorageLike & Record<string, unknown>;
    const StorageCtor = (globalThis as unknown as { Storage?: new () => unknown }).Storage;
    expect(typeof StorageCtor).toBe('function');
    expect(StorageCtor!.name).toBe('Storage');
    // Instanceof + prototype identity: a plain-object stub (Object.prototype
    // proto, constructor === Object) fails every one of these.
    expect(s instanceof (StorageCtor as never)).toBe(true);
    const proto = Object.getPrototypeOf(s) as Record<string, unknown>;
    // Boolean identity asserts (not expect(proto).toBe(...)): passing
    // the native Storage.prototype object itself to the matcher makes
    // its inspector read the brand-checked `length` getter with the
    // wrong receiver (Illegal invocation) on Node's native Storage.
    expect(proto === (StorageCtor as unknown as { prototype: object }).prototype).toBe(true);
    expect(proto === Object.prototype).toBe(false);
    expect(s.constructor === StorageCtor).toBe(true);
    expect(proto.constructor === StorageCtor).toBe(true);
    // The constructor is illegal to invoke, like the native one.
    expect(() => new StorageCtor!()).toThrow(/Illegal constructor/);
    // Methods live on the prototype, never as own instance properties.
    for (const method of ['getItem', 'setItem', 'removeItem', 'clear', 'key']) {
      expect(Object.prototype.hasOwnProperty.call(s, method), method).toBe(false);
      expect(typeof proto[method], method).toBe('function');
    }
    expect(Object.getOwnPropertyDescriptor(s, 'getItem')).toBeUndefined();
    s.clear();
  });

  it('round-45 #98: key-order tolerant pin — own-key SET equality (not order) for multi-key stub/native parity', () => {
    // Storage key ORDER is insertion order in the spec'd Map-backed
    // model, but the pin contract for the stub is the SET of keys:
    // assert set equality (plus exact length) rather than array order,
    // so a provider legitimately iterating differently does not
    // false-fail while a missing/extra key still does.
    const s = nodeGlobal.sessionStorage as StorageLike & Record<string, unknown>;
    s.clear();
    s.setItem('order-b', '2');
    s.setItem('order-a', '1');
    s.setItem('order-c', '3');
    const keys = Object.keys(s);
    expect(new Set(keys)).toEqual(new Set(['order-b', 'order-a', 'order-c']));
    expect(keys).toHaveLength(3);
    expect(new Set(Object.getOwnPropertyNames(s))).toEqual(new Set(['order-b', 'order-a', 'order-c']));
    // key(i) still walks the same set (values landed intact).
    expect(new Set([s.key(0), s.key(1), s.key(2)])).toEqual(new Set(['order-a', 'order-b', 'order-c']));
    s.clear();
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

  it('round-46 #98: destructured length GETTER throws Illegal invocation (brand check) on BOTH providers', () => {
    // The length accessor is brand-checked like the methods on the
    // native Storage: invoking the prototype getter with a foreign
    // receiver (the destructured-getter shape) throws TypeError
    // instead of leaking the item count. The stub's plain
    // `get length() { return data.size }` leaked it through any
    // receiver — pin the throw on both providers.
    const s = nodeGlobal.sessionStorage as StorageLike;
    s.clear();
    s.setItem('length-brand-probe', 'v');
    const proto = Object.getPrototypeOf(s) as object;
    const desc = Object.getOwnPropertyDescriptor(proto, 'length');
    expect(typeof desc?.get, 'length getter exists on the prototype').toBe('function');
    const getter = desc!.get!;
    expect(() => getter.call({})).toThrow(TypeError);
    expect(() => getter.call(undefined)).toThrow(TypeError);
    expect(() => Reflect.get(proto, 'length', {})).toThrow(TypeError);
    // The throwing reads changed nothing; the normal form works.
    expect(s.length).toBe(1);
    expect(getter.call(s)).toBe(1);
    s.clear();
    expect(s.length).toBe(0);
  });

  it('round-47 #98: symbol-named writes read back RAW on BOTH providers (side-map parity — has/descriptor see it; length/keys/getItem never do)', () => {
    // Native Storage keeps symbol props as ordinary raw backings (an
    // uncoerced 456 round-trips as a NUMBER, and the prop is invisible to
    // the string-item views). The setup.ts stub previously dropped
    // symbol writes entirely (`return true` without storing), so readback
    // was undefined on Node 22 — the side map fixes that.
    const s = nodeGlobal.sessionStorage as StorageLike & Record<string | symbol, unknown>;
    s.clear();
    const sym = Symbol('round47');
    s[sym] = 'sym-value';
    expect(s[sym]).toBe('sym-value');
    expect(sym in s).toBe(true);
    expect(Object.getOwnPropertyDescriptor(s, sym)).toMatchObject({ value: 'sym-value', writable: true, enumerable: true, configurable: true });
    // Raw (uncoerced) storage: a numeric symbol value stays numeric.
    const symNum = Symbol('round47-num');
    s[symNum] = 456;
    expect(s[symNum]).toBe(456);
    // String-item views never see symbol props on either provider.
    expect(s.length).toBe(0);
    expect(Object.keys(s)).toEqual([]);
    expect(s.getItem('Symbol(round47)')).toBeNull();
    expect(Object.getOwnPropertySymbols(s)).not.toContain(sym);
    // defineProperty with a symbol value descriptor stores raw too.
    const symDef = Symbol('round47-def');
    Object.defineProperty(s, symDef, { value: 'def-value', configurable: true, writable: true, enumerable: true });
    expect(s[symDef]).toBe('def-value');
    expect(symDef in s).toBe(true);
    // Delete drops the readback on both providers (post-delete has/
    // descriptor quirks differ natively and are deliberately unpinned).
    expect(delete s[sym]).toBe(true);
    expect(s[sym]).toBeUndefined();
    s.clear();
    expect(s.length).toBe(0);
  });

  it('round-47 #98: length accessor descriptor on the prototype is configurable:false (native parity on BOTH providers)', () => {
    // The stub's object-literal getter reported configurable: true; the
    // native Storage.prototype length accessor is non-configurable.
    const s = nodeGlobal.sessionStorage as StorageLike;
    const proto = Object.getPrototypeOf(s) as object;
    const desc = Object.getOwnPropertyDescriptor(proto, 'length');
    expect(typeof desc?.get).toBe('function');
    expect(desc?.set).toBeUndefined();
    expect(desc?.enumerable).toBe(true);
    expect(desc?.configurable).toBe(false);
  });

  it('round-48 #98: Storage.prototype own-property ORDER pin — length,clear,getItem,key,removeItem,setItem,constructor on BOTH providers', () => {
    const s = nodeGlobal.sessionStorage as StorageLike;
    const proto = Object.getPrototypeOf(s) as object;
    expect(Object.getOwnPropertyNames(proto)).toEqual([
      'length', 'clear', 'getItem', 'key', 'removeItem', 'setItem', 'constructor',
    ]);
  });

  it('round-48 #98: symbol ACCESSOR/generic defineProperty — native legacy-platform shape on BOTH providers (accessor discarded, data backing undefined; no string item)', () => {
    // Native Storage defines a symbol prop as a plain data backing:
    // an accessor descriptor's getter is discarded (value undefined,
    // writable/enumerable/configurable from the define), and a
    // generic descriptor lands the same way. Neither creates a
    // string item or counts toward length.
    const s = nodeGlobal.sessionStorage as StorageLike & Record<string | symbol, unknown>;
    s.clear();
    const symAcc = Symbol('round48-acc');
    expect(() => {
      Object.defineProperty(s, symAcc, { get: () => 'must-not-read', configurable: true, enumerable: true });
    }).not.toThrow();
    expect(s[symAcc]).toBeUndefined();
    expect(Object.getOwnPropertyDescriptor(s, symAcc)).toMatchObject({
      value: undefined, writable: true, enumerable: true, configurable: true,
    });
    const symGen = Symbol('round48-gen');
    expect(() => {
      Object.defineProperty(s, symGen, { configurable: true, enumerable: true });
    }).not.toThrow();
    expect(s[symGen]).toBeUndefined();
    expect(Object.getOwnPropertyDescriptor(s, symGen)).toMatchObject({
      value: undefined, writable: true, enumerable: true, configurable: true,
    });
    expect(s.length).toBe(0);
    expect(s.getItem('Symbol(round48-acc)')).toBeNull();
    expect(Object.keys(s)).toEqual([]);
  });

  it('round-48 #98: reserved-name defineProperty (implicit descriptor) — item stored via getItem, interface wins reads, no own descriptor/keys entry (BOTH providers)', () => {
    // A value define under a reserved name ('length', 'getItem')
    // routes to item creation on the native legacy platform object:
    // getItem sees it and length counts it, but the interface member
    // keeps winning the named read and there is no own descriptor.
    const s = nodeGlobal.sessionStorage as StorageLike & Record<string, unknown>;
    s.clear();
    Object.defineProperty(s, 'length', { value: 'len48', writable: true, enumerable: true });
    expect(s.getItem('length')).toBe('len48');
    expect(typeof s.length).toBe('number');
    expect(s.length).toBe(1);
    expect(Object.keys(s)).toEqual([]);
    expect(Object.getOwnPropertyDescriptor(s, 'length')).toBeUndefined();
    Object.defineProperty(s, 'getItem', { value: 'gi48', writable: true, enumerable: true });
    expect(s.getItem('getItem')).toBe('gi48');
    expect(typeof s.getItem).toBe('function');
    expect(s.length).toBe(2);
    expect(Object.getOwnPropertyDescriptor(s, 'getItem')).toBeUndefined();
    expect(Object.keys(s)).toEqual([]);
    s.removeItem('length');
    s.removeItem('getItem');
    expect(s.length).toBe(0);
    expect(s.getItem('length')).toBeNull();
  });

  // Round-47 #98 LAST LEG (file-local ordering is load-bearing): the
  // nc-define leg below leaves a non-configurable shadow backing on the
  // stub's proxy target (Node 22); no later leg in this file may run
  // Object.keys/descriptor views that would observe it after removal.
  it('round-47 #98: defineProperty with explicit configurable:false + writable value SUCCEEDS as an item write on BOTH providers (define/redefine/readback)', () => {
    // Native Storage routes the define to item creation (succeeds,
    // stores, and a writable re-define updates). The stub's proxy trap
    // previously threw the Proxy invariant TypeError after returning
    // true; the shadow backing fixes define/redefine. The descriptor
    // `configurable` flag itself is NOT pinned (native true, stub
    // necessarily false — see tests/setup.ts), and post-removal
    // has/keys views are not pinned for the same proxy reason.
    const s = nodeGlobal.sessionStorage as StorageLike & Record<string, unknown>;
    s.clear();
    expect(s.length).toBe(0);
    expect(() => {
      Object.defineProperty(s, 'nc-round47', { value: 'v1', configurable: false, writable: true, enumerable: true });
    }).not.toThrow();
    expect(s.getItem('nc-round47')).toBe('v1');
    expect(s['nc-round47']).toBe('v1');
    expect(s.length).toBe(1);
    expect(Object.keys(s)).toContain('nc-round47');
    expect(Object.getOwnPropertyDescriptor(s, 'nc-round47')).toMatchObject({ value: 'v1', writable: true, enumerable: true });
    // Writable re-define with the same nc shape updates the item.
    expect(() => {
      Object.defineProperty(s, 'nc-round47', { value: 'v2', configurable: false, writable: true, enumerable: true });
    }).not.toThrow();
    expect(s.getItem('nc-round47')).toBe('v2');
    expect(s['nc-round47']).toBe('v2');
    expect(Object.getOwnPropertyDescriptor(s, 'nc-round47')).toMatchObject({ value: 'v2', writable: true, enumerable: true });
    // Cleanup via removeItem (the storage-native removal); no keys/has
    // assertions after this point (documented stub divergence above).
    s.removeItem('nc-round47');
    expect(s.getItem('nc-round47')).toBeNull();
  });

  it('round-49 #98: global descriptor shapes match the providers — sessionStorage is an ACCESSOR (get/set, enumerable, configurable), Storage is a non-enumerable data property (BOTH providers)', () => {
    // Node native + vitest jsdom populate both expose the storages
    // as accessors; Node's Storage global is enumerable:false. The
    // setup.ts stub (Node 22 path) must define the same shapes —
    // a writable data descriptor (sessionStorage) or an enumerable
    // Storage diverged on assignment shape and global key views.
    const ssDesc = Object.getOwnPropertyDescriptor(globalThis, 'sessionStorage');
    expect(typeof ssDesc?.get, 'sessionStorage get').toBe('function');
    expect(typeof ssDesc?.set, 'sessionStorage set').toBe('function');
    expect(ssDesc?.enumerable).toBe(true);
    expect(ssDesc?.configurable).toBe(true);
    expect('value' in (ssDesc ?? {})).toBe(false);
    expect('writable' in (ssDesc ?? {})).toBe(false);
    const stDesc = Object.getOwnPropertyDescriptor(globalThis, 'Storage');
    expect(typeof stDesc?.value, 'Storage value').toBe('function');
    expect(stDesc?.writable).toBe(true);
    expect(stDesc?.enumerable).toBe(false);
    expect(stDesc?.configurable).toBe(true);
    expect(Object.keys(globalThis)).not.toContain('Storage');
  });

  it('round-49 #98: reserved reads gated on the ACTUAL prototype — setPrototypeOf(null) un-reserves names (item reads/keys/descriptor win, interface members gone) on BOTH providers', () => {
    // Native Storage resolves named reads through the CURRENT
    // prototype chain: nulling it drops the interface (length/
    // getItem/toString read as items or undefined), while items
    // keep working through the Map-backed named views. A stub
    // hard-coding the reserved set would keep serving interface
    // members after the chain was cut.
    const s = nodeGlobal.sessionStorage as StorageLike & Record<string, unknown>;
    const protoBefore = Object.getPrototypeOf(s);
    s.clear();
    s.setItem('length', 'ITEMLEN49');
    s.setItem('toString', 'ITEMTS49');
    s.setItem('plain49', 'plain-value');
    // Sanity: with the real chain the interface wins.
    expect(typeof s.length).toBe('number');
    expect(s.length).toBe(3);
    try {
      Object.setPrototypeOf(s, null);
      expect(Object.getPrototypeOf(s)).toBeNull();
      // Un-reserved: the ITEMS now win the named reads.
      expect(s.length).toBe('ITEMLEN49');
      expect(s.toString).toBe('ITEMTS49');
      expect(s.getItem).toBeUndefined();
      expect(s.plain49).toBe('plain-value');
      // Own-key/descriptor/has views follow the same un-reservation.
      expect(Object.keys(s)).toEqual(expect.arrayContaining(['length', 'toString', 'plain49']));
      expect(Object.getOwnPropertyDescriptor(s, 'length')).toMatchObject({ value: 'ITEMLEN49', enumerable: true, configurable: true, writable: true });
      expect('toString' in s).toBe(true);
      expect('getItem' in s).toBe(false);
    } finally {
      Object.setPrototypeOf(s, protoBefore);
    }
    // Restored chain: interface wins again, items reachable via getItem.
    expect(typeof s.length).toBe('number');
    expect(typeof s.getItem).toBe('function');
    expect(s.getItem('length')).toBe('ITEMLEN49');
    s.clear();
    expect(s.length).toBe(0);
  });

  it('round-50 #98: reserved reads are receiver-aware — an inheriting child hits Illegal invocation on `length` (brand-checked getter runs with the CALL-SITE receiver), item reads still inherit, direct stub reads unaffected (BOTH providers)', () => {
    const s = nodeGlobal.sessionStorage as StorageLike & Record<string, unknown>;
    const proto = Object.getPrototypeOf(s) as object;
    s.clear();
    s.setItem('plain50', 'pv50');
    s.setItem('length', 'ITEM50');
    const child = Object.create(s) as Record<string, unknown>;
    // Item named reads inherit through the child (native legacy object).
    expect(child.plain50).toBe('pv50');
    // The interface accessor must run with the child as receiver: the
    // native brand check rejects it. A stub resolving reserved reads
    // with the STUB as `this` would wrongly return the item count here.
    expect(() => child.length).toThrow(TypeError);
    expect(() => Reflect.get(proto, 'length', child)).toThrow(TypeError);
    expect(Reflect.get(proto, 'length', s)).toBe(2);
    expect(s.length).toBe(2);
    // Methods read through the child, but calling with the child as
    // `this` is the same Illegal invocation natively.
    expect(typeof child.getItem).toBe('function');
    expect(() => (child.getItem as (k: string) => unknown).call(child, 'plain50')).toThrow(TypeError);
    expect(s.getItem('plain50')).toBe('pv50');
    s.clear();
  });

  it('round-50 #98: reserved EXISTENCE probes never invoke getters — in/descriptor/ownKeys/delete against a counting throwing prototype getter keep the count at 0 (BOTH providers)', () => {
    const s = nodeGlobal.sessionStorage as StorageLike & Record<string, unknown>;
    s.clear();
    s.setItem('length', 'ITEMLEN50');
    s.setItem('plain50', 'pv50');
    const realProto = Object.getPrototypeOf(s) as object;
    let getterCalls = 0;
    const fakeProto: object = Object.create(null);
    Object.defineProperty(fakeProto, 'length', {
      configurable: true, enumerable: true,
      get() { getterCalls += 1; throw new Error('length getter invoked50'); },
    });
    try {
      Object.setPrototypeOf(s, fakeProto);
      // Presence-only probes: the getter must NOT fire (an existence
      // walk that resolves the member value would invoke it and throw).
      expect('length' in s).toBe(true);
      expect(Object.getOwnPropertyDescriptor(s, 'length')).toBeUndefined();
      // Exact-equality on keys is impossible on the stub provider: the
      // round-47 cf:false shadow key is a documented permanent ownKeys
      // resident there. Pin membership/exclusion instead.
      expect(Object.keys(s)).toContain('plain50');
      expect(Object.keys(s)).not.toContain('length');
      expect(getterCalls).toBe(0);
      // Deleting a reserved ITEM is likewise existence-only.
      expect(Reflect.deleteProperty(s, 'length')).toBe(true);
      expect(getterCalls).toBe(0);
    } finally {
      Object.setPrototypeOf(s, realProto);
    }
    expect(s.getItem('length')).toBeNull();
    expect(s.length).toBe(1);
    expect(s.getItem('plain50')).toBe('pv50');
    s.clear();
  });

  it('round-50 #98: set trap is receiver-aware — writes through an inheriting child land OWN on the child, never as storage items; a reserved inherited write refuses without mutating the item (BOTH providers)', () => {
    const s = nodeGlobal.sessionStorage as StorageLike & Record<string, unknown>;
    s.clear();
    s.setItem('length', 'ITEM50c');
    const child = Object.create(s) as Record<string, unknown>;
    child.foo50 = 'child-value';
    expect(child.foo50).toBe('child-value');
    expect(Object.hasOwn(child, 'foo50')).toBe(true);
    expect(s.getItem('foo50')).toBeNull();
    expect(s.foo50).toBeUndefined();
    expect(Object.getOwnPropertyDescriptor(s, 'foo50')).toBeUndefined();
    // Explicit foreign receiver via Reflect.set on the storage itself.
    const child2 = Object.create(s) as Record<string, unknown>;
    expect(Reflect.set(s, 'bar50', 'bar-value', child2)).toBe(true);
    expect(s.getItem('bar50')).toBeNull();
    expect(child2.bar50).toBe('bar-value');
    expect(Object.hasOwn(child2, 'bar50')).toBe(true);
    // Reserved name through the child: getter-only interface member
    // refuses the write; the stored 'length' item is untouched and no
    // own shadow appears on the child.
    expect(Reflect.set(child, 'length', '99')).toBe(false);
    expect(s.getItem('length')).toBe('ITEM50c');
    expect(Object.hasOwn(child, 'length')).toBe(false);
    // A direct write ON the storage itself is still a named item write.
    s.direct50 = 'direct-value';
    expect(s.getItem('direct50')).toBe('direct-value');
    s.clear();
  });

  it('round-51 #98: NON-RESERVED chain members reserve their names — a replacement prototype\'s custom members (own + grandparent, data + counting accessor) win reads over same-named items, keys/descriptor exclude them, existence probes never invoke the accessor; restore un-reserves (BOTH providers)', () => {
    // Round-50 gated reservation on a STATIC snapshot of interface
    // names (length/methods/Object.prototype): a chain member whose
    // name is in no snapshot ('custom51') wrongly let the ITEM win
    // the named read on the stub. Native legacy platform objects
    // resolve through the CURRENT chain descriptors, so any member
    // anywhere above the target reserves the name.
    const s = nodeGlobal.sessionStorage as StorageLike & Record<string, unknown>;
    s.clear();
    s.setItem('custom51', 'ITEM51');
    s.setItem('deep51', 'ITEMDEEP51');
    s.setItem('acc51', 'ITEMACC51');
    s.setItem('length', 'ITEMLEN51');
    s.setItem('plain51', 'plain-value51');
    // Sanity with the real chain: items win their (non-interface) reads.
    expect(s.custom51).toBe('ITEM51');
    expect(Object.keys(s)).toContain('custom51');
    const realProto = Object.getPrototypeOf(s) as object;
    let getterCalls = 0;
    const grand: object = Object.create(null);
    Object.defineProperty(grand, 'deep51', { value: 'DEEP51', configurable: true, enumerable: true });
    const fakeProto: object = Object.create(grand);
    Object.defineProperty(fakeProto, 'custom51', { value: 'CHAIN51', configurable: true, enumerable: true });
    Object.defineProperty(fakeProto, 'acc51', {
      configurable: true, enumerable: true,
      get() { getterCalls += 1; return `ACC51-${getterCalls}`; },
    });
    try {
      Object.setPrototypeOf(s, fakeProto);
      // Data members — own on the fake AND on its grandparent — win
      // over the same-named items (full-chain walk, not level 1).
      expect(s.custom51).toBe('CHAIN51');
      expect(s.deep51).toBe('DEEP51');
      // Existence-only probes never invoke the accessor getter.
      expect('acc51' in s).toBe(true);
      expect(Object.getOwnPropertyDescriptor(s, 'acc51')).toBeUndefined();
      expect(Object.getOwnPropertyDescriptor(s, 'custom51')).toBeUndefined();
      expect(Object.getOwnPropertyDescriptor(s, 'deep51')).toBeUndefined();
      expect(getterCalls).toBe(0);
      // Own-key views exclude every chain-reserved item; names absent
      // from the fake chain ('length', 'plain51') are un-reserved.
      expect(Object.keys(s)).not.toContain('custom51');
      expect(Object.keys(s)).not.toContain('deep51');
      expect(Object.keys(s)).not.toContain('acc51');
      expect(Object.keys(s)).toContain('length');
      expect(Object.keys(s)).toContain('plain51');
      expect(s.length).toBe('ITEMLEN51');
      // A real READ of the accessor runs it exactly once per read.
      expect(s.acc51).toBe('ACC51-1');
      expect(getterCalls).toBe(1);
      // Deleting a chain-reserved item removes the ITEM (existence-
      // only for the accessor) while the chain member keeps winning.
      expect(Reflect.deleteProperty(s, 'custom51')).toBe(true);
      expect(Reflect.deleteProperty(s, 'acc51')).toBe(true);
      expect(getterCalls).toBe(1);
      expect(s.custom51).toBe('CHAIN51');
    } finally {
      Object.setPrototypeOf(s, realProto);
    }
    // Restored chain: items win again; the deleted items stay deleted.
    expect(s.custom51).toBeUndefined();
    expect(s.getItem('custom51')).toBeNull();
    expect(s.getItem('acc51')).toBeNull();
    expect(s.deep51).toBe('ITEMDEEP51');
    expect(typeof s.length).toBe('number');
    expect(s.getItem('length')).toBe('ITEMLEN51');
    s.clear();
    expect(s.length).toBe(0);
  });

  it('round-48 #98: reserved-name defineProperty with explicit configurable:false — define succeeds as item write, interface wins reads (LAST leg: stub shadow backing persists)', () => {
    // Native: the define routes to item creation; 'length' still
    // reads as the numeric count and 'getItem' still reads as the
    // method, while getItem('length'/'getItem') returns the stored
    // strings. Descriptor/keys views for a cf:false reserved define
    // are NOT pinned (the stub's Proxy-invariant shadow backing
    // necessarily diverges there, like the round-47 leg above); the
    // interface-wins reads are the load-bearing behavior. This leg
    // runs LAST in the file because the stub's shadow keys persist.
    const s = nodeGlobal.sessionStorage as StorageLike & Record<string, unknown>;
    s.clear();
    expect(() => {
      Object.defineProperty(s, 'length', { value: 'len48-cf', configurable: false, writable: true, enumerable: true });
    }).not.toThrow();
    expect(s.getItem('length')).toBe('len48-cf');
    expect(typeof s.length).toBe('number');
    expect(s.length).toBe(1);
    expect(() => {
      Object.defineProperty(s, 'getItem', { value: 'gi48-cf', configurable: false, writable: true, enumerable: true });
    }).not.toThrow();
    expect(typeof s.getItem).toBe('function');
    expect(s.getItem('getItem')).toBe('gi48-cf');
    expect(s.length).toBe(2);
    expect(s.getItem('probe-still-works')).toBeNull();
    s.setItem('probe-still-works', 'alive');
    expect(s.getItem('probe-still-works')).toBe('alive');
  });
});

// Round-52 #98: cf:false defineProperty matrix — every shape below is a
// native SUCCESS (item write or no-op) on BOTH providers; the stub's
// shadow backing (tests/setup.ts) must not throw the Proxy invariant
// where the native define succeeds. Descriptor FLAG reports are pinned
// only where both providers agree (non-cf shapes report all-true
// natively and in the stub's Map-only path); cf:false flag reports
// diverge necessarily on the stub (configurable:false shadow) and are
// pinned stub-only in the last leg. These legs run LAST in the file:
// cf shadows persist on the stub instance.
describe('round-52 #98 cf:false defineProperty matrix (BOTH providers)', () => {
  const storage = () => nodeGlobal.sessionStorage as StorageLike & Record<string, unknown> & Record<symbol, unknown>;

  it('string GENERIC define: {} and {configurable:false} are no-op successes — no item, no length change, read undefined', () => {
    const s = storage();
    s.clear();
    expect(() => { Object.defineProperty(s, 'gen52a', {}); }).not.toThrow();
    expect(s.getItem('gen52a')).toBeNull();
    expect(s['gen52a']).toBeUndefined();
    expect(s.length).toBe(0);
    expect(() => { Object.defineProperty(s, 'gen52b', { configurable: false }); }).not.toThrow();
    expect(s.getItem('gen52b')).toBeNull();
    expect(s['gen52b']).toBeUndefined();
    expect(s.length).toBe(0);
    expect(() => { Object.defineProperty(s, 'gen52c', { configurable: false, enumerable: false }); }).not.toThrow();
    expect(s.getItem('gen52c')).toBeNull();
    expect(s.length).toBe(0);
  });

  it('string ACCESSOR define: {get} and {get, configurable:false} are no-op successes — the getter is discarded (read undefined, never invoked)', () => {
    const s = storage();
    s.clear();
    let calls = 0;
    expect(() => {
      Object.defineProperty(s, 'acc52a', { get() { calls += 1; return 'ACC52'; } });
    }).not.toThrow();
    expect(s.getItem('acc52a')).toBeNull();
    expect(s['acc52a']).toBeUndefined();
    expect(s.length).toBe(0);
    expect(() => {
      Object.defineProperty(s, 'acc52b', { configurable: false, get() { calls += 1; return 'ACC52'; } });
    }).not.toThrow();
    expect(s.getItem('acc52b')).toBeNull();
    expect(s['acc52b']).toBeUndefined();
    expect(s.length).toBe(0);
    expect(calls).toBe(0); // discarded getter never ran on either provider
  });

  it('string enumerable:false / writable:false VALUE defines (cf omitted): item stored, descriptor reports all-true, assignment writes succeed', () => {
    const s = storage();
    s.clear();
    expect(() => { Object.defineProperty(s, 'enum52', { value: 'EV52', enumerable: false }); }).not.toThrow();
    expect(s.getItem('enum52')).toBe('EV52');
    expect(s['enum52']).toBe('EV52');
    expect(Object.getOwnPropertyDescriptor(s, 'enum52'))
      .toMatchObject({ value: 'EV52', writable: true, enumerable: true, configurable: true });
    expect(() => { Object.defineProperty(s, 'wfalse52', { value: 'WV52', writable: false }); }).not.toThrow();
    expect(s.getItem('wfalse52')).toBe('WV52');
    expect(Object.getOwnPropertyDescriptor(s, 'wfalse52'))
      .toMatchObject({ value: 'WV52', writable: true, enumerable: true, configurable: true });
    // Reported-writable is real: a plain assignment lands on both.
    s['wfalse52'] = 'WV52-next';
    expect(s.getItem('wfalse52')).toBe('WV52-next');
    expect(s['wfalse52']).toBe('WV52-next');
  });

  it('string cf:false VALUE defines with enumerable:false / writable:false: fresh defines SUCCEED as item writes (readback + getItem + length)', () => {
    const s = storage();
    s.clear();
    expect(() => {
      Object.defineProperty(s, 'cf-enum52', { value: 'CFEV52', configurable: false, enumerable: false });
    }).not.toThrow();
    expect(s.getItem('cf-enum52')).toBe('CFEV52');
    expect(s['cf-enum52']).toBe('CFEV52');
    expect(s.length).toBe(1);
    expect(() => {
      Object.defineProperty(s, 'cf-wfalse52', { value: 'CFWV52', configurable: false, writable: false });
    }).not.toThrow();
    expect(s.getItem('cf-wfalse52')).toBe('CFWV52');
    expect(s['cf-wfalse52']).toBe('CFWV52');
    s['cf-wfalse52'] = 'CFWV52-next';
    expect(s.getItem('cf-wfalse52')).toBe('CFWV52-next'); // assignment lands (native writable)
    expect(s.length).toBe(2);
  });

  it('string cf:false REDEFINE legs: same-shape cf redefine and plain {value} redefine update the item (writable shadow sync)', () => {
    const s = storage();
    s.clear();
    expect(() => {
      Object.defineProperty(s, 'cf-re52', { value: 'R1-52', configurable: false, writable: true, enumerable: true });
    }).not.toThrow();
    expect(s.getItem('cf-re52')).toBe('R1-52');
    expect(() => {
      Object.defineProperty(s, 'cf-re52', { value: 'R2-52', configurable: false, writable: true, enumerable: true });
    }).not.toThrow();
    expect(s.getItem('cf-re52')).toBe('R2-52');
    expect(s['cf-re52']).toBe('R2-52');
    // Plain redefine (cf omitted) after a cf:false define updates too.
    expect(() => { Object.defineProperty(s, 'cf-re52', { value: 'R3-52' }); }).not.toThrow();
    expect(s.getItem('cf-re52')).toBe('R3-52');
    // Generic cf:false redefine is a no-op success (item unchanged).
    expect(() => { Object.defineProperty(s, 'cf-re52', { configurable: false }); }).not.toThrow();
    expect(s.getItem('cf-re52')).toBe('R3-52');
    expect(s.length).toBe(1);
    // Non-cf item redefined with enumerable:false pins all-true still.
    s.setItem('plain-re52', 'P1-52');
    expect(() => { Object.defineProperty(s, 'plain-re52', { value: 'P2-52', enumerable: false }); }).not.toThrow();
    expect(s.getItem('plain-re52')).toBe('P2-52');
    expect(Object.getOwnPropertyDescriptor(s, 'plain-re52'))
      .toMatchObject({ value: 'P2-52', writable: true, enumerable: true, configurable: true });
  });

  it('symbol VALUE/GENERIC/ACCESSOR defines (cf omitted + cf:false): raw readback, in=true, length untouched, accessor getter discarded', () => {
    const s = storage();
    s.clear();
    const valSym = Symbol('val52');
    expect(() => {
      Object.defineProperty(s, valSym, { value: 'SV52', writable: false, enumerable: false });
    }).not.toThrow();
    expect(s[valSym]).toBe('SV52');
    expect(valSym in s).toBe(true);
    expect(s.length).toBe(0);
    const valCfSym = Symbol('valcf52');
    expect(() => {
      Object.defineProperty(s, valCfSym, { value: 'SVCF52', configurable: false, writable: false, enumerable: false });
    }).not.toThrow();
    expect(s[valCfSym]).toBe('SVCF52');
    expect(valCfSym in s).toBe(true);
    expect(s.length).toBe(0);
    const genSym = Symbol('gen52');
    expect(() => { Object.defineProperty(s, genSym, {}); }).not.toThrow();
    expect(s[genSym]).toBeUndefined();
    expect(genSym in s).toBe(true);
    const genCfSym = Symbol('gencf52');
    expect(() => { Object.defineProperty(s, genCfSym, { configurable: false }); }).not.toThrow();
    expect(s[genCfSym]).toBeUndefined();
    expect(genCfSym in s).toBe(true);
    let calls = 0;
    const accSym = Symbol('acc52');
    expect(() => {
      Object.defineProperty(s, accSym, { get() { calls += 1; return 'ACC52'; } });
    }).not.toThrow();
    expect(s[accSym]).toBeUndefined();
    expect(accSym in s).toBe(true);
    const accCfSym = Symbol('acccf52');
    expect(() => {
      Object.defineProperty(s, accCfSym, { configurable: false, get() { calls += 1; return 'ACC52'; } });
    }).not.toThrow();
    expect(s[accCfSym]).toBeUndefined();
    expect(accCfSym in s).toBe(true);
    expect(calls).toBe(0);
    expect(s.length).toBe(0);
    // Symbol re-define (same cf shape, writable) updates the backing.
    // (A writable:false cf shadow's value cannot be re-synced through
    // the proxy target — that combo is not pinned on either provider.)
    const reSym = Symbol('re52');
    expect(() => {
      Object.defineProperty(s, reSym, { value: 'SRE52-1', configurable: false, writable: true, enumerable: true });
    }).not.toThrow();
    expect(() => {
      Object.defineProperty(s, reSym, { value: 'SRE52-2', configurable: false, writable: true, enumerable: true });
    }).not.toThrow();
    expect(s[reSym]).toBe('SRE52-2');
  });

  it('STUB-ONLY cf shadow descriptors: force-installed setup.ts stub reports descriptor-shaped shadows (configurable:false necessarily)', async () => {
    // Force the stub branch: remove both globals, re-import setup.ts.
    // The ambient provider's exact descriptors are restored in finally.
    const g = globalThis as unknown as Record<string, unknown>;
    const ssDesc = Object.getOwnPropertyDescriptor(g, 'sessionStorage');
    const stDesc = Object.getOwnPropertyDescriptor(g, 'Storage');
    const restoreGlobals = () => {
      delete g.sessionStorage;
      delete g.Storage;
      if (ssDesc) Object.defineProperty(g, 'sessionStorage', ssDesc);
      if (stDesc) Object.defineProperty(g, 'Storage', stDesc);
    };
    delete g.sessionStorage;
    delete g.Storage;
    vi.resetModules();
    try {
      await import('./setup');
      const s = g.sessionStorage as StorageLike & Record<string, unknown> & Record<symbol, unknown>;
      expect(s).toBeTypeOf('object');
      s.clear();
      // String cf:false + enumerable:false fresh define succeeds and
      // the stub descriptor RESPECTS it (enumerable:false, cf:false).
      expect(() => {
        Object.defineProperty(s, 'stub-enum52', { value: 'SEV52', configurable: false, enumerable: false });
      }).not.toThrow();
      expect(s.getItem('stub-enum52')).toBe('SEV52');
      expect(Object.getOwnPropertyDescriptor(s, 'stub-enum52'))
        .toMatchObject({ value: 'SEV52', writable: true, enumerable: false, configurable: false });
      // String cf:false + writable:false fresh define succeeds.
      expect(() => {
        Object.defineProperty(s, 'stub-w52', { value: 'SWV52', configurable: false, writable: false });
      }).not.toThrow();
      expect(s.getItem('stub-w52')).toBe('SWV52');
      expect(Object.getOwnPropertyDescriptor(s, 'stub-w52'))
        .toMatchObject({ value: 'SWV52', writable: false, enumerable: true, configurable: false });
      // String cf:false generic define: no item (getItem null, read
      // undefined) even though the invariant shadow stands behind it.
      expect(() => { Object.defineProperty(s, 'stub-gen52', { configurable: false }); }).not.toThrow();
      expect(s.getItem('stub-gen52')).toBeNull();
      expect(s['stub-gen52']).toBeUndefined();
      // Symbol cf:false value define succeeds (previously threw).
      const sym = Symbol('stub-sym52');
      expect(() => {
        Object.defineProperty(s, sym, { value: 'SSV52', configurable: false, writable: false, enumerable: false });
      }).not.toThrow();
      expect(s[sym]).toBe('SSV52');
      expect(Object.getOwnPropertyDescriptor(s, sym))
        .toMatchObject({ value: 'SSV52', writable: false, enumerable: false, configurable: false });
      s.clear();
    } finally {
      restoreGlobals();
      vi.resetModules();
    }
    // Ambient provider functional again after restore.
    const back = storage();
    back.setItem('restore-probe52', 'alive');
    expect(back.getItem('restore-probe52')).toBe('alive');
    back.removeItem('restore-probe52');
  });

  // Round-53 #98: STUB-ONLY legs (force-installed setup.ts stub, like the
  // leg above): trap-level shadow handling so assignments land and
  // get/descriptor/enumeration keep working after cf:false defines whose
  // shadows the Proxy invariants constrain. Native Storage behavior
  // (probed on Node 26): every define is a plain item write reporting
  // all-true flags, assignments/setItem always land, accessor/generic
  // defines are no-ops, promotions succeed, symbols never enumerate, and
  // deleting a symbol accessor returns true — the stub divergences pinned
  // below are exactly the ones the Proxy invariants force.
  const withStub = async (fn: (s: StorageLike & Record<string, unknown> & Record<symbol, unknown>) => void): Promise<void> => {
    const g = globalThis as unknown as Record<string, unknown>;
    const ssDesc = Object.getOwnPropertyDescriptor(g, 'sessionStorage');
    const stDesc = Object.getOwnPropertyDescriptor(g, 'Storage');
    delete g.sessionStorage;
    delete g.Storage;
    vi.resetModules();
    try {
      await import('./setup');
      const s = g.sessionStorage as StorageLike & Record<string, unknown> & Record<symbol, unknown>;
      expect(s).toBeTypeOf('object');
      s.clear();
      fn(s);
    } finally {
      delete g.sessionStorage;
      delete g.Storage;
      if (ssDesc) Object.defineProperty(g, 'sessionStorage', ssDesc);
      if (stDesc) Object.defineProperty(g, 'Storage', stDesc);
      vi.resetModules();
    }
  };

  it('round-53 #98 STUB writable:false assignment/setItem: the item LANDS for getItem in both paths (assignment raises the strict read-only TypeError only after landing), while the named read + descriptor stay frozen at the shadow value (forced divergence: the non-writable target backing may only report its actual value)', async () => {
    await withStub((s) => {
      Object.defineProperty(s, 'r53wf', { value: 'one', writable: false, configurable: false });
      expect(Object.getOwnPropertyDescriptor(s, 'r53wf'))
        .toMatchObject({ value: 'one', writable: false, enumerable: true, configurable: false });
      // Assignment: the set trap stores first, then reports failure — in
      // strict mode the assignment expression throws, but getItem landed.
      expect(() => { s.r53wf = 'two'; }).toThrow(TypeError);
      expect(s.getItem('r53wf')).toBe('two');
      expect(s.r53wf).toBe('one'); // frozen named read (forced)
      expect(Object.getOwnPropertyDescriptor(s, 'r53wf'))
        .toMatchObject({ value: 'one', writable: false, configurable: false });
      // setItem never throws and lands the same way; reads stay frozen.
      expect(() => { s.setItem('r53wf', 'three'); }).not.toThrow();
      expect(s.getItem('r53wf')).toBe('three');
      expect(s.r53wf).toBe('one');
      expect(Object.getOwnPropertyDescriptor(s, 'r53wf')?.value).toBe('one');
      // writable:false with configurable:true creates NO shadow: assignment
      // and setItem land cleanly with all-true descriptors (native parity).
      Object.defineProperty(s, 'r53wfc', { value: 'one', writable: false, configurable: true });
      expect(() => { s.r53wfc = 'two'; }).not.toThrow();
      expect(s.r53wfc).toBe('two');
      expect(s.getItem('r53wfc')).toBe('two');
      s.setItem('r53wfc', 'three');
      expect(s.r53wfc).toBe('three');
      expect(Object.getOwnPropertyDescriptor(s, 'r53wfc'))
        .toMatchObject({ value: 'three', writable: true, enumerable: true, configurable: true });
    });
    // Ambient provider functional again after restore.
    expect(storage().getItem('r53wf')).toBeNull();
  });

  it('round-53 #98 STUB promotion-after-accessor/generic: accessor shadows are setter-backed so assignments land; data promotions over accessor/generic cf:false shadows throw the define invariant AFTER the value landed (read/getItem show it, descriptors stay target-consistent, enumeration keeps working)', async () => {
    await withStub((s) => {
      // Accessor cf:false: no item natively; assignment lands via the setter-backed shadow.
      let accCalls = 0;
      Object.defineProperty(s, 'r53acc', { configurable: false, enumerable: true, get() { accCalls += 1; return 'ACC53'; } });
      expect(s.r53acc).toBeUndefined();
      expect(s.getItem('r53acc')).toBeNull();
      expect(() => { s.r53acc = 'via-assign'; }).not.toThrow();
      expect(s.getItem('r53acc')).toBe('via-assign');
      expect(s.r53acc).toBe('via-assign');
      expect(accCalls).toBe(0); // the user getter is never invoked through the proxy
      // Promotion accessor -> data (cf:false): the define throws the Proxy
      // invariant, but the value landed in the item store first.
      expect(() => {
        Object.defineProperty(s, 'r53acc', { value: 'promoted53', writable: true, configurable: false });
      }).toThrow(TypeError);
      expect(s.getItem('r53acc')).toBe('promoted53');
      expect(s.r53acc).toBe('promoted53');
      expect(Object.getOwnPropertyDescriptor(s, 'r53acc')?.configurable).toBe(false); // accessor-shaped (forced)
      expect(Object.keys(s)).toContain('r53acc'); // enumeration not poisoned
      // Generic cf:false -> data cf:true promotion: same forced throw, value landed.
      Object.defineProperty(s, 'r53gen', { configurable: false, enumerable: true });
      expect(s.getItem('r53gen')).toBeNull();
      expect(() => {
        Object.defineProperty(s, 'r53gen', { value: 'genpromoted53', writable: true, configurable: true });
      }).toThrow(TypeError);
      expect(s.r53gen).toBe('genpromoted53');
      expect(s.getItem('r53gen')).toBe('genpromoted53');
      expect(Object.getOwnPropertyDescriptor(s, 'r53gen'))
        .toMatchObject({ value: 'genpromoted53', configurable: false });
      // Generic cf:false -> accessor cf:false: throws, and NO item is created.
      Object.defineProperty(s, 'r53genacc', { configurable: false, enumerable: true });
      expect(() => {
        Object.defineProperty(s, 'r53genacc', { configurable: false, get: () => 'should-not-land' });
      }).toThrow(TypeError);
      expect(s.r53genacc).toBeUndefined();
      expect(s.getItem('r53genacc')).toBeNull();
      expect(Object.keys(s)).toContain('r53genacc'); // invariant shadow still enumerates
    });
  });

  it('round-53 #98 STUB ownKeys enumeration after a SYMBOL define: enumeration no longer throws (symbol shadow keys are included for the invariant), Object.keys still excludes symbols by type, and plain (unshadowed) symbols stay unenumerated like native', async () => {
    await withStub((s) => {
      s.setItem('r53key', 'v53');
      const sym = Symbol('r53sym');
      Object.defineProperty(s, sym, { value: 'sym53', writable: false, configurable: false, enumerable: true });
      expect(s[sym]).toBe('sym53');
      expect(Object.getOwnPropertyDescriptor(s, sym))
        .toMatchObject({ value: 'sym53', writable: false, enumerable: true, configurable: false });
      // Enumeration works (previously threw the ownKeys invariant):
      expect(Object.keys(s)).toContain('r53key');
      expect(Object.keys(s)).not.toContain(sym as unknown as string);
      expect(Reflect.ownKeys(s)).toContain(sym); // forced: invariant requires non-configurable target keys
      expect(Object.getOwnPropertySymbols(s)).toContain(sym); // forced divergence (native lists none)
      // A plain symbol assignment (no shadow) is NOT enumerated, like native.
      const plain = Symbol('r53plain');
      s[plain] = 'plain53';
      expect(s[plain]).toBe('plain53');
      expect(Object.getOwnPropertySymbols(s)).not.toContain(plain);
      expect(Reflect.ownKeys(s)).not.toContain(plain);
    });
  });

  it('round-53 #98 STUB delete of a cf symbol-accessor: Reflect.deleteProperty reports false honestly (no invariant throw), the side entry + accessor descriptor persist (read stays undefined) — native delete returns true yet leaves its data-shaped descriptor standing, so only the return value diverges (forced)', async () => {
    await withStub((s) => {
      const sym = Symbol('r53delacc');
      let calls = 0;
      Object.defineProperty(s, sym, { configurable: false, enumerable: true, get() { calls += 1; return 'ACC53'; } });
      expect(s[sym]).toBeUndefined();
      expect(sym in s).toBe(true);
      expect(Reflect.deleteProperty(s, sym)).toBe(false);
      expect(s[sym]).toBeUndefined(); // unchanged: accessor getter still discarded
      expect(calls).toBe(0);
      const d = Object.getOwnPropertyDescriptor(s, sym);
      expect(d?.configurable).toBe(false); // descriptor persists (accessor-shaped, forced)
      expect(typeof d?.get).toBe('function');
      // The delete OPERATOR in strict mode surfaces the falsish trap as a
      // TypeError (native returns true and cannot throw here).
      expect(() => { delete s[sym]; }).toThrow(TypeError);
      expect(s[sym]).toBeUndefined();
      // String accessor twin: assignment lands (setter-backed), delete reports false.
      Object.defineProperty(s, 'r53delaccs', { configurable: false, get: () => 'ACC53S' });
      expect(() => { s.r53delaccs = 'landed53'; }).not.toThrow();
      expect(s.getItem('r53delaccs')).toBe('landed53');
      expect(Reflect.deleteProperty(s, 'r53delaccs')).toBe(false);
      expect(s.getItem('r53delaccs')).toBeNull(); // item removed by the delete leg, shadow stands
    });
  });

  it('round-54 #98 STUB symbol writable:false cf write-after: assignment REFUSES without landing (strict TypeError, read + descriptor unchanged — no getItem escape hatch exists for symbols, so the side entry must not desync from the non-writable backing); the cf:true twin lands cleanly', async () => {
    await withStub((s) => {
      const sym = Symbol('r54symwf');
      Object.defineProperty(s, sym, { value: 'one54', writable: false, configurable: false, enumerable: true });
      expect(s[sym]).toBe('one54');
      expect(() => { s[sym] = 'two54'; }).toThrow(TypeError);
      expect(s[sym]).toBe('one54'); // unchanged: refused, not landed
      expect(Object.getOwnPropertyDescriptor(s, sym))
        .toMatchObject({ value: 'one54', writable: false, enumerable: true, configurable: false });
      expect(() => Object.keys(s)).not.toThrow(); // enumeration unpoisoned
      // cf:true writable:false twin: no shadow — assignment lands like a
      // plain item write with all-true descriptor (native parity).
      const symC = Symbol('r54symwfc');
      Object.defineProperty(s, symC, { value: 'one54c', writable: false, configurable: true, enumerable: true });
      expect(() => { s[symC] = 'two54c'; }).not.toThrow();
      expect(s[symC]).toBe('two54c');
      expect(Object.getOwnPropertyDescriptor(s, symC))
        .toMatchObject({ value: 'two54c', writable: true, enumerable: true, configurable: true });
    });
  });

  it('round-54 #98 STUB set-only accessor cf read-after-write: the user setter is DISCARDED (never called — native accessor defines are no-ops); assignment + setItem land for getItem, while the named read stays undefined (forced: the [[Get]] invariant requires undefined for a getter-less accessor backing — reporting the landed item would THROW on read); descriptor stays accessor-shaped', async () => {
    await withStub((s) => {
      let setterCalls = 0;
      Object.defineProperty(s, 'r54setonly', {
        configurable: false,
        enumerable: true,
        set() { setterCalls += 1; },
      });
      expect(s.r54setonly).toBeUndefined();
      expect(s.getItem('r54setonly')).toBeNull();
      expect(() => { s.r54setonly = 'landed54'; }).not.toThrow();
      expect(s.r54setonly).toBeUndefined(); // frozen read (forced, see title) — must NOT throw
      expect(s.getItem('r54setonly')).toBe('landed54');
      expect(setterCalls).toBe(0); // user's setter never invoked through the proxy
      const d = Object.getOwnPropertyDescriptor(s, 'r54setonly');
      expect(d?.configurable).toBe(false); // accessor-shaped backing (forced divergence)
      expect(typeof d?.set).toBe('function');
      expect(d?.get).toBeUndefined();
      // setItem also lands in the same item store; the read stays frozen.
      s.setItem('r54setonly', 'via-setitem54');
      expect(s.r54setonly).toBeUndefined();
      expect(s.getItem('r54setonly')).toBe('via-setitem54');
      expect(setterCalls).toBe(0);
    });
  });

  it('round-54 #98 STUB generic writable:false cf write-after: assignment raises the strict read-only TypeError only AFTER the item lands for getItem (forced: the invariant backing is writable:false), while the named read + descriptor stay frozen at the backing value (undefined) instead of throwing the [[Get]] invariant', async () => {
    await withStub((s) => {
      Object.defineProperty(s, 'r54genwf', { writable: false, configurable: false, enumerable: true });
      expect(s.r54genwf).toBeUndefined();
      expect(s.getItem('r54genwf')).toBeNull();
      expect(() => { s.r54genwf = 'landed54'; }).toThrow(TypeError);
      expect(s.getItem('r54genwf')).toBe('landed54'); // item landed despite the refusal
      expect(s.r54genwf).toBeUndefined(); // frozen named read — must NOT throw
      expect(Object.getOwnPropertyDescriptor(s, 'r54genwf'))
        .toMatchObject({ value: undefined, writable: false, enumerable: true, configurable: false });
      // setItem twin: never throws, lands, named read still frozen.
      expect(() => { s.setItem('r54genwf', 'via-setitem54'); }).not.toThrow();
      expect(s.getItem('r54genwf')).toBe('via-setitem54');
      expect(s.r54genwf).toBeUndefined();
      expect(() => Object.keys(s)).not.toThrow();
    });
  });

  it('round-54 #98 STUB receiver-child ACCESSOR writes: a write through a child inheriting from the stub lands as an OWN data property on the CHILD (native parity) — the accessor shadow never intercepts it (user setter uncalled, storage item/read untouched); get-only accessor twin included', async () => {
    await withStub((s) => {
      let setterCalls = 0;
      Object.defineProperty(s, 'r54accchild', {
        configurable: false,
        enumerable: true,
        get() { return 'GET54'; },
        set() { setterCalls += 1; },
      });
      const child = Object.create(s) as Record<string, unknown>;
      expect(child.r54accchild).toBeUndefined();
      expect(() => { child.r54accchild = 'childval54'; }).not.toThrow();
      expect(child.r54accchild).toBe('childval54');
      expect(Object.getOwnPropertyDescriptor(child, 'r54accchild'))
        .toMatchObject({ value: 'childval54', writable: true, enumerable: true, configurable: true });
      expect(setterCalls).toBe(0); // backing/user setter never invoked for a child write
      expect(s.r54accchild).toBeUndefined(); // storage itself untouched
      expect(s.getItem('r54accchild')).toBeNull();
      // Get-only accessor shadow twin (default backing setter that would
      // otherwise store into the stub Map): same child-own landing.
      Object.defineProperty(s, 'r54getonlychild', {
        configurable: false,
        enumerable: true,
        get() { return 'GETONLY54'; },
      });
      const child2 = Object.create(s) as Record<string, unknown>;
      expect(() => { child2.r54getonlychild = 'child2val54'; }).not.toThrow();
      expect(child2.r54getonlychild).toBe('child2val54');
      expect(Object.getOwnPropertyDescriptor(child2, 'r54getonlychild'))
        .toMatchObject({ value: 'child2val54', writable: true, configurable: true });
      expect(s.getItem('r54getonlychild')).toBeNull();
      expect(s.r54getonlychild).toBeUndefined();
    });
  });

  it('round-54 #98 STUB child writable:false writes: a child inheriting from the stub lands a writable:false cf:false shadowed name as an OWN data property on the child (native target shape) — the assignment expression raises the strict TypeError (forced: a truish trap report would trip the [[Set]] invariant against the non-writable target backing, which the trap honestly refuses) but the child own value sticks and the storage read/getItem are unchanged; symbol twin included', async () => {
    await withStub((s) => {
      Object.defineProperty(s, 'r54wfchild', { value: 'one54', writable: false, configurable: false });
      const child = Object.create(s) as Record<string, unknown>;
      expect(child.r54wfchild).toBe('one54'); // inherited read
      expect(() => { child.r54wfchild = 'two54'; }).toThrow(TypeError);
      expect(child.r54wfchild).toBe('two54'); // landed as child's OWN property despite the refusal
      expect(Object.getOwnPropertyDescriptor(child, 'r54wfchild'))
        .toMatchObject({ value: 'two54', writable: true, enumerable: true, configurable: true });
      expect(s.r54wfchild).toBe('one54'); // storage shadow untouched
      expect(s.getItem('r54wfchild')).toBe('one54');
      // Symbol writable:false shadow twin.
      const sym = Symbol('r54symwfchild');
      Object.defineProperty(s, sym, { value: 'symone54', writable: false, configurable: false, enumerable: true });
      const childSym = Object.create(s) as Record<symbol, unknown>;
      expect(childSym[sym]).toBe('symone54');
      expect(() => { childSym[sym] = 'symtwo54'; }).toThrow(TypeError);
      expect(childSym[sym]).toBe('symtwo54');
      expect(Object.getOwnPropertyDescriptor(childSym, sym))
        .toMatchObject({ value: 'symtwo54', writable: true, configurable: true });
      expect(s[sym]).toBe('symone54');
    });
  });

  it('round-55 #98 STUB wf-cf REDEFINE legs: a different-value data redefine over a writable:false cf:false shadow REFUSES cleanly (ordinary TypeError, nothing lands) and same-value redefines succeed; writable:true / accessor / enumerable:false redefines likewise refuse with the shadow + descriptor untouched and enumeration unpoisoned (previously the desynced shadow made every later descriptor read and Object.keys throw the Proxy invariant)', async () => {
    await withStub((s) => {
      Object.defineProperty(s, 'r55wf', { value: 'one55', writable: false, configurable: false, enumerable: true });
      expect(s.r55wf).toBe('one55');
      // Same-value redefine: succeeds (the value already matches the backing).
      expect(() => Object.defineProperty(s, 'r55wf', { value: 'one55', writable: false, configurable: false })).not.toThrow();
      expect(s.r55wf).toBe('one55');
      expect(s.getItem('r55wf')).toBe('one55');
      // Different-value redefine: ordinary TypeError BEFORE landing —
      // getItem/read/descriptor all keep the original value.
      expect(() => Object.defineProperty(s, 'r55wf', { value: 'two55', writable: false, configurable: false })).toThrow(TypeError);
      expect(s.r55wf).toBe('one55');
      expect(s.getItem('r55wf')).toBe('one55'); // NOT landed (clean refusal)
      expect(Object.getOwnPropertyDescriptor(s, 'r55wf'))
        .toMatchObject({ value: 'one55', writable: false, enumerable: true, configurable: false });
      // Shape-changing redefines refuse too, shadow untouched.
      expect(() => Object.defineProperty(s, 'r55wf', { writable: true })).toThrow(TypeError);
      expect(() => Object.defineProperty(s, 'r55wf', { get: () => 'ACC55' })).toThrow(TypeError);
      expect(() => Object.defineProperty(s, 'r55wf', { enumerable: false })).toThrow(TypeError);
      expect(s.r55wf).toBe('one55');
      expect(Object.getOwnPropertyDescriptor(s, 'r55wf'))
        .toMatchObject({ value: 'one55', writable: false, enumerable: true, configurable: false });
      // Enumeration survived every refused redefine.
      expect(() => Object.keys(s)).not.toThrow();
      expect(Object.keys(s)).toContain('r55wf');
      // A plain {value} redefine (cf omitted) with a different value refuses the same way.
      expect(() => Object.defineProperty(s, 'r55wf', { value: 'three55' })).toThrow(TypeError);
      expect(s.getItem('r55wf')).toBe('one55');
    });
  });

  it('round-55 #98 STUB symbol wf-cf REDEFINE leg: a different-value redefine over a writable:false cf:false symbol shadow refuses cleanly (ordinary TypeError before the side map moves — read + descriptor keep the original, enumeration unpoisoned); same-value redefine succeeds', async () => {
    await withStub((s) => {
      const sym = Symbol('r55symwf');
      Object.defineProperty(s, sym, { value: 'one55', writable: false, configurable: false, enumerable: true });
      expect(s[sym]).toBe('one55');
      expect(() => Object.defineProperty(s, sym, { value: 'two55', writable: false, configurable: false })).toThrow(TypeError);
      expect(s[sym]).toBe('one55'); // side entry unmoved (previously desynced: reads threw)
      expect(Object.getOwnPropertyDescriptor(s, sym))
        .toMatchObject({ value: 'one55', writable: false, enumerable: true, configurable: false });
      expect(() => Object.keys(s)).not.toThrow();
      expect(() => Object.defineProperty(s, sym, { value: 'one55', writable: false, configurable: false })).not.toThrow();
      expect(s[sym]).toBe('one55');
    });
  });

  it('round-55 #98 STUB symbol SET-ONLY accessor leg: assignment lands on the side map (user setter uncalled) while every named read stays undefined without throwing (the [[Get]] invariant requires undefined for a getter-less backing — reporting the landed side value threw on read); descriptor stays accessor-shaped and delete reports false honestly', async () => {
    await withStub((s) => {
      const sym = Symbol('r55symsetonly');
      let setterCalls = 0;
      Object.defineProperty(s, sym, {
        configurable: false,
        enumerable: true,
        set() { setterCalls += 1; },
      });
      expect(s[sym]).toBeUndefined();
      expect(() => { s[sym] = 'landed55'; }).not.toThrow();
      expect(s[sym]).toBeUndefined(); // must NOT throw (forced frozen read)
      expect(setterCalls).toBe(0); // user's setter never invoked through the proxy
      const d = Object.getOwnPropertyDescriptor(s, sym);
      expect(d?.configurable).toBe(false); // accessor-shaped backing (forced divergence)
      expect(typeof d?.set).toBe('function');
      expect(d?.get).toBeUndefined();
      // A second assignment likewise lands invisibly; reads stay undefined.
      expect(() => { s[sym] = 'landed55b'; }).not.toThrow();
      expect(s[sym]).toBeUndefined();
      expect(setterCalls).toBe(0);
      // Delete reports false honestly and the accessor shadow persists.
      expect(Reflect.deleteProperty(s, sym)).toBe(false);
      expect(s[sym]).toBeUndefined();
      expect(() => Object.keys(s)).not.toThrow();
    });
  });

  it('round-55 #98 STUB removal-after-wf legs: removeItem/clear after a writable:false cf:false define drop the ITEM (getItem null, length falls) while the frozen named read + descriptor persist (forced: the non-configurable backing cannot leave, and reporting undefined for it throws the [[Get]] invariant); deleteProperty reports false and enumeration keeps working throughout', async () => {
    await withStub((s) => {
      Object.defineProperty(s, 'r55wfrem', { value: 'one55', writable: false, configurable: false, enumerable: true });
      s.setItem('r55wfother', 'x55');
      expect(s.length).toBe(2);
      expect(s.r55wfrem).toBe('one55');
      // removeItem: item gone, backing frozen.
      s.removeItem('r55wfrem');
      expect(s.getItem('r55wfrem')).toBeNull();
      expect(s.length).toBe(1);
      expect(s.r55wfrem).toBe('one55'); // frozen read survives removal (forced, must not throw)
      expect('r55wfrem' in s).toBe(true); // shadow stands (forced divergence from native false)
      expect(Object.getOwnPropertyDescriptor(s, 'r55wfrem'))
        .toMatchObject({ value: 'one55', writable: false, enumerable: true, configurable: false });
      // deleteProperty: honest false, shadow + frozen read persist.
      expect(Reflect.deleteProperty(s, 'r55wfrem')).toBe(false);
      expect(s.r55wfrem).toBe('one55');
      expect(s.getItem('r55wfrem')).toBeNull();
      // clear(): every item drops; the frozen shadow read still persists.
      s.clear();
      expect(s.getItem('r55wfother')).toBeNull();
      expect(s.length).toBe(0);
      expect(s.r55wfrem).toBe('one55');
      expect(() => Object.keys(s)).not.toThrow();
      expect(Object.keys(s)).toContain('r55wfrem'); // non-configurable shadow key (forced)
      // setItem after removal re-lands the item for getItem; the named read stays frozen.
      s.setItem('r55wfrem', 'back55');
      expect(s.getItem('r55wfrem')).toBe('back55');
      expect(s.length).toBe(1);
      expect(s.r55wfrem).toBe('one55');
    });
  });

  it('round-55 #98 STUB data define over a writable:false GENERIC cf shadow: the define throws the Proxy invariant AFTER the value landed for getItem (pinned forced shape, twin of the round-53 promotion leg) — the named read stays frozen at undefined and the descriptor/enumeration stay consistent', async () => {
    await withStub((s) => {
      Object.defineProperty(s, 'r55genwf', { writable: false, configurable: false, enumerable: true });
      expect(s.r55genwf).toBeUndefined();
      expect(s.getItem('r55genwf')).toBeNull();
      expect(() => Object.defineProperty(s, 'r55genwf', { value: 'landed55', writable: true, configurable: false })).toThrow(TypeError);
      expect(s.getItem('r55genwf')).toBe('landed55'); // landed before the forced throw
      expect(s.r55genwf).toBeUndefined(); // frozen read (must not throw)
      expect(Object.getOwnPropertyDescriptor(s, 'r55genwf'))
        .toMatchObject({ writable: false, enumerable: true, configurable: false });
      expect(Object.keys(s)).toContain('r55genwf');
    });
  });

  it('round-56 #98 STUB symbol wf-cf DELETE leg: deleting a writable:false cf:false symbol shadow reports false honestly WITHOUT dropping the side entry — the frozen read + descriptor persist (reporting the dropped undefined against the non-writable backing threw the Proxy invariant on every later descriptor read); the writable:true cf symbol twin deletes the side entry (read undefined, descriptor undefined) while its shadow stands', async () => {
    await withStub((s) => {
      const sym = Symbol('r56symwfdel');
      Object.defineProperty(s, sym, { value: 'one56', writable: false, configurable: false, enumerable: true });
      expect(s[sym]).toBe('one56');
      expect(Reflect.deleteProperty(s, sym)).toBe(false);
      expect(s[sym]).toBe('one56'); // frozen read survives (must not throw)
      expect(Object.getOwnPropertyDescriptor(s, sym))
        .toMatchObject({ value: 'one56', writable: false, enumerable: true, configurable: false });
      expect(() => { delete s[sym]; }).toThrow(TypeError);
      expect(s[sym]).toBe('one56');
      expect(() => Object.keys(s)).not.toThrow();
      // Writable:true cf symbol twin: the side entry drops (read +
      // descriptor go undefined) but the non-configurable shadow stands.
      const symW = Symbol('r56symwdel');
      Object.defineProperty(s, symW, { value: 'w56', writable: true, configurable: false, enumerable: true });
      expect(s[symW]).toBe('w56');
      expect(Reflect.deleteProperty(s, symW)).toBe(false);
      expect(s[symW]).toBeUndefined();
      expect(Object.getOwnPropertyDescriptor(s, symW)?.value).toBeUndefined();
      expect(Object.getOwnPropertyDescriptor(s, symW)?.configurable).toBe(false);
      expect(() => Object.keys(s)).not.toThrow();
    });
  });

  it('round-56 #95/#98 STUB symbol wf-cf GENERIC shape-change redefines: writable:true / enumerable-change / configurable:true generic redefines over a writable:false cf:false symbol shadow REFUSE cleanly (ordinary TypeError BEFORE the side map moves — previously the trap stored undefined on the side map, desyncing it from the non-writable backing so every later read/descriptor threw the Proxy invariant); a no-change generic {writable:false} redefine succeeds without moving anything', async () => {
    await withStub((s) => {
      const sym = Symbol('r56symwfgen');
      Object.defineProperty(s, sym, { value: 'one56', writable: false, configurable: false, enumerable: true });
      expect(s[sym]).toBe('one56');
      expect(() => Object.defineProperty(s, sym, { writable: true })).toThrow(TypeError);
      expect(() => Object.defineProperty(s, sym, { enumerable: false })).toThrow(TypeError);
      expect(() => Object.defineProperty(s, sym, { configurable: true })).toThrow(TypeError);
      // Nothing landed: read + descriptor keep the frozen original.
      expect(s[sym]).toBe('one56');
      expect(Object.getOwnPropertyDescriptor(s, sym))
        .toMatchObject({ value: 'one56', writable: false, enumerable: true, configurable: false });
      expect(() => Object.keys(s)).not.toThrow();
      // No-change generic redefine succeeds and moves nothing.
      expect(() => Object.defineProperty(s, sym, { writable: false })).not.toThrow();
      expect(s[sym]).toBe('one56');
      expect(Object.getOwnPropertyDescriptor(s, sym))
        .toMatchObject({ value: 'one56', writable: false, enumerable: true, configurable: false });
      // Assignment still refuses without landing (frozen backing intact).
      expect(() => { s[sym] = 'two56'; }).toThrow(TypeError);
      expect(s[sym]).toBe('one56');
    });
  });

  it('round-56 #95/#98 STUB symbol wf-cf ACCESSOR shape-change redefines: get/set accessor redefines (and same-value data redefines carrying shape-change flags) over a writable:false cf:false symbol shadow REFUSE cleanly before the side map moves — read/descriptor/enumeration stay consistent; a same-value no-change data redefine still succeeds', async () => {
    await withStub((s) => {
      const sym = Symbol('r56symwfacc');
      let setterCalls = 0;
      Object.defineProperty(s, sym, { value: 'one56', writable: false, configurable: false, enumerable: true });
      expect(() => Object.defineProperty(s, sym, { get: () => 'ACC56' })).toThrow(TypeError);
      expect(() => Object.defineProperty(s, sym, { set() { setterCalls += 1; } })).toThrow(TypeError);
      expect(() => Object.defineProperty(s, sym, { value: 'one56', writable: true })).toThrow(TypeError);
      expect(() => Object.defineProperty(s, sym, { value: 'one56', enumerable: false })).toThrow(TypeError);
      expect(setterCalls).toBe(0);
      expect(s[sym]).toBe('one56'); // side entry unmoved (must not read undefined/throw)
      expect(Object.getOwnPropertyDescriptor(s, sym))
        .toMatchObject({ value: 'one56', writable: false, enumerable: true, configurable: false });
      expect(() => Object.keys(s)).not.toThrow();
      // Same-value, same-shape redefine succeeds (the r55 leg's twin).
      expect(() => Object.defineProperty(s, sym, { value: 'one56', writable: false, configurable: false, enumerable: true })).not.toThrow();
      expect(s[sym]).toBe('one56');
    });
  });

  it('round-56 #98 STUB receiver-child defineProperty guard: a write through a NON-EXTENSIBLE child inheriting from the stub reports false via Reflect.set (the receiver-side own-property define is guarded — a throwing define must not escape the set trap), for writable:false data shadows (string + symbol) and accessor shadows alike; storage + child stay untouched', async () => {
    await withStub((s) => {
      Object.defineProperty(s, 'r56wfchild', { value: 'one56', writable: false, configurable: false });
      const frozenStringChild = Object.preventExtensions(Object.create(s) as Record<string, unknown>);
      expect(Reflect.set(frozenStringChild, 'r56wfchild', 'two56', frozenStringChild)).toBe(false);
      expect(Object.getOwnPropertyDescriptor(frozenStringChild, 'r56wfchild')).toBeUndefined();
      expect(s.r56wfchild).toBe('one56');
      expect(s.getItem('r56wfchild')).toBe('one56');
      const sym = Symbol('r56symwfchild');
      Object.defineProperty(s, sym, { value: 'symone56', writable: false, configurable: false, enumerable: true });
      const frozenSymChild = Object.preventExtensions(Object.create(s) as Record<symbol, unknown>);
      expect(Reflect.set(frozenSymChild, sym, 'symtwo56', frozenSymChild)).toBe(false);
      expect(Object.getOwnPropertyDescriptor(frozenSymChild, sym)).toBeUndefined();
      expect(s[sym]).toBe('symone56');
      // Accessor-shadow twin: same guard (false, not a thrown define error).
      Object.defineProperty(s, 'r56accchild', { configurable: false, enumerable: true, get() { return 'GET56'; } });
      const frozenAccChild = Object.preventExtensions(Object.create(s) as Record<string, unknown>);
      expect(Reflect.set(frozenAccChild, 'r56accchild', 'childval56', frozenAccChild)).toBe(false);
      expect(Object.getOwnPropertyDescriptor(frozenAccChild, 'r56accchild')).toBeUndefined();
      expect(s.getItem('r56accchild')).toBeNull();
      expect(s.r56accchild).toBeUndefined();
    });
  });
});
