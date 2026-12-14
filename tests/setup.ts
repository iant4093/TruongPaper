// tests/setup.ts
// (jsdom suites need no storage shim: probed under vitest's jsdom environment on
// Node 26, globalThis.localStorage/sessionStorage are ALREADY jsdom's
// window-backed Storage objects — vitest's populateGlobal defines them
// (accessor descriptors delegating to window) — and both work. The old
// `if (!g[key])` re-exposure loop here never fired for either key: in
// jsdom suites both are truthy jsdom Storage objects before setup runs,
// and in node suites `g.jsdom` does not exist at all. Node's own
// sessionStorage global is unflagged only on Node 25+; on the supported
// Node 22 it exists only behind --experimental-webstorage, which the test
// command does not set — so no suite may rely on a standalone Node
// sessionStorage global (the old sessionStorage arm was dead for this
// reason on Node 22, and merely redundant under jsdom).
// tests/setup.test.tsx pins the actual globals so a future
// vitest/Node change that breaks this fails loudly instead of silently
// stranding suites on undefined storage.)
//
// Round-40 #44: guarded sessionStorage stub for NODE-env suites only.
// Verified current behavior first: this file runs in EVERY suite —
// jsdom suites get vitest-populated window-backed storages (window
// present at setup time; pinned by tests/setup.test.tsx, untouched
// here), while node-env suites (mockTauri/photoLinks/propertyInspector/
// updates/wallpaperStage/webWallpaperPlayback + the node pin suite)
// have NO window: on the supported Node 22 `sessionStorage` is absent
// (undefined), on Node 25+ a native in-memory Storage exists instead.
// No src code reads sessionStorage, so the stub changes no production
// path — it only guarantees the global is a functional Storage-shaped
// object in node suites (`'sessionStorage' in globalThis` is checked
// WITHOUT invoking any getter, so Node 26's warning-emitting
// localStorage accessor is never touched here). localStorage is
// deliberately NOT stubbed: src guards it (`typeof localStorage !==
// 'undefined'`), and inventing one in node suites could flip guarded
// module-load paths that today correctly take the no-storage branch.
// tests/setupNode.test.ts (node env, no pragma) pins the per-env
// typeof behavior so a future Node/vitest change fails loudly.
const g = globalThis as unknown as Record<string, unknown>;
if (typeof (g as { window?: unknown }).window === 'undefined' && !('sessionStorage' in g)) {
  const data = new Map<string, string>();
  // Round-41 #61: Storage key/value COERCION parity — every method
  // String()-coerces its key (and setItem its value), like the real
  // Web Storage: a numeric key written via setItem(123, …) must read
  // back via getItem('123') AND getItem(123), and removeItem(123)
  // must remove it. `key(index)` truncates/coerces its index the
  // WebIDL way (Number → truncate toward zero, NaN → 0; negative/
  // out-of-range → null), never indexing the array with the raw value.
  // Round-42 #98: WebIDL parity for the stub provider — a missing
  // required argument and a Symbol DOMString conversion throw TypeError
  // (like the native Storage), and key()'s index goes through the real
  // ToUint32 conversion below instead of a trunc-and-clamp.
  const requiredArgs = (method: string, needed: number, actual: number): void => {
    if (actual < needed) {
      throw new TypeError(`Failed to execute '${method}' on 'Storage': ${needed} argument${needed === 1 ? '' : 's'} required`);
    }
  };
  const toDomString = (value: unknown): string => {
    if (typeof value === 'symbol') throw new TypeError('Cannot convert a Symbol value to a string');
    return String(value);
  };
  // Round-43 #98: named-property fidelity + brand-checked methods, like
  // the native Storage (a legacy platform object): items are exposed as
  // named properties (`sessionStorage.foo`, `'foo' in sessionStorage`,
  // Object.keys, `delete sessionStorage.foo`), and the methods are
  // regular functions that require the STUB as receiver — a destructured
  // method (`const { getItem } = sessionStorage; getItem(…)`) throws the
  // native Illegal-invocation TypeError instead of silently working off
  // the closure. The Proxy wraps a plain target holding the methods;
  // named reads/writes/deletes route to the same Map the methods use.
  function brandCheck(this: unknown, method: string): void {
    // `this` is the proxy when called as `sessionStorage.method(…)` (the
    // get trap below returns the plain function, so the receiver at the
    // call site is whatever object the method was invoked ON).
    if (this !== sessionStorageStub) {
      throw new TypeError(`Failed to execute '${method}' on 'Storage': Illegal invocation`);
    }
  }
  // Round-45 #98: Storage-like prototype/ctor parity — the stub's
  // prototype is a `Storage.prototype`-shaped object whose `constructor`
  // is a Storage-named constructor function (also exposed as the
  // `Storage` global when absent, like Node 25+/browsers), instead of a
  // plain object literal (Object.prototype proto, `constructor ===
  // Object`, no instanceof). The constructor itself is illegal to call,
  // like the native one. Methods live on the prototype (native shape:
  // not own properties of the instance).
  function StorageStub(this: unknown): void {
    throw new TypeError('Illegal constructor');
  }
  Object.defineProperty(StorageStub, 'name', { value: 'Storage', configurable: true });
  const sessionStorageProto = {
    getItem: function (...args: [key?: unknown]) {
      brandCheck.call(this, 'getItem');
      requiredArgs('getItem', 1, args.length);
      const k = toDomString(args[0]);
      return data.has(k) ? (data.get(k) as string) : null;
    },
    setItem: function (...args: [key?: unknown, value?: unknown]) {
      brandCheck.call(this, 'setItem');
      requiredArgs('setItem', 2, args.length);
      data.set(toDomString(args[0]), toDomString(args[1]));
    },
    removeItem: function (...args: [key?: unknown]) {
      brandCheck.call(this, 'removeItem');
      requiredArgs('removeItem', 1, args.length);
      data.delete(toDomString(args[0]));
    },
    clear: function () { brandCheck.call(this, 'clear'); data.clear(); },
    key: function (...args: [index?: unknown]) {
      brandCheck.call(this, 'key');
      // WebIDL unsigned-long (ToUint32) conversion: Number → truncate
      // toward zero → modulo 2^32 (so -1 wraps to 4294967295 → out of
      // range → null, 2^32 wraps to 0 → first key); NaN/±Infinity → 0.
      // BigInt/Symbol throw TypeError in the number conversion, exactly
      // like the native Storage.
      requiredArgs('key', 1, args.length);
      const index = args[0];
      if (typeof index === 'bigint') throw new TypeError('Cannot convert a BigInt value to a number');
      if (typeof index === 'symbol') throw new TypeError('Cannot convert a Symbol value to a number');
      const num = Number(index);
      const i = Number.isFinite(num)
        ? ((Math.trunc(num) % 4294967296) + 4294967296) % 4294967296
        : 0;
      return [...data.keys()][i] ?? null;
    },
    // Round-46 #98: the length getter is brand-checked exactly like
    // the methods — invoked with any receiver other than the stub
    // (e.g. the destructured prototype getter called with a foreign
    // `this`) it throws the native Illegal-invocation TypeError
    // instead of leaking the stub's item count.
    get length() { brandCheck.call(this, 'length'); return data.size; },
  };
  Object.defineProperty(sessionStorageProto, 'constructor', {
    value: StorageStub, writable: true, configurable: true,
  });
  StorageStub.prototype = sessionStorageProto;
  const sessionStorageTarget: object = Object.create(sessionStorageProto);
  // Round-44 #98: reserved-name parity — interface members WIN over
  // items for named reads. `length`, the Storage methods, and every
  // Object.prototype name (`toString`, `constructor`, `__proto__`, …)
  // read through to the interface even when an item of the same name
  // exists in the Map (reachable only via getItem); named get/has/
  // ownKeys/descriptor therefore EXCLUDE reserved items, exactly like
  // the native legacy platform object. Writes go the other way: the
  // native named setter coerces and stores an item under ANY string
  // name — reserved names included — without disturbing the interface
  // member of the same name (and never the prototype for `__proto__`).
  const RESERVED_NAMES = new Set<string>([
    'length', 'getItem', 'setItem', 'removeItem', 'clear', 'key',
    ...Object.getOwnPropertyNames(Object.prototype),
  ]);
  const sessionStorageStub: object = new Proxy(sessionStorageTarget, {
    // Round-45 #98: preventExtensions/seal/freeze parity — the native
    // Storage (and jsdom's) refuses: Object.preventExtensions (and seal/
    // freeze, which route through it) throws TypeError and the storage
    // stays fully functional. Throwing here matches the native
    // "Cannot prevent extensions" TypeError exactly in shape.
    preventExtensions() {
      throw new TypeError('Cannot prevent extensions');
    },
    get(target, prop, receiver) {
      if (typeof prop === 'string' && !RESERVED_NAMES.has(prop) && data.has(prop)) return data.get(prop);
      return Reflect.get(target, prop, receiver);
    },
    has(target, prop) {
      if (typeof prop === 'string' && !RESERVED_NAMES.has(prop) && data.has(prop)) return true;
      return Reflect.has(target, prop);
    },
    set(_target, prop, value) {
      if (typeof prop === 'string') {
        // Named setter (native parity): coerce + store under ANY string
        // prop, reserved names included; the interface member (length,
        // a method, an Object.prototype member) keeps winning reads.
        data.set(prop, toDomString(value));
        return true;
      }
      // Symbol-named writes are silently ignored natively (no item).
      return true;
    },
    deleteProperty(target, prop) {
      if (typeof prop === 'string' && data.has(prop)) {
        data.delete(prop);
        return true;
      }
      // Deleting an itemless reserved name is a no-op success natively:
      // the interface member itself is not deletable through the proxy.
      if (typeof prop === 'string' && RESERVED_NAMES.has(prop)) return true;
      return Reflect.deleteProperty(target, prop);
    },
    defineProperty(_target, prop, descriptor) {
      // Native parity: defineProperty routes to ITEM creation for
      // string names (value descriptors store the String()-coerced
      // value under that name — reserved names included, where the
      // item then stays Map-only). Accessor/empty descriptors create
      // no item (Node-native behavior); symbol names are ignored.
      if (typeof prop !== 'string') return true;
      if (!descriptor || !('value' in descriptor)) return true;
      data.set(prop, toDomString(descriptor.value));
      return true;
    },
    ownKeys() {
      // Native Storage own keys are exactly the NON-reserved item keys
      // (methods and `length` live on the prototype/interface, and a
      // reserved-named item is not an own named property either).
      return [...data.keys()].filter((k) => !RESERVED_NAMES.has(k));
    },
    getOwnPropertyDescriptor(target, prop) {
      if (typeof prop === 'string' && RESERVED_NAMES.has(prop)) return undefined;
      if (typeof prop === 'string' && data.has(prop)) {
        return { value: data.get(prop), writable: true, enumerable: true, configurable: true };
      }
      return Reflect.getOwnPropertyDescriptor(target, prop);
    },
  });
  Object.defineProperty(g, 'sessionStorage', {
    configurable: true,
    enumerable: true,
    writable: true,
    value: sessionStorageStub,
  });
  // Round-45 #98: expose the Storage-shaped constructor alongside the
  // stub (absent on Node 22 without --experimental-webstorage; present
  // natively on Node 25+/browsers, where this branch never runs).
  if (!('Storage' in g)) {
    Object.defineProperty(g, 'Storage', {
      configurable: true,
      enumerable: true,
      writable: true,
      value: StorageStub,
    });
  }
}
