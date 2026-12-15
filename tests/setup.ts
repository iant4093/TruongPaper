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
  // Round-48 #98: own-property ORDER on the prototype matches the
  // native Storage.prototype enumeration (length, clear, getItem, key,
  // removeItem, setItem, constructor — the constructor define below
  // appends last), pinned by tests/setupNode.test.ts. The literal
  // order here IS the own-key order, so keep it native-shaped.
  const sessionStorageProto = {
    // Round-46 #98: the length getter is brand-checked exactly like
    // the methods — invoked with any receiver other than the stub
    // (e.g. the destructured prototype getter called with a foreign
    // `this`) it throws the native Illegal-invocation TypeError
    // instead of leaking the stub's item count.
    get length() { brandCheck.call(this, 'length'); return data.size; },
    clear: function () { brandCheck.call(this, 'clear'); data.clear(); },
    getItem: function (...args: [key?: unknown]) {
      brandCheck.call(this, 'getItem');
      requiredArgs('getItem', 1, args.length);
      const k = toDomString(args[0]);
      return data.has(k) ? (data.get(k) as string) : null;
    },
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
    removeItem: function (...args: [key?: unknown]) {
      brandCheck.call(this, 'removeItem');
      requiredArgs('removeItem', 1, args.length);
      data.delete(toDomString(args[0]));
    },
    setItem: function (...args: [key?: unknown, value?: unknown]) {
      brandCheck.call(this, 'setItem');
      requiredArgs('setItem', 2, args.length);
      data.set(toDomString(args[0]), toDomString(args[1]));
    },
  };
  Object.defineProperty(sessionStorageProto, 'constructor', {
    value: StorageStub, writable: true, configurable: true,
  });
  // Round-47 #98: the length ACCESSOR on the native Storage prototype is
  // non-configurable (`{get, set: undefined, enumerable: true,
  // configurable: false}` on both Node-native and jsdom Storage) — an
  // object-literal getter would report configurable: true. Redefining the
  // flag here (same getter/enumerable) matches the native descriptor.
  Object.defineProperty(sessionStorageProto, 'length', { configurable: false });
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
  // Round-51 #98: "reserved" is NOT the static snapshot below — it is
  // ANY member found on the object's CURRENT prototype chain
  // (findInterfaceOwner's descriptor walk). A replacement prototype
  // carrying a NON-reserved custom member ('custom51') reserves that
  // name too (chain wins reads, keys/descriptor exclude the item,
  // existence probes see it without invoking an accessor), exactly
  // like the native legacy platform object resolving named reads
  // through whatever chain the object currently has.
  // Round-49 #98: reserved reads are gated on the ACTUAL prototype
  // chain of the target, not the static RESERVED_NAMES set: the
  // native legacy platform object resolves named reads through
  // whatever prototype the object currently has, so
  // `Object.setPrototypeOf(s, null)` un-reserves every name (a
  // 'length' ITEM then reads back as a normal named property), and
  // a replacement prototype's own members win instead. Walking the
  // chain above the target (never the target's own shadow props)
  // reproduces both shapes; the static set remains the fast path
  // for the unmodified chain.
  // Round-50 #98: existence (isReservedOnChain) walks DESCRIPTORS ONLY —
  // it must never invoke a getter (the brand-checked `length` getter, or
  // a replacement prototype's counting/throwing getter, would fire on
  // `in`/descriptor/ownKeys probes that natively only test presence).
  // The reserved READ resolves the found descriptor's owner with
  // Reflect.get(owner, prop, receiver): the accessor runs with the
  // CALL-SITE receiver as `this` (a child inheriting from the stub
  // therefore hits the native Illegal-invocation brand failure on
  // `length`, instead of silently reading the stub's count).
  const findInterfaceOwner = (target: object, prop: string): object | null => {
    let proto: object | null = Object.getPrototypeOf(target);
    while (proto) {
      if (Object.getOwnPropertyDescriptor(proto, prop)) return proto;
      proto = Object.getPrototypeOf(proto);
    }
    return null;
  };
  const interfaceMemberOnChain = (target: object, prop: string, receiver: unknown): { found: boolean; value: unknown } => {
    const owner = findInterfaceOwner(target, prop);
    if (!owner) return { found: false, value: undefined };
    return { found: true, value: Reflect.get(owner, prop, receiver) };
  };
  // Round-51 #98: consult the FULL chain descriptors — any member
  // present anywhere above the target reserves the name, whether or
  // not it appears in any static snapshot of interface names.
  const isReservedOnChain = (target: object, prop: string): boolean =>
    findInterfaceOwner(target, prop) !== null;
  // Round-47 #98: symbol-named props live on a SIDE MAP, like the native
  // Storage's ordinary symbol backings: `s[sym] = v` reads back raw
  // (uncoerced — a number/object value round-trips as itself, NOT
  // String()-coerced like string items), `sym in s` and its descriptor
  // report it, yet it counts in neither `length` nor the string own-key
  // views, and `clear()` does not drop it. The string-item Map must never
  // see a symbol key (String(symbol) would invent a 'Symbol(…)' item).
  const symbolData = new Map<symbol, unknown>();
  // Round-47 #98: non-configurable string defines need a SHADOW backing
  // property on the proxy target (Proxy defineProperty invariant: a trap
  // returning true for an explicit `configurable: false` descriptor whose
  // property is absent/configurable on the target throws TypeError, while
  // the native Storage define succeeds as a plain item write). The shadow
  // (descriptor-shaped writable/enumerable, round-52 #98,
  // configurable: false) satisfies the
  // invariant; its descriptor therefore reports configurable: false for
  // nc-defined items where the native reports true — an unavoidable proxy
  // divergence, pinned as-is by the round-47 leg (which asserts define/
  // redefine/readback, never the configurable flag or post-removal views).
  const shadowProps = new Map<string, string>();
  // Round-52 #98: shadow METADATA respecting the incoming descriptor —
  // a cf:false define's enumerable/writable flags shape the backing
  // property itself, so the define (and same-shape redefines) satisfy
  // the Proxy invariant instead of throwing where the native define
  // succeeds (native reports all-true flags; the stub necessarily
  // reports its shadow's flags — success/readback parity, flag
  // divergence only where the invariant forces it).
  const shadowMeta = new Map<string, { writable: boolean; enumerable: boolean }>();
  // Round-52 #98: cf:false GENERIC/ACCESSOR string defines create NO
  // item natively (a no-op success) — but the trap still needs a
  // non-configurable backing on the target or the invariant throws.
  // These invariant-only shadows carry no item: reads stay undefined,
  // getItem stays null, length/keys-from-data stay unaffected (the
  // phantom own-ness through has/descriptor/ownKeys is the documented
  // proxy divergence, like the round-47 item shadows).
  const invariantShadows = new Set<string>();
  // Round-52 #98: symbol cf:false defines need the same backing
  // treatment (previously the trap returned true with no target prop
  // and the invariant threw AFTER the side-map store landed).
  const symbolShadows = new Map<symbol, { writable: boolean; enumerable: boolean }>();
  // Round-52 #98: cf:false ACCESSOR defines need an accessor-shaped
  // backing (the descriptor's own get/set) — a data backing is
  // invariant-incompatible with an accessor descriptor and the trap's
  // true return throws. The backing's getter is never invoked through
  // the proxy (the get trap intercepts invariant-shadow reads).
  const accessorShadows = new Map<string, { get: (() => unknown) | undefined; set: ((v: unknown) => void) | undefined; enumerable: boolean }>();
  const symbolAccessorShadows = new Map<symbol, { get: (() => unknown) | undefined; set: ((v: unknown) => void) | undefined; enumerable: boolean }>();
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
      // Round-55 #98: a SET-ONLY symbol accessor shadow's named read must
      // stay undefined even after a value landed on the side map — the
      // [[Get]] invariant requires undefined for a getter-less accessor
      // backing (reporting the landed value THROWS on read, the symbol
      // twin of the string set-only fix below).
      if (typeof prop === 'symbol' && symbolAccessorShadows.has(prop)
        && symbolAccessorShadows.get(prop)!.get === undefined) return undefined;
      if (typeof prop === 'symbol' && symbolData.has(prop)) return symbolData.get(prop);
      // Round-56 #98: a writable:true cf symbol shadow whose side entry
      // was dropped by deleteProperty reads undefined (the stale target
      // backing must not resurface as the read); writable:false shadows
      // keep their side entry (delete leg below), so they never land here.
      if (typeof prop === 'symbol' && symbolShadows.has(prop) && !symbolData.has(prop)) return undefined;
      // Round-48 #98: reserved names read the INTERFACE member even
      // when a non-configurable shadow backing exists on the target
      // (a cf:false define of 'length'/'getItem' must not shadow the
      // getter/method with the stored item string — interface wins,
      // exactly like the native legacy platform object). Resolving
      // through the prototype with the proxy as receiver keeps the
      // brand-checked length getter/methods working.
      if (typeof prop === 'string') {
        // Round-49 #98: gated on the ACTUAL chain — an unmodified
        // chain resolves the interface member; after
        // `setPrototypeOf(s, null)` (or a replacement prototype)
        // the name is un-reserved and falls through to the item /
        // chain read below, exactly like the native object.
        // Round-51 #98: no static name gate — a non-snapshot chain
        // member (custom replacement-proto name) wins the read too.
        const member = interfaceMemberOnChain(target, prop, receiver);
        if (member.found) return member.value;
      }
      // Round-53 #98: a writable:false shadow's named READ is frozen at the
      // target shadow's value (the Proxy [[Get]] invariant forbids reporting
      // the fresher Map value: setItem/assignment land in the Map — getItem
      // reads them — but the target prop is non-writable, so only its actual
      // value may be reported, exactly the round-47 shadow trade).
      // Round-55 #98: this frozen check must run BEFORE the
      // item-gone suppression below — after removeItem/clear drops the
      // Map entry, reporting undefined for a non-writable backing THROWS
      // the [[Get]] invariant (the read must return the backing's actual
      // value). The frozen read therefore survives item removal (forced
      // divergence from the native undefined read, same trade as above).
      if (typeof prop === 'string' && shadowProps.has(prop) && shadowMeta.get(prop)?.writable === false) {
        const targetDesc = Object.getOwnPropertyDescriptor(target, prop);
        return targetDesc && 'value' in targetDesc ? targetDesc.value : shadowProps.get(prop);
      }
      // nc-shadow backing values are suppressed once the item itself is
      // gone (removeItem/clear): the stale target value must not resurface
      // as a named read after the item left the Map. (Writable shadows
      // only — writable:false shadows are frozen above.)
      if (typeof prop === 'string' && shadowProps.has(prop) && !data.has(prop)) return undefined;
      // Round-52 #98: invariant-only shadows (cf:false generic/accessor
      // defines) hold no item — reads stay undefined like the native
      // no-op define, never the backing's placeholder value.
      if (typeof prop === 'string' && invariantShadows.has(prop) && !shadowProps.has(prop) && !data.has(prop)) return undefined;
      // Round-54 #98: a SET-ONLY accessor shadow's named read must stay
      // undefined even after an item landed — the [[Get]] invariant
      // requires undefined for a getter-less accessor backing (reporting
      // the Map value THROWS). getItem still shows the landed item.
      if (typeof prop === 'string' && accessorShadows.has(prop) && accessorShadows.get(prop)!.get === undefined) return undefined;
      // Round-54 #98: a writable:false GENERIC invariant shadow's named
      // read stays frozen at the target backing value (undefined) even
      // after an item landed via setItem/assignment — reporting the Map
      // value would trip the Proxy [[Get]] invariant and THROW on read.
      if (typeof prop === 'string' && invariantShadows.has(prop) && shadowMeta.get(prop)?.writable === false) {
        const targetDesc = Object.getOwnPropertyDescriptor(target, prop);
        return targetDesc && 'value' in targetDesc ? targetDesc.value : undefined;
      }
      if (typeof prop === 'string' && !isReservedOnChain(target, prop) && data.has(prop)) return data.get(prop);
      return Reflect.get(target, prop, receiver);
    },
    has(target, prop) {
      if (typeof prop === 'symbol' && symbolData.has(prop)) return true;
      // Round-52 #98: shadowed symbols/strings exist non-configurably
      // on the target — the has invariant forbids reporting absent.
      if (typeof prop === 'symbol' && symbolShadows.has(prop)) return true;
      if (typeof prop === 'string' && invariantShadows.has(prop)) return true;
      // nc-shadow props exist non-configurably on the target: the has
      // invariant forbids reporting them absent while the shadow stands
      // (only observable after the item was removed — see the round-47
      // leg's documented divergence).
      if (typeof prop === 'string' && shadowProps.has(prop)) return true;
      if (typeof prop === 'string' && !isReservedOnChain(target, prop) && data.has(prop)) return true;
      return Reflect.has(target, prop);
    },
    set(_target, prop, value, receiver) {
      // Round-50 #98: receiver-aware inherited writes — a write whose
      // receiver is NOT the stub itself (an object inheriting from it,
      // or an explicit Reflect.set with a foreign receiver) is an
      // ordinary inherited write, not a named-item write: delegate to
      // the target with that receiver so the property lands as an OWN
      // property on the receiver (and a getter-only reserved name like
      // `length` simply refuses), exactly like the native Storage.
      // Only writes ON the stub itself route to the item Map below.
      if (receiver !== sessionStorageStub) {
        // Round-54 #98: SHADOWED props must not intercept an inherited
        // write. Reflect.set onto the target would invoke an accessor
        // shadow's backing setter (storing into the stub's item Map —
        // the storage itself gains an item from a CHILD's write) or
        // refuse outright on a writable:false data shadow. Native
        // parity: the write lands as an OWN data property on the
        // receiver and the storage stays untouched.
        const isAccessorShadow = typeof prop === 'string'
          ? accessorShadows.has(prop)
          : symbolAccessorShadows.has(prop);
        const dataShadowWritable = typeof prop === 'string'
          ? (shadowProps.has(prop) || invariantShadows.has(prop) ? shadowMeta.get(prop)?.writable !== false : undefined)
          : (symbolShadows.has(prop) ? symbolShadows.get(prop)?.writable !== false : undefined);
        if (receiver !== null && (typeof receiver === 'object' || typeof receiver === 'function')
          && (isAccessorShadow || dataShadowWritable === false)) {
          // Round-56 #98: guard the receiver-side define — a
          // non-extensible/frozen receiver makes defineProperty THROW,
          // which must surface as an honest trap failure (false), not
          // escape the set trap as a define error.
          try {
            Object.defineProperty(receiver as object, prop, {
              value, writable: true, enumerable: true, configurable: true,
            });
          } catch { return false; }
          // Accessor backing (setter installed): a truish report is
          // invariant-legal. Writable:false DATA backing: returning true
          // would trip the [[Set]] invariant (target value unchanged), so
          // report failure honestly — the receiver-side own property has
          // already landed (round-54 #98 forced shape: strict assignment
          // raises, the child's own value sticks, storage untouched).
          return isAccessorShadow;
        }
        return Reflect.set(_target, prop, value, receiver);
      }
      if (typeof prop === 'string') {
        // Named setter (native parity): coerce + store under ANY string
        // prop, reserved names included; the interface member (length,
        // a method, an Object.prototype member) keeps winning reads.
        data.set(prop, toDomString(value));
        // Round-53 #98: a writable:false shadow's target prop is
        // non-writable — returning true here makes the Proxy [[Set]]
        // invariant throw (assignment appears to fail with a proxy
        // TypeError even though the item landed for getItem). Report
        // failure honestly instead: strict-mode assignment raises the
        // ordinary read-only TypeError AFTER the item landed in the Map
        // (getItem reads it; the named read stays frozen at the shadow
        // value per the get trap above — the round-53 forced divergence).
        // Round-54 #98: a writable:false GENERIC invariant shadow gets
        // the same honest-failure report (the item still landed above;
        // returning true would trip the [[Set]] invariant instead of
        // surfacing the ordinary read-only TypeError).
        if ((shadowProps.has(prop) || invariantShadows.has(prop)) && shadowMeta.get(prop)?.writable === false) return false;
        return true;
      }
      // Round-54 #98: a writable:false SYMBOL shadow refuses the write
      // WITHOUT landing — unlike the string twin there is no getItem
      // escape hatch, and updating the side map would desync the read/
      // descriptor from the non-writable target backing (every later
      // descriptor read would trip the invariant). Honest failure:
      // strict-mode assignment raises the ordinary read-only TypeError.
      if (symbolShadows.get(prop)?.writable === false) return false;
      // Round-47 #98: symbol-named writes store the RAW value on the side
      // map (native ordinary-backing parity): readback/has/descriptor see
      // it, string-item views (length/keys/getItem) never do.
      symbolData.set(prop, value);
      return true;
    },
    deleteProperty(target, prop) {
      // Round-52 #98: a cf:false-shadowed symbol cannot be deleted
      // through the proxy (invariant) — drop the side-map entry and
      // report failure honestly, like the string shadow below.
      // Round-56 #98: a writable:false symbol shadow instead KEEPS its
      // side entry (the frozen-backing twin of the string leg): dropping
      // it desynced the descriptor report (undefined) from the
      // non-writable target backing ('one56'), and every later
      // descriptor read threw the Proxy invariant. Writable shadows
      // drop the entry (reads suppress to undefined in the get trap).
      if (typeof prop === 'symbol' && symbolShadows.has(prop)) {
        if (symbolShadows.get(prop)?.writable !== false) symbolData.delete(prop);
        return false;
      }
      // Round-53 #98: a cf:false symbol-ACCESSOR shadow likewise cannot be
      // deleted through the proxy (returning true trips the deleteProperty
      // invariant and THROWS). Native delete of the accessor-defined symbol
      // returns true yet leaves the data-shaped descriptor standing (a
      // legacy-object no-op) — so keep the side entry (read stays
      // undefined, descriptor persists) and report failure honestly.
      if (typeof prop === 'symbol' && symbolAccessorShadows.has(prop)) {
        return false;
      }
      if (typeof prop === 'symbol' && symbolData.has(prop)) {
        symbolData.delete(prop);
        return true;
      }
      if (typeof prop === 'string' && invariantShadows.has(prop) && !shadowProps.has(prop)) {
        data.delete(prop);
        return false;
      }
      if (typeof prop === 'string' && shadowProps.has(prop)) {
        // The item leaves the Map, but the non-configurable shadow on the
        // target cannot be deleted through the proxy (invariant) — report
        // failure honestly instead of throwing the proxy invariant.
        data.delete(prop);
        return false;
      }
      if (typeof prop === 'string' && data.has(prop)) {
        data.delete(prop);
        return true;
      }
      // Deleting an itemless reserved name is a no-op success natively:
      // the interface member itself is not deletable through the proxy.
      if (typeof prop === 'string' && isReservedOnChain(target, prop)) return true;
      return Reflect.deleteProperty(target, prop);
    },
    defineProperty(_target, prop, descriptor) {
      // Native parity: defineProperty routes to ITEM creation for
      // string names (value descriptors store the String()-coerced
      // value under that name — reserved names included, where the
      // item then stays Map-only). Accessor/empty descriptors create
      // no item (Node-native behavior). Symbol value descriptors store
      // the raw value on the side map (round-47 #98, set-trap parity).
      if (typeof prop === 'symbol') {
        // Round-55 #98: a data REDEFINE carrying a different value over a
        // writable:false cf:false SYMBOL shadow is REFUSED with an
        // ordinary TypeError BEFORE the side map moves (the symbol twin
        // of the string guard below): landing first desynced the side
        // entry from the non-writable backing, and every later read /
        // descriptor then threw the Proxy invariant.
        // Round-56 #95/#98: the shape-change twins — GENERIC and
        // ACCESSOR redefines (and same-value data redefines carrying
        // shape-change flags) over the wf-cf symbol shadow likewise
        // REFUSE before the side map moves: the trap's generic/accessor
        // arm stored `undefined` on the side map, desyncing it from the
        // frozen backing so every later read/descriptor threw. A
        // no-change generic {writable:false} redefine (same enumerable,
        // no configurable:true, no accessors) succeeds as a true no-op
        // with the side entry untouched.
        if (descriptor && symbolShadows.get(prop)?.writable === false) {
          const wfShadow = symbolShadows.get(prop)!;
          if ('value' in descriptor) {
            if (descriptor.value !== symbolData.get(prop)
              || (descriptor.writable !== undefined && descriptor.writable !== false)
              || (descriptor.enumerable !== undefined && descriptor.enumerable !== wfShadow.enumerable)
              || descriptor.configurable === true) {
              throw new TypeError('Cannot redefine property');
            }
          } else {
            const genericNoChange = !('get' in descriptor) && !('set' in descriptor)
              && (descriptor.writable === undefined || descriptor.writable === false)
              && (descriptor.enumerable === undefined || descriptor.enumerable === wfShadow.enumerable)
              && descriptor.configurable !== true;
            if (!genericNoChange) throw new TypeError('Cannot redefine property');
            return true; // no-change generic: side entry + backing untouched
          }
        }
        if (descriptor && 'value' in descriptor) symbolData.set(prop, descriptor.value);
        // Round-48 #98: a symbol ACCESSOR/generic descriptor defines
        // like the native legacy platform object: the accessor is
        // discarded and the prop lands as a plain data backing with
        // value undefined (descriptor reports writable/enumerable/
        // configurable from the define). Storing undefined on the
        // side map reproduces that read/descriptor shape.
        else if (descriptor) symbolData.set(prop, undefined);
        // Round-52 #98: an explicit cf:false symbol define needs a
        // non-configurable backing on the target or the Proxy
        // invariant throws after this trap returns true (the native
        // define succeeds for value/generic/accessor shapes alike).
        // The shadow respects the descriptor's enumerable flag.
        if (descriptor && descriptor.configurable === false) {
          try {
            if (!('value' in descriptor) && ('get' in descriptor || 'set' in descriptor)
              && !symbolShadows.has(prop) && !symbolAccessorShadows.has(prop)) {
              const enumerable = descriptor.enumerable ?? true;
              // Round-53 #98: the backing accessor carries a SETTER (the
              // caller's, or one storing to the side map): without it the
              // Proxy [[Set]] invariant throws on assignment to the
              // setter-less target accessor instead of landing the value.
              const accessorSet = descriptor.set ?? ((v: unknown) => { symbolData.set(prop, v); });
              Object.defineProperty(_target, prop, {
                get: descriptor.get, set: accessorSet, enumerable, configurable: false,
              });
              symbolAccessorShadows.set(prop, { get: descriptor.get, set: accessorSet, enumerable });
            } else if (symbolAccessorShadows.has(prop)) {
              // Accessor-shadowed already: the backing stands (a data
              // re-define cannot convert it — documented divergence).
            } else if (symbolShadows.has(prop)) {
              Reflect.defineProperty(_target, prop, { value: symbolData.get(prop) });
            } else {
              const enumerable = descriptor.enumerable ?? true;
              const writable = descriptor.writable ?? true;
              Object.defineProperty(_target, prop, {
                value: symbolData.get(prop), writable, enumerable, configurable: false,
              });
              symbolShadows.set(prop, { writable, enumerable });
            }
          } catch { /* shadow best-effort: the side-map entry stands */ }
        }
        return true;
      }
      if (!descriptor || !('value' in descriptor)) {
        // Round-52 #98: generic/accessor string defines are native
        // no-ops (no item) — EXCEPT an explicit cf:false still needs
        // the invariant backing or the trap's true return throws.
        if (descriptor && descriptor.configurable === false
          && !shadowProps.has(prop) && !invariantShadows.has(prop) && !accessorShadows.has(prop)) {
          try {
            const enumerable = descriptor.enumerable ?? true;
            if ('get' in descriptor || 'set' in descriptor) {
              // Round-53 #98: setter-backed accessor shadow (see the symbol
              // twin above) so assignments land instead of tripping the
              // setter-less [[Set]] invariant.
              const accessorSet = descriptor.set ?? ((v: unknown) => { try { data.set(prop, toDomString(v)); } catch { /* coercion refused */ } });
              Object.defineProperty(_target, prop, {
                get: descriptor.get, set: accessorSet, enumerable, configurable: false,
              });
              accessorShadows.set(prop, { get: descriptor.get, set: accessorSet, enumerable });
            } else {
              const writable = descriptor.writable ?? true;
              Object.defineProperty(_target, prop, {
                value: undefined, writable, enumerable, configurable: false,
              });
              shadowMeta.set(prop, { writable, enumerable });
            }
            invariantShadows.add(prop);
          } catch { /* shadow best-effort: the no-op define still succeeds */ }
        }
        return true;
      }
      const coerced = toDomString(descriptor.value);
      // Round-55 #98: a data REDEFINE carrying a different value over a
      // writable:false cf:false shadow is REFUSED with an ordinary
      // TypeError BEFORE anything lands. Previously the value landed in
      // the Map, the shadow sync copied it into `shadowProps`, and the
      // trap's true return then tripped the Proxy [[DefineOwnProperty]]
      // invariant — worse, the desynced shadow made EVERY later
      // descriptor read and enumeration throw. Refusing cleanly keeps
      // getItem/read/descriptor mutually consistent (the value, like the
      // native item write's coerced form, simply never lands).
      if (shadowProps.has(prop) && shadowMeta.get(prop)?.writable === false) {
        const targetDesc = Object.getOwnPropertyDescriptor(_target, prop);
        const targetValue = targetDesc && 'value' in targetDesc ? targetDesc.value : shadowProps.get(prop);
        if (coerced !== targetValue) {
          throw new TypeError(`Cannot redefine property: ${prop}`);
        }
      }
      data.set(prop, coerced);
      // Round-53 #98: generic-shadow PROMOTION bookkeeping — a data define
      // over a cf:false GENERIC (data-backed, writable) invariant shadow
      // promotes it to an item shadow (the cf:false branch below then syncs
      // the target value; reads/descriptors report the landed item).
      // Accessor-backed shadows stay accessor-shaped (a data report would
      // trip the descriptor invariant); writable:false generic shadows
      // stay frozen placeholders (their target value may not change).
      if (invariantShadows.has(prop) && !accessorShadows.has(prop) && !shadowProps.has(prop)) {
        const meta = shadowMeta.get(prop);
        if (!meta || meta.writable !== false) {
          invariantShadows.delete(prop);
          shadowProps.set(prop, coerced);
          if (!meta) shadowMeta.set(prop, { writable: descriptor.writable ?? true, enumerable: descriptor.enumerable ?? true });
        }
      }
      // Round-47 #98: an EXPLICIT configurable:false descriptor needs the
      // shadow backing on the target or the Proxy invariant throws after
      // this trap returns true (the native define succeeds as an item
      // write). Implicit (omitted-configurable) descriptors pass the
      // invariant without a shadow and stay Map-only as before.
      // Round-48 #98: reserved names keep the shadow ONLY as the
      // invariant backing — the get trap above resolves reserved
      // reads through the prototype, so the interface member wins
      // over the shadow's stored string exactly like the native.
      // Round-52 #98: the shadow RESPECTS the incoming descriptor's
      // writable/enumerable flags (omitted → true, the native reported
      // shape): a fresh cf:false define carrying enumerable:false or
      // writable:false previously created an all-true shadow and the
      // invariant then threw on the flag mismatch where the native
      // define succeeds. A plain (non-cf) value re-define of a
      // shadowed name likewise syncs the backing value so later
      // invariant checks compare against the live value.
      if (descriptor.configurable === false) {
        try {
          if (shadowProps.has(prop)) {
            // Round-55 #98: sync the shadow metadata only when the target
            // actually took the value — an unconditional set desynced the
            // shadow from a non-writable backing and poisoned every
            // later descriptor read with the invariant.
            if (Reflect.defineProperty(_target, prop, { value: coerced })) shadowProps.set(prop, coerced);
          } else if (invariantShadows.has(prop) && !accessorShadows.has(prop)) {
            // Promote an invariant-only GENERIC shadow (a cf:false generic
            // define landed first) to an item shadow. Round-53 #98:
            // accessor-backed shadows are EXCLUDED — Reflect.defineProperty
            // on their accessor target merely returns false (no throw), and
            // moving the metadata to shadowProps anyway made the descriptor
            // trap report a data descriptor over an accessor backing, which
            // the descriptor invariant then threw on for every later
            // enumeration. Accessor promotions keep the accessor backing
            // (the data already landed in the Map above).
            // Round-55 #98: promote the metadata only when the target
            // took the value (a writable:false generic backing refuses,
            // and promoting anyway desyncs the descriptor trap).
            if (Reflect.defineProperty(_target, prop, { value: coerced })) {
              invariantShadows.delete(prop);
              shadowProps.set(prop, coerced);
            }
          } else if (!accessorShadows.has(prop)) {
            const writable = descriptor.writable ?? true;
            const enumerable = descriptor.enumerable ?? true;
            Object.defineProperty(_target, prop, { value: coerced, writable, enumerable, configurable: false });
            shadowMeta.set(prop, { writable, enumerable });
            shadowProps.set(prop, coerced);
          }
        } catch { /* shadow best-effort: the item itself is already stored */ }
      } else if (shadowProps.has(prop)) {
        try {
          // Round-55 #98: result-gated shadow sync (see the cf twin above).
          if (Reflect.defineProperty(_target, prop, { value: coerced })) shadowProps.set(prop, coerced);
        } catch { /* shadow best-effort: the item itself is already stored */ }
      }
      return true;
    },
    ownKeys(target) {
      // Native Storage own keys are exactly the NON-reserved item keys
      // (methods and `length` live on the prototype/interface, and a
      // reserved-named item is not an own named property either).
      // nc-shadow keys are always included (the ownKeys invariant requires
      // every non-configurable target key in the result).
      // Round-49 #98: reservation keys off the ACTUAL chain — after
      // `setPrototypeOf(s, null)` a 'length' item IS an own key natively.
      const keys: Array<string | symbol> = [...data.keys()].filter((k) => !isReservedOnChain(target, k));
      for (const k of shadowProps.keys()) if (!keys.includes(k)) keys.push(k);
      // Round-52 #98: invariant-only shadow keys are non-configurable
      // target keys — the ownKeys invariant requires them too.
      for (const k of invariantShadows) if (!keys.includes(k)) keys.push(k);
      // Round-53 #98: SYMBOL shadow keys are non-configurable target keys
      // too — omitting them made EVERY enumeration (Object.keys,
      // getOwnPropertySymbols, Reflect.ownKeys) throw the ownKeys
      // invariant after any cf:false symbol define. Including them keeps
      // enumeration working; Object.keys still excludes symbols by type
      // (getOwnPropertySymbols listing them is the forced divergence —
      // native Storage never enumerates symbols at all).
      for (const k of symbolShadows.keys()) if (!keys.includes(k)) keys.push(k);
      for (const k of symbolAccessorShadows.keys()) if (!keys.includes(k)) keys.push(k);
      return keys;
    },
    getOwnPropertyDescriptor(target, prop) {
      // Round-52 #98: accessor shadows report accessor descriptors
      // (the invariant forbids a data report for an accessor backing).
      if (typeof prop === 'symbol' && symbolAccessorShadows.has(prop)) {
        const meta = symbolAccessorShadows.get(prop)!;
        return { get: meta.get, set: meta.set, enumerable: meta.enumerable, configurable: false };
      }
      if (typeof prop === 'string' && accessorShadows.has(prop) && !shadowProps.has(prop)) {
        const meta = accessorShadows.get(prop)!;
        return { get: meta.get, set: meta.set, enumerable: meta.enumerable, configurable: false };
      }
      // Round-52 #98: a cf:false-shadowed symbol reports the
      // target-consistent configurable:false + its shadow enumerable.
      if (typeof prop === 'symbol' && symbolShadows.has(prop)) {
        const meta = symbolShadows.get(prop);
        return { value: symbolData.get(prop), writable: meta?.writable ?? true, enumerable: meta?.enumerable ?? true, configurable: false };
      }
      if (typeof prop === 'symbol' && symbolData.has(prop)) {
        return { value: symbolData.get(prop), writable: true, enumerable: true, configurable: true };
      }
      // nc-shadow descriptors report the target-consistent
      // configurable:false (the invariant forbids reporting configurable
      // for a non-configurable target property) — see shadowProps above.
      // Round-52 #98: writable/enumerable come from the shadow metadata
      // the defining descriptor shaped.
      if (typeof prop === 'string' && shadowProps.has(prop)) {
        const meta = shadowMeta.get(prop);
        // Round-53 #98: a writable:false shadow's descriptor value is frozen
        // at the target shadow's value (reporting the fresher Map value
        // trips the descriptor invariant — see the get trap twin).
        const frozenValue = meta?.writable === false ? shadowProps.get(prop) : undefined;
        return { value: frozenValue ?? data.get(prop) ?? shadowProps.get(prop), writable: meta?.writable ?? true, enumerable: meta?.enumerable ?? true, configurable: false };
      }
      // Round-52 #98: invariant-only shadows report their placeholder
      // backing (target-consistent; the native reports no property —
      // documented divergence, reads/getItem stay native-shaped).
      // Round-53 #98: an item LANDED over a writable generic shadow (via
      // assignment/setItem, which create items natively) reports that
      // item's value here — the target backing is writable data, so a
      // differing reported value is invariant-safe.
      if (typeof prop === 'string' && invariantShadows.has(prop)) {
        const meta = shadowMeta.get(prop);
        const landedValue = meta?.writable !== false && data.has(prop) ? data.get(prop) : undefined;
        return { value: landedValue, writable: meta?.writable ?? true, enumerable: meta?.enumerable ?? true, configurable: false };
      }
      if (typeof prop === 'string' && isReservedOnChain(target, prop)) return undefined;
      if (typeof prop === 'string' && data.has(prop)) {
        return { value: data.get(prop), writable: true, enumerable: true, configurable: true };
      }
      return Reflect.getOwnPropertyDescriptor(target, prop);
    },
  });
  // Round-49 #98: the global descriptors match the providers — both
  // Node's native webstorage and vitest's jsdom populate expose
  // `sessionStorage` as an ACCESSOR ({get, set, enumerable: true,
  // configurable: true}), not a writable data property, and
  // `Storage` as a non-enumerable data property. A data-descriptor
  // stub diverged on assignment/deletion shape (and on
  // `Object.keys(globalThis)` visibility for Storage).
  let sessionStorageValue: unknown = sessionStorageStub;
  Object.defineProperty(g, 'sessionStorage', {
    configurable: true,
    enumerable: true,
    get: () => sessionStorageValue,
    set: (v: unknown) => { sessionStorageValue = v; },
  });
  // Round-45 #98: expose the Storage-shaped constructor alongside the
  // stub (absent on Node 22 without --experimental-webstorage; present
  // natively on Node 25+/browsers, where this branch never runs).
  // Round-49 #98: enumerable:false to match every provider.
  if (!('Storage' in g)) {
    Object.defineProperty(g, 'Storage', {
      configurable: true,
      enumerable: false,
      writable: true,
      value: StorageStub,
    });
  }
}

// Round-52 #98: module marker so suites can force-install the stub via
// a dynamic import (the guard above only fires when the native keys
// are absent); no exports — loading stays side-effect-only.
export {};
