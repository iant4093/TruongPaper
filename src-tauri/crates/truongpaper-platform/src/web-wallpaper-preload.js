// src-tauri/crates/truongpaper-platform/src/web-wallpaper-preload.js
(function () {
  'use strict';

  const audioCallbacks = [];
  const audioErrorCounts = new Map();
  // Safe console calls (round-38): every error-path log goes through these
  // so a page-replaced/throwing `console` (or a throwing error object's
  // formatting) can never escape an error-isolation catch and break the
  // dispatch/watcher/setter it was guarding.
  const safeConsoleError = (...args) => { try { console.error(...args); } catch (e) { /* best-effort */ } };
  const safeConsoleWarn = (...args) => { try { console.warn(...args); } catch (e) { /* best-effort */ } };
  window.__truongpaper_fps_limit = 60;

  // 1. Wallpaper Engine Audio Listener Registration (128-float array: 0..63 Left, 64..127 Right)
  // Returns an unsubscribe function (Wallpaper Engine ignores the return value).
  // Registrations are objects, not bare callbacks: the registration object is
  // the epoch token an unsubscribe closure acts on. A stale unsubscribe (from
  // an earlier registration of the same callback, called again after the
  // callback re-registered) must be a no-op rather than removing the newer
  // registration the way an `indexOf(callback)` lookup would.
  // Wallpaper Engine keeps a SINGLE audio listener: a new registration
  // replaces the previous one (the superseded callback never fires
  // again), rather than accumulating distinct callbacks that all fire.
  // Replacement invalidates the old registration object first, so its
  // unsubscribe closure stays a no-op against the new registration.
  window.wallpaperRegisterAudioListener = function (callback) {
    if (typeof callback !== 'function') return function () {};
    for (const old of audioCallbacks) {
      old.active = false;
      audioErrorCounts.delete(old.callback);
    }
    audioCallbacks.length = 0;
    const reg = { callback, active: true };
    audioCallbacks.push(reg);
    return function () {
      if (!reg.active) return;
      reg.active = false;
      const at = audioCallbacks.indexOf(reg);
      if (at >= 0) audioCallbacks.splice(at, 1);
      audioErrorCounts.delete(callback);
    };
  };

  // Called by Rust backend at 60 Hz with a 128-element Array<number>
  window.__truongpaper_dispatch_audio = function (stereo128Array) {
    // Iterate a snapshot copy: callbacks may register/unregister (or throw and be
    // pruned) during dispatch, which would corrupt live-array index iteration.
    // Each snapshot entry's live registration is rechecked before it is
    // called: an earlier callback in this same dispatch may have
    // unsubscribed a later one (or pruned it after repeated errors), and a
    // registration removed mid-dispatch must not still fire this frame.
    const snapshot = audioCallbacks.slice().reverse();
    for (const reg of snapshot) {
      if (!reg.active || !audioCallbacks.includes(reg)) continue;
      const cb = reg.callback;
      try {
        cb(stereo128Array);
        // Success clears strikes only for the registration that is STILL
        // current (round-34, same token check as the catch path below):
        // if this callback unsubscribed/replaced itself during dispatch
        // and a nested dispatch already recorded strikes for a fresh
        // registration of the same callback, an unconditional delete
        // here would wipe those new-registration strikes.
        if (reg.active && audioCallbacks.includes(reg)) {
          audioErrorCounts.delete(cb);
        }
      } catch (err) {
        // Strike only a registration that is STILL current at catch
        // time (round-32), using the same registration-token check as
        // the success path above (`reg.active &&
        // audioCallbacks.includes(reg)`): a callback that unsubscribed
        // itself (or was replaced) during dispatch and then threw must
        // not earn a strike — the count is keyed by callback identity,
        // so the stray entry would be inherited by a later
        // re-registration of the same function and prune it early.
        // Replacement and unsubscribe already delete the count, and a
        // dead registration must NOT delete it again here: by the time
        // this catch runs the same callback may have re-registered
        // (a fresh registration token) and a nested dispatch may
        // already have recorded strikes belonging to that fresh
        // registration, which an unconditional delete would wipe. In
        // this dead branch the token check is false by construction,
        // so the count is left untouched for the current registration.
        const stillCurrent = reg.active && audioCallbacks.includes(reg);
        if (!stillCurrent) {
          safeConsoleError('[TruongPaper WebBridge] Audio callback error:', err);
          continue;
        }
        // A consistently throwing listener is pruned after 3 strikes instead of spamming
        // the console (and burning frame time) forever; fresh closures from re-init are
        // new registrations and get their own budget.
        const n = (audioErrorCounts.get(cb) || 0) + 1;
        if (n >= 3) {
          reg.active = false;
          const at = audioCallbacks.indexOf(reg);
          if (at >= 0) audioCallbacks.splice(at, 1);
          audioErrorCounts.delete(cb);
          safeConsoleError('[TruongPaper WebBridge] Audio callback removed after repeated errors:', err);
        } else {
          audioErrorCounts.set(cb, n);
          safeConsoleError('[TruongPaper WebBridge] Audio callback error:', err);
        }
      }
    }
  };

  // 2. Property listener with buffering: the Rust backend fires dispatches fire-and-forget
  // (initial props once at page load, then live deltas), but a page may install its
  // listener asynchronously. Cache the merged payloads and replay them when a listener is
  // assigned, instead of dropping everything that arrived before it existed.
  let cachedProps = null;
  let cachedGeneral = null;
  // Buffer generations (round-29): bumped on every dispatch that
  // (re)builds the corresponding buffered payload with new content
  // (an empty dispatch into an already-empty buffer does not advance
  // it, round-30 — the content is unchanged). A zero-key buffered
  // payload gets a FRESH identity on each dispatch even when its
  // content is unchanged (`{}` merged into a new `cachedProps`), so
  // identity/coverage dedupe cannot tell "the `{}` this listener
  // already received" from "a new `{}` dispatch": delivery records
  // carry the generation they were delivered at, and an empty replay
  // is suppressed only when that generation is still current.
  let cachedPropsGeneration = 0;
  let cachedGeneralGeneration = 0;
  // Host pause state (round-37): WE calls `wallpaperPropertyListener.setPaused`
  // on pause/resume and once at load when starting paused. The playback
  // preload owns the actual freeze; it notifies this bridge (see the
  // `__truongpaper_host_paused_changed` hook below) and this state is what
  // late-registering / late-attaching listeners are replayed. The
  // generation bumps on every accepted transition so an initial delivery
  // can be deduped per pause period (a returning listener is not
  // re-notified within the same pause, but is notified again on the next).
  let hostPaused = false;
  let hostPausedGeneration = 0;
  let propertyListener = undefined;
  // Copy own enumerable keys via defineProperty (never plain assignment /
  // Object.assign): an own `__proto__` key from JSON must stay an own data
  // property instead of invoking Object.prototype's __proto__ setter and
  // replacing the target's prototype (losing the property entirely).
  const hasOwnKey = (obj, key) => Object.prototype.hasOwnProperty.call(obj, key);
  // Realm-tolerant `Object.prototype` check (a payload object literal
  // evaluated in another realm carries that realm's `Object.prototype`):
  // the object prototype is the null-prototyped object whose own
  // `constructor`'s `prototype` points back at it.
  const isObjectPrototype = (candidate) => {
    if (candidate === Object.prototype) return true;
    if (!candidate || typeof candidate !== 'object') return false;
    try {
      return Object.getPrototypeOf(candidate) === null
        && hasOwnKey(candidate, 'constructor')
        && typeof candidate.constructor === 'function'
        && candidate.constructor.prototype === candidate;
    } catch (err) { return false; }
  };
  // A `__proto__` entry in a JS object *literal* — and the Rust dispatch
  // embeds the JSON payload as a literal
  // (`__truongpaper_dispatch_properties({...}, null)`) — creates no own key:
  // with an object/array value it sets the object's prototype instead, so
  // `Object.keys`/`getOwnPropertyNames` never see it and the property would
  // silently drop out of the cache merge and every delivery. (The
  // files-by-prop snapshot below already recovers an array prototype the
  // same way.) Recover that lost value from the prototype when it is data:
  // a non-null object that is neither `Object.prototype` nor a genuine
  // prototype object of a builtin/class (whose `constructor.prototype`
  // points back at it), and that is itself plain data (array, or a plain
  // object's prototype chain). A primitive/`null` literal `__proto__` value
  // never reaches the prototype (ignored / null-proto, indistinguishable
  // from `Object.create(null)`) and stays unrecoverable at this layer.
  // Returns `undefined` when there is nothing to recover (a recovered value
  // is always an object, so `undefined` is unambiguous).
  const recoveredProtoValue = (source) => {
    if (!source || typeof source !== 'object' || Array.isArray(source)) return undefined;
    if (hasOwnKey(source, '__proto__')) return undefined;
    let proto;
    try { proto = Object.getPrototypeOf(source); } catch (err) { return undefined; }
    if (!proto || (typeof proto !== 'object' && typeof proto !== 'function')) return undefined;
    if (isObjectPrototype(proto)) return undefined;
    try {
      const ctor = proto.constructor;
      if (ctor && ctor.prototype === proto) return undefined;
    } catch (err) { return undefined; }
    if (Array.isArray(proto)) return proto;
    let protoProto;
    try { protoProto = Object.getPrototypeOf(proto); } catch (err) { return undefined; }
    if (protoProto !== null && !isObjectPrototype(protoProto)) return undefined;
    return proto;
  };
  // Own enumerable string keys (the `Object.keys` set, via
  // `getOwnPropertyNames` + descriptor check so a non-enumerable own key is
  // still excluded), plus a recovered literal `__proto__` (above) appended
  // when present.
  const payloadOwnKeys = (source) => {
    if (!source || typeof source !== 'object') return [];
    const keys = [];
    for (const key of Object.getOwnPropertyNames(source)) {
      const desc = Object.getOwnPropertyDescriptor(source, key);
      if (desc && desc.enumerable) keys.push(key);
    }
    if (recoveredProtoValue(source) !== undefined) keys.push('__proto__');
    return keys;
  };
  // Descriptor-safe value read for a payload key: a data descriptor's value
  // is taken without invoking anything; an accessor goes through the normal
  // read (the historical behavior); a recovered `__proto__` reads from the
  // prototype.
  const payloadOwnValue = (source, key) => {
    if (key === '__proto__' && !hasOwnKey(source, key)) return recoveredProtoValue(source);
    const desc = Object.getOwnPropertyDescriptor(source, key);
    if (desc && 'value' in desc) return desc.value;
    return source[key];
  };
  const assignOwnKeys = (target, source) => {
    if (!source || typeof source !== 'object') return target;
    for (const key of payloadOwnKeys(source)) {
      // Per-key guard (round-44, mirroring the object-clone path below):
      // a throwing accessor (`payloadOwnValue` read) or a refused
      // `defineProperty` for one key skips only that key instead of
      // aborting assignment of the remaining keys.
      try {
        Object.defineProperty(target, key, {
          value: payloadOwnValue(source, key),
          enumerable: true,
          configurable: true,
          writable: true,
        });
      } catch (err) { continue; }
    }
    return target;
  };
  // Deep copy handed to a callback on each delivery (regular dispatch and
  // every replay path): delivery records keep the original payload identity
  // for dedupe, while the callback receives its own copy — deep, not just
  // top-level — so a callback mutating a nested value (e.g.
  // `payload.x.value = ...`, the shape of every user-property entry) cannot
  // corrupt the buffered `cachedProps`/`cachedGeneral` objects later replays
  // are built from, whose nested `{value}` wrappers the merge shares with
  // the dispatched delta. Bounded (depth/node budget counting every
  // visited value, key and slot, walks breaking over budget; subtrees
  // past the budget are shared as-is) and cycle-safe (one clone per
  // source object, so cycles and shared references stay consistent
  // within a delivery).
  // Only plain data is cloned (arrays, plain objects — including ones
  // carrying a recovered literal `__proto__`, which arrive with a data
  // object as their prototype); class instances and other builtins pass by
  // reference, as payloads are JSON-shaped data. `Date`/`RegExp` values are
  // cloned as themselves.
  const PAYLOAD_COPY_MAX_DEPTH = 32;
  const PAYLOAD_COPY_MAX_NODES = 10000;
  // Deep-copied delivery payload -> the canonical payload it was copied
  // from (WeakMap: copies die with the callback's retention). The
  // assignment-fallback wrapper below receives only the COPY handed to
  // the callback; recording delivery under that copy never identity-
  // matches the canonical cached/delta payload the dispatch, setter and
  // watcher paths record (and coverage-check with `Object.is` on nested
  // values), so each fallback delivery consumed TWO of the bounded
  // 32-entry dedupe records — halving the effective bound for sealed
  // listeners (a duplicate replay became possible after 16 deliveries
  // instead of 32). Interning the copy to its source lets the wrapper
  // record under the canonical reference, so its record collapses onto
  // the dispatch path's (same payload identity, LRU-touched, no extra
  // slot consumed).
  const deliveryCopySources = new WeakMap();
  const copyPayloadForDelivery = (payload) => {
    if (!payload || typeof payload !== 'object') return payload;
    const seen = new Map();
    let nodes = 0;
    const cloneValue = (value, depth) => {
      // Node budget counts every visited value (round-47), primitives
      // included: a flat object/array of primitives previously cost one
      // node for the container and nothing per entry, so a huge
      // primitive-valued payload walked (and defined) every key/slot
      // without ever reaching the cap. Seen hits (cycles/shared refs)
      // are free — that subtree was already counted once — and the
      // per-key/per-slot loop counts below bound holes and entries
      // whose reads must stop at the cap. Over-budget values share
      // as-is (the existing subtree rule for primitives is a no-op).
      if (value && typeof value === 'object' && seen.has(value)) return seen.get(value);
      if (++nodes > PAYLOAD_COPY_MAX_NODES) return value;
      if (!value || typeof value !== 'object') return value;
      if (depth > PAYLOAD_COPY_MAX_DEPTH) return value;
      try {
        // Tag-based (not `instanceof`) so cross-realm Dates/RegExps clone too.
        const tag = Object.prototype.toString.call(value);
        if (tag === '[object Date]') {
          const copy = new Date(value.getTime());
          seen.set(value, copy);
          return copy;
        }
        if (tag === '[object RegExp]') {
          const copy = new RegExp(value.source, value.flags);
          seen.set(value, copy);
          return copy;
        }
      } catch (err) { /* exotic value: fall through to the plain-object path */ }
      if (Array.isArray(value)) {
        const copy = [];
        seen.set(value, copy);
        // Per-element guard (round-44, mirroring the object-clone path
        // below): a throwing element getter (or a throwing `in` trap on
        // a Proxy array) skips only that element — leaving a hole in
        // the copy — instead of aborting the clone of the rest. The
        // length read is captured first; an unreadable length falls
        // back to sharing the original array rather than throwing.
        let length;
        // Length-throw fallback (round-47): unregister the just-created
        // copy before returning the original — `seen` was already set
        // above, so a later shared/cyclic reference to this array would
        // otherwise resolve to the empty copy instead of the original
        // this fallback returns now.
        try { length = value.length; } catch (err) { seen.delete(value); return value; }
        for (let i = 0; i < length; i++) {
          // Node budget counts every index slot (round-46) and breaks
          // over budget (round-47): a hole previously cost nothing, so
          // a huge sparse array walked its full length (and cloned
          // elements past it) without ever reaching the cap. Counting
          // the slot first (before any element read) and breaking means
          // the walk stops at the cap — the length restore below still
          // gives the copy the captured length, with the remaining
          // slots as holes.
          if (++nodes > PAYLOAD_COPY_MAX_NODES) break;
          try {
            if (i in value) copy[i] = cloneValue(value[i], depth + 1);
          } catch (err) { continue; }
        }
        // Restore the captured length (round-45): trailing holes (or
        // a skipped final element) assigned nothing, so without this
        // the copy's `length` shrinks to its last assigned index and
        // consumers reading `.length` see a truncated array.
        try { copy.length = length; } catch (err) { /* best-effort */ }
        return copy;
      }
      let proto;
      try { proto = Object.getPrototypeOf(value); } catch (err) { return value; }
      const cloneable =
        proto === null || isObjectPrototype(proto) || recoveredProtoValue(value) !== undefined;
      if (!cloneable) return value;
      const copy = {};
      seen.set(value, copy);
      // Guarded per-key clone (round-45): `payloadOwnKeys` itself can
      // throw (a Proxy `ownKeys`/descriptor trap on this subtree) —
      // that subtree is skipped (the registered empty copy is
      // returned) instead of aborting the whole payload clone. Each
      // key's read + nested clone + define is likewise guarded
      // together: a throwing accessor, a nested subtree whose own
      // guards still surface a throw, or a refused `defineProperty`
      // skips only that key's subtree (`continue`), mirroring
      // `assignOwnKeys` above and the array per-element guard.
      let ownKeys;
      try {
        ownKeys = payloadOwnKeys(value);
      } catch (err) {
        return copy;
      }
      for (const key of ownKeys) {
        // Node budget counts every key (round-47) and breaks over
        // budget: counted before the key's value is read, so a huge
        // flat object's accessor reads also stop at the cap instead
        // of walking every key. Remaining keys are absent from the
        // copy (the budget-exhausted subtree rule, at key granularity).
        if (++nodes > PAYLOAD_COPY_MAX_NODES) break;
        try {
          const nested = payloadOwnValue(value, key);
          Object.defineProperty(copy, key, {
            value: cloneValue(nested, depth + 1),
            enumerable: true,
            configurable: true,
            writable: true,
          });
        } catch (err) {
          continue; // a throwing accessor must not break delivery of the rest
        }
      }
      return copy;
    };
    const result = cloneValue(payload, 0);
    if (result !== payload) {
      try { deliveryCopySources.set(result, payload); } catch (err) { /* best-effort interning */ }
    }
    return result;
  };
  // The canonical payload a delivered copy was made from (see
  // `deliveryCopySources` above), or the payload itself when it is not
  // one of our delivery copies (a direct page call with its own object).
  // Exactly one level: the recorded source is the payload the dispatch /
  // setter / watcher paths themselves record and coverage-check against.
  const canonicalDeliveredPayload = (payload) => {
    try {
      if (payload && typeof payload === 'object') {
        const source = deliveryCopySources.get(payload);
        if (source !== undefined) return source;
      }
    } catch (err) { /* fall through to the payload itself */ }
    return payload;
  };
  // Materialize a dispatched payload as a fresh plain object graph with any
  // literal-arrived `__proto__` (at any depth) as own keys: deep copy for
  // plain JSON-shaped payloads (preserving cycles/shared references within
  // the payload), shallow own-key rebuild otherwise.
  const normalizePayloadForDispatch = (payload) => {
    if (!payload || typeof payload !== 'object' || Array.isArray(payload)) return payload;
    let proto;
    try { proto = Object.getPrototypeOf(payload); } catch (err) { return assignOwnKeys({}, payload); }
    const plain =
      proto === null || isObjectPrototype(proto) || recoveredProtoValue(payload) !== undefined;
    return plain ? copyPayloadForDelivery(payload) : assignOwnKeys({}, payload);
  };
  // Successful deliveries per listener+method: a small bounded set of
  // {fn, payload} pairs (by identity), so the late-appearance watcher below
  // can replay a buffered payload to a newly-appearing method exactly once —
  // never duplicating a delivery the setter/dispatch path already made with
  // that same payload object, and never re-delivering to a method that
  // returns (A -> B -> A) while the same payload is still buffered (a single
  // remembered pair per method forgot A as soon as B was delivered to).
  // Records are keyed by fn identity (WeakMaps listener -> fn -> method):
  // deliveries to other methods no longer evict, in FIFO order, the record
  // of a still-reachable stable method (only that fn's own oldest payloads
  // are dropped past the per-fn bound, LRU-touched on a match), and a record
  // disappears only when the fn itself becomes unreachable. A re-registered
  // fn that is still reachable therefore still matches its earlier delivery.
  const lastDelivered = new WeakMap();
  const DELIVERED_SET_LIMIT = 32;
  let deliverySeq = 0;
  // Buffer generation a delivery of `name` belongs to right now (see
  // the generation counters at `cachedProps`): regular dispatches bump
  // the counter before delivering, so a record stamped here names the
  // buffered-payload generation the delivered delta was dispatched
  // with; setter/watcher replays record the still-current buffer.
  const payloadGeneration = (name) =>
    name === 'applyUserProperties' ? cachedPropsGeneration
    : name === 'setPaused' ? hostPausedGeneration
    : cachedGeneralGeneration;
  const isZeroKeyPayload = (payload) =>
    !!payload && typeof payload === 'object' && !Array.isArray(payload)
    && payloadOwnKeys(payload).length === 0;
  // Whether any recorded entry is a zero-key delivery stamped at the
  // CURRENT buffer generation for `name`: the empty-payload dedupe.
  // Coverage (`payloadCoveredBy`) is vacuous for a zero-key payload, so
  // the generation is the only thing tying a recorded `{}` delta to
  // the merged buffered `{}` a replay would re-send — a `{}` from an
  // older generation (another listener was current when it dispatched)
  // must not suppress this generation's replay.
  const zeroKeyDeliveredAtCurrentGeneration = (entries, name) => {
    const generation = payloadGeneration(name);
    // Called records only (round-45): a never-called stale attempt
    // (recorded before a generation recheck superseded it, see the
    // delivery loops) must not claim this generation's delivery.
    return Array.isArray(entries) && entries.some((e) =>
      !!e && !!e.called && e.gen === generation && isZeroKeyPayload(e.payload));
  };
  // `called` (round-45): whether the fn was actually invoked with
  // this payload. The generation-recheck delivery loops record an
  // in-flight attempt (`called: false`) before copying/rechecking —
  // needed so a reentrant replay during the callback sees it — and
  // flip it to `true` only at the moment the fn is actually called
  // (`markDeliveryCalled` below). An attempt superseded by a newer
  // generation (or skipped after the bounded recheck loop) stays
  // never-called, and the matchers below neither identity-match nor
  // coverage-count it: it never reached the fn. Call sites that
  // record at/after an actual invocation keep the default `true`.
  const recordDelivery = (listener, name, fn, payload, called = true) => {
    try {
      let byFn = lastDelivered.get(listener);
      if (!byFn) {
        byFn = new WeakMap();
        lastDelivered.set(listener, byFn);
      }
      // Fallback wrappers (defined below) deliver through the resolved
      // method they forward to: record under that unwrapped fn, not the
      // wrapper, so watcher/setter replays resolving to the unwrapped fn
      // match this delivery. Call sites that resolve the wrapper here
      // before calling pass the resolved fn already (no-op then).
      // Sequence captured BEFORE the fallback identity read (round-55):
      // that read (`fn[MARK]`/`fn[PREV]`, possibly through a hostile
      // accessor/Proxy) can run page code that reentrantly RECORDS this
      // same payload (a nested delivery, `called: true`, seq after this
      // capture). Splicing every payload-identical entry afterwards
      // deleted that nested record and replaced it with this call's
      // (possibly never-called in-flight) entry, losing the delivery
      // the nested call made. The splice below therefore only removes
      // entries recorded up to the capture — the entries that existed
      // before the identity read ran — and any nested record made
      // during the read survives alongside this entry.
      const seqBeforeFallbackRead = deliverySeq;
      let keyFn = fn;
      if (isFallbackWrapper(fn)) {
        const unwrapped = unwrapFallbackWrapper(fn);
        if (unwrapped && (typeof unwrapped === 'function' || typeof unwrapped === 'object')) {
          keyFn = unwrapped;
        }
      }
      let rec = byFn.get(keyFn);
      if (!rec) {
        rec = {};
        byFn.set(keyFn, rec);
      }
      let entries = rec[name];
      if (!Array.isArray(entries)) {
        entries = [];
        rec[name] = entries;
      }
      for (let i = entries.length - 1; i >= 0; i--) {
        if (entries[i].payload === payload
          && ((entries[i].seq ?? 0) <= seqBeforeFallbackRead)) entries.splice(i, 1);
      }
      entries.push({ payload, seq: ++deliverySeq, gen: payloadGeneration(name), called: !!called });
      while (entries.length > DELIVERED_SET_LIMIT) entries.shift();
    } catch (err) { /* non-object listener/fn: delivery tracking is best-effort */ }
  };
  const deliveredEntries = (listener, name, fn) => {
    try {
      const byFn = lastDelivered.get(listener);
      // Match the key `recordDelivery` stored under (see there): a fallback
      // wrapper resolves to its unwrapped fn.
      let keyFn = fn;
      if (isFallbackWrapper(fn)) {
        const unwrapped = unwrapFallbackWrapper(fn);
        if (unwrapped && (typeof unwrapped === 'function' || typeof unwrapped === 'object')) {
          keyFn = unwrapped;
        }
      }
      const rec = byFn && byFn.get(keyFn);
      const entries = rec && rec[name];
      return Array.isArray(entries) ? entries : undefined;
    } catch (err) {
      return undefined;
    }
  };
  // Whether recorded `candidates` (payload objects actually delivered)
  // collectively cover every key of `payload` with an identical value. This
  // is the key-accurate form of dedupe: a fn that received {a} and later
  // {b} as separate deltas has received the merged {a,b}, while a fn that
  // received only {b} has not — identity-only matching against the merged
  // object cannot tell those cases apart.
  const payloadCoveredBy = (payload, candidates) => {
    if (!payload || typeof payload !== 'object' || !candidates.length) return false;
    // `payloadOwnKeys` (not `Object.keys`) so a literal-arrived `__proto__`
    // recovered from the prototype counts as a key that must be covered,
    // and `payloadOwnValue` so both sides read it descriptor-safely.
    const keys = payloadOwnKeys(payload);
    // Zero-key payload: vacuously "covered" by everything and by
    // nothing — return false here so coverage alone never suppresses
    // it. The matchers below dedupe `{}` by buffer generation instead
    // (round-29): only a zero-key delivery recorded at the current
    // generation counts, since the merged buffered identity differs
    // from the recorded delta identity on every dispatch.
    if (!keys.length) return false;
    return keys.every((key) => candidates.some((c) =>
      !!c && typeof c === 'object'
      && payloadOwnKeys(c).includes(key)
      && Object.is(payloadOwnValue(c, key), payloadOwnValue(payload, key))));
  };
  const deliveredMatches = (listener, name, fn, payload) => {
    // Whole-body guard (round-40), mirroring `watcherReplayMatches`
    // below: a throwing accessor reached via `payloadCoveredBy` (or
    // the entry walk itself) must read as "not covered" so delivery
    // proceeds — unguarded, it escaped the watcher tick after the
    // tick had already advanced its last-seen state, and the payload
    // was never delivered on any later tick either.
    try {
    const entries = deliveredEntries(listener, name, fn);
    if (!entries || !entries.length) return false;
    // `setPaused` boolean payloads dedupe generation-keyed (round-38):
    // `true === true` across pause periods must not identity-match a
    // previous period's delivery — only a record stamped at the CURRENT
    // `hostPausedGeneration` counts (mirrors `deliverSetPausedValue`).
    // Called records only (round-45): a never-called stale attempt
    // must not identity-match (nor, below, coverage-count) a payload
    // the fn never received.
    const at = entries.findIndex((e) => !!e.called && e.payload === payload
      && (name !== 'setPaused' || e.gen === payloadGeneration(name)));
    if (at >= 0) {
      // LRU touch (sequence preserved): a matched re-registration keeps this
      // payload at the recent end of this fn's own list.
      entries.push(entries.splice(at, 1)[0]);
      return true;
    }
    // Zero-key payload (round-29): the buffered identity is a fresh
    // merged object on every dispatch, so it never identity-matches
    // the recorded `{}` delta, and coverage is vacuous/false above.
    // Suppress only when this fn's last-generation delivery was itself
    // an empty payload at the current buffer generation — an empty
    // dispatch from an older generation (delivered while another
    // listener was current) must still replay to this fn.
    if (isZeroKeyPayload(payload) && zeroKeyDeliveredAtCurrentGeneration(entries, name)) {
      const zeroAt = entries.findIndex((e) =>
        !!e.called && e.gen === payloadGeneration(name) && isZeroKeyPayload(e.payload));
      if (zeroAt >= 0) entries.push(entries.splice(zeroAt, 1)[0]);
      return true;
    }
    // General properties are wholesale replacements (`cachedGeneral` is
    // replaced, never merged), so collective key coverage must not claim
    // this fn received the current wholesale payload: it may only have
    // received earlier wholesale payloads whose keys/values happen to
    // cover it (e.g. `{a}` then `{b}` vs a later `{a,b}` it never got).
    // Exact payload identity only for general; collective coverage is
    // sound only for merged property deltas.
    if (name === 'applyGeneralProperties') return false;
    // Coverage counts only called records (round-45): collectively
    // covering keys from a never-called stale attempt would claim
    // deliveries the fn never received.
    return payloadCoveredBy(payload,
      entries.filter((e) => !!e.called).map((e) => e.payload));
    } catch (err) {
      return false;
    }
  };
  // Whether this fn+payload was recorded *after* `sinceSeq` — i.e. during the
  // dispatch currently in progress, not by an earlier dispatch that happens
  // to reuse the same payload object.
  const deliveredMatchesSince = (listener, name, fn, payload, sinceSeq) => {
    // Whole-body guard (round-41), mirroring `deliveredMatches`
    // (round-40): a Proxy payload whose traps throw (e.g. in
    // `isZeroKeyPayload`/`payloadGeneration`) must read as "not
    // delivered since" so delivery proceeds — unguarded, the throw
    // escaped the dispatch after the payload was recorded
    // attempted, and it was lost on every later tick too.
    try {
      const entries = deliveredEntries(listener, name, fn);
      if (!entries) return false;
      // Called records only (round-45, as in `deliveredMatches`): an
      // in-flight never-called attempt recorded by an outer dispatch
      // whose copy is running right now is not a delivery yet.
      if (entries.some((e) => !!e.called && e.payload === payload && e.seq > sinceSeq
        && (name !== 'setPaused' || e.gen === payloadGeneration(name)))) return true;
      // Zero-key in-dispatch replay (round-29): the replay recorded the
      // merged buffered `{}` under a different identity than this
      // dispatch's `{}` delta; the current-generation empty record made
      // during this dispatch is the match.
      return isZeroKeyPayload(payload) && entries.some((e) =>
        !!e.called && e.seq > sinceSeq && e.gen === payloadGeneration(name) && isZeroKeyPayload(e.payload));
    } catch (err) {
      return false;
    }
  };
  // Payloads recorded per listener+method (bounded list), regardless of the
  // function identity they replayed to. A getter that returns a fresh bound
  // function on every access defeats fn-identity dedupe (the resolved fn
  // differs every 50 ms tick); the watcher still replays at most once per
  // covered payload per method unless the payload itself changed. Matching
  // is by identity or key coverage (`payloadCoveredBy`) over the recorded
  // payloads, so a regular dispatch records only the delta actually passed
  // (not the merged buffered payload) without losing suppression once the
  // recorded deltas collectively cover the merged payload.
  const watcherReplayed = new WeakMap();
  const watcherReplayMatches = (listener, name, payload) => {
    try {
      const rec = watcherReplayed.get(listener);
      const recorded = rec && rec[name];
      if (!Array.isArray(recorded) || !recorded.length) return false;
      // Called records only (round-45, as in `deliveredMatches`).
      if (recorded.some((e) => e && !!e.called && e.payload === payload
        && (name !== 'setPaused' || e.gen === payloadGeneration(name)))) return true;
      // Zero-key payload, fn-agnostic form (round-29): see
      // `deliveredMatches` — current-generation empty record only.
      if (isZeroKeyPayload(payload) && zeroKeyDeliveredAtCurrentGeneration(recorded, name)) return true;
      // Wholesale general payloads: exact identity only (see
      // `deliveredMatches`); collective coverage only for merged deltas.
      if (name === 'applyGeneralProperties') return false;
      return payloadCoveredBy(payload,
        recorded.filter((e) => !!e && !!e.called).map((e) => e.payload));
    } catch (err) {
      return false;
    }
  };
  // Whether a watcher-replay delivery of `payload` was recorded after
  // `sinceSeq` (i.e. during the dispatch currently in progress). Records
  // carry the shared delivery sequence so the in-dispatch guard in
  // `deliverProperties` can recognise a replay made by a callback earlier
  // in the same dispatch even when the method resolves to a fresh fn
  // identity on every access (per-fn records can never match there).
  const watcherReplayMatchesSince = (listener, name, payload, sinceSeq) => {
    try {
      const rec = watcherReplayed.get(listener);
      const recorded = rec && rec[name];
      if (!Array.isArray(recorded) || !recorded.length) return false;
      // Called records only (round-45, as in `deliveredMatchesSince`).
      const since = recorded.filter((e) => e && !!e.called && e.seq > sinceSeq);
      if (!since.length) return false;
      if (since.some((e) => e.payload === payload
        && (name !== 'setPaused' || e.gen === payloadGeneration(name)))) return true;
      // Zero-key in-dispatch replay (round-29): a current-generation
      // empty record made during this dispatch matches this dispatch's
      // empty delta even though the identities differ (merged buffer
      // vs delta — see `deliveredMatchesSince`).
      if (isZeroKeyPayload(payload)
        && since.some((e) => e.gen === payloadGeneration(name) && isZeroKeyPayload(e.payload))) return true;
      if (name === 'applyGeneralProperties') return false;
      return payloadCoveredBy(payload, since.map((e) => e.payload));
    } catch (err) {
      return false;
    }
  };
  // `called`: see `recordDelivery` (round-45).
  const recordWatcherReplay = (listener, name, payload, called = true) => {
    try {
      // Sequence captured BEFORE the registry reads below (round-56,
      // mirroring `recordDelivery` round-55): those reads can run page
      // code (a replaced WeakMap primitive, a hostile listener) that
      // reentrantly replays this same payload and records it called.
      // Splicing every payload-identical entry afterwards deleted that
      // nested record and replaced it with this call's (possibly
      // never-called in-flight) entry. The splice below therefore
      // only removes entries recorded up to the capture, and any
      // nested record made during the reads survives alongside.
      const seqAtRecord = deliverySeq;
      let rec = watcherReplayed.get(listener);
      if (!rec) {
        rec = {};
        watcherReplayed.set(listener, rec);
      }
      let recorded = rec[name];
      if (!Array.isArray(recorded)) {
        recorded = [];
        rec[name] = recorded;
      }
      for (let i = recorded.length - 1; i >= 0; i--) {
        if (recorded[i] && recorded[i].payload === payload
          && ((recorded[i].seq ?? 0) <= seqAtRecord)) recorded.splice(i, 1);
      }
      recorded.push({ payload, seq: ++deliverySeq, gen: payloadGeneration(name), called: !!called });
      while (recorded.length > DELIVERED_SET_LIMIT) recorded.shift();
    } catch (err) { /* best-effort, as above */ }
  };
  // Flip the in-flight attempt recorded above to called (round-45),
  // at the moment its fn is actually invoked: before the call, so a
  // reentrant replay during the callback still sees the (now called)
  // record and dedupes, while an attempt superseded before this
  // point stays never-called and is excluded by every matcher.
  // Best-effort like the recorders; finds the entry `recordDelivery`
  // stored under `fn` (wrapper-unwrapped via `deliveredEntries`).
  // `called` defaults to the round-45 flip-to-called; passing `false`
  // unmarks (round-48): a listener switch detected after marking (the
  // fn was never actually invoked for the superseded listener) must
  // roll the records back to never-called, or a later return of that
  // listener would read them as delivered and suppress the payload
  // it never received.
  const markDeliveryCalled = (listener, name, fn, payload, called = true) => {
    try {
      const entries = deliveredEntries(listener, name, fn);
      if (!entries) return;
      for (let i = entries.length - 1; i >= 0; i--) {
        if (entries[i] && entries[i].payload === payload) {
          entries[i].called = !!called;
          return;
        }
      }
    } catch (err) { /* best-effort */ }
  };
  const markWatcherReplayCalled = (listener, name, payload, called = true) => {
    try {
      const rec = watcherReplayed.get(listener);
      const recorded = rec && rec[name];
      if (!Array.isArray(recorded)) return;
      for (let i = recorded.length - 1; i >= 0; i--) {
        if (recorded[i] && recorded[i].payload === payload) {
          recorded[i].called = !!called;
          return;
        }
      }
    } catch (err) { /* best-effort */ }
  };
  // Method-identity recheck before invoking (round-50, mirroring the
  // directory `deliverFiles` stale-handler recheck): re-resolve the
  // installed method through `resolveNow` (the same resolver that
  // produced `capturedFn`) and report a stable replacement only when
  // two further resolves agree on a DIFFERENT fn than the captured
  // one. A fresh-per-access getter (every resolve a new bound
  // identity, so the two re-resolves disagree with each other) is NOT
  // a replacement — any bound instance is the same method slot, so
  // delivery proceeds with the captured fn. A throwing re-resolve is
  // UNKNOWN: report replaced (abort, never invoke the stale fn) so
  // the attempt's records are unmarked and a later replay retries.
  const methodIdentityStablyReplaced = (resolveNow, capturedFn) => {
    let currentFn;
    try { currentFn = resolveNow(); } catch (err) { return true; }
    if (currentFn === capturedFn) return false;
    let checkFn;
    try { checkFn = resolveNow(); } catch (err) { return true; }
    return checkFn === currentFn;
  };
  // Per-listener+method "dispatch landed while unresolvable" sequence
  // (round-37): bumped by `deliverProperties` whenever a payload dispatch
  // finds no callable method. The watcher pairs it with the buffer
  // generation: a method restored to the *same* fn after an unresolvable
  // window (no watcher tick in between, so identity never changed from
  // `lastSeen`'s point of view) still replays the payload it missed,
  // because this sequence moved even though the fn identity did not.
  // WeakMap-keyed like the other delivery records (best-effort).
  const unresolvedMethodSeqs = new WeakMap();
  const bumpUnresolvedMethod = (listener, name) => {
    try {
      let rec = unresolvedMethodSeqs.get(listener);
      if (!rec) {
        rec = {};
        unresolvedMethodSeqs.set(listener, rec);
      }
      rec[name] = (rec[name] || 0) + 1;
    } catch (err) { /* best-effort */ }
  };
  const getUnresolvedMethodSeq = (listener, name) => {
    try {
      const rec = unresolvedMethodSeqs.get(listener);
      return (rec && rec[name]) || 0;
    } catch (err) {
      return 0;
    }
  };
  // Listeners already instrumented, by object identity. A WeakSet needs no
  // property on the listener, so it also covers frozen/non-extensible
  // listeners whose marker property cannot be defined (those previously
  // accumulated a fresh pair of watchers on every assignment).
  const instrumentedListeners = new WeakSet();
  // Active watcher count per listener (one watcher per method, so normally
  // two), plus a per-method liveness token (`live[name]`) held by the one
  // active watcher for that method. A stopping watcher must not delete the
  // shared instrumented WeakSet entry/marker while its sibling watcher for
  // the same listener is still active: the entry is cleared only when the
  // last watcher for that listener stops (refcount reaches zero). The
  // per-method token is what makes the dead watcher's method rewatchable
  // in that window: on stop only its own token is cleared, the entry and
  // the sibling's token stay, and a later reassignment of the same
  // listener re-instruments (restarting just the dead method's watcher)
  // instead of seeing the retained entry and giving up on that method.
  const listenerWatcherCounts = new WeakMap();
  // Stop functions for the live watchers of a listener, by method name.
  // `syncPropertyListenerFromWindow` uses this to flush/retire the previous
  // listener's watchers synchronously on a switch, instead of leaving
  // their intervals running until their next tick notices the switch.
  // Each watcher registers its own idempotent stop function once its
  // interval exists and unregisters itself when it stops for any reason.
  const listenerWatcherStops = new WeakMap();
  // Stop function for the per-listener directory watcher (round-37,
  // `userDirectoryFiles*` methods): registered by `startDirectoryWatcher`
  // below and flushed by `stopListenerWatchers` on a listener switch,
  // like the per-method watcher stops above.
  const directoryWatcherStops = new WeakMap();
  const stopDirectoryWatcher = (listener) => {
    try {
      const stop = directoryWatcherStops.get(listener);
      if (typeof stop === 'function') stop();
    } catch (err) { /* best-effort */ }
  };
  const stopListenerWatchers = (listener) => {
    if (!listener || (typeof listener !== 'object' && typeof listener !== 'function')) return;
    try { stopDirectoryWatcher(listener); } catch (err) { /* best-effort */ }
    let stops;
    try { stops = listenerWatcherStops.get(listener); } catch (err) { return; }
    if (!stops) return;
    for (const name of ['applyUserProperties', 'applyGeneralProperties', 'setPaused']) {
      const stop = stops[name];
      if (typeof stop === 'function') {
        try { stop(); } catch (err) { /* retiring stale watchers is best-effort */ }
      }
    }
  };
  // Per-listener method boxes (`own` below), kept across a watcher
  // stop/reassignment cycle: reusing the same box preserves whether the
  // method was an own assignment or a prototype method. Recapturing on
  // re-instrumentation would call the getter once and freeze whatever it
  // returned (e.g. a prototype method) as an own value forever, so later
  // prototype replacements would never be seen again.
  const listenerMethodOwn = new WeakMap();
  // `consultDelivered` (setter replay only): skip a method that already
  // received this exact buffered payload (see `deliveredMatches`), so
  // re-assigning the same listener (A -> B -> A) does not re-deliver.
  // Regular dispatches pass no flag and always deliver.
  // Re-read `window.wallpaperPropertyListener` at dispatch time
  // (round-34): our accessor on `window` is configurable, so a page can
  // redefine it (data property, or a replacement accessor) and assign a
  // new listener object without our setter ever running. Delivery used
  // only the captured `propertyListener` variable, so such a redefined
  // listener received nothing and the stale captured one kept firing.
  // Guarded read: a throwing page getter keeps the captured listener
  // for this dispatch. When the read yields a different object, switch
  // the captured reference first (so instrumentation replay guards that
  // compare against `propertyListener` pass), flush/retire the previous
  // listener's stale watchers, and instrument the new listener
  // (wrapping its methods) before this dispatch delivers to it through
  // the normal path below. While our own accessor is still installed
  // the read returns the captured listener itself, so this is a no-op
  // on the ordinary setter path. Returns whether the listener switched:
  // the caller (`deliverProperties`) then replays the merged buffered
  // payloads (`cachedProps`/`cachedGeneral`) to the new listener instead
  // of only this dispatch's delta, which would otherwise leave the new
  // listener missing every payload buffered before it appeared.
  // Initial paused+directory delivery for a switched-in listener, to run
  // AFTER its buffered apply* props replay (round-38, matching the
  // `wallpaperPropertyListener` setter order: props -> paused -> files).
  // Guarded per leg: a paused callback that replaces the current
  // listener must not then receive the directory snapshot either.
  const deliverSwitchedListenerInitialState = (listener) => {
    if (!listener || propertyListener !== listener) return;
    try { deliverSetPausedValue(listener, hostPaused, false); } catch (err) { /* best-effort */ }
    if (propertyListener !== listener) return;
    try { deliverDirectorySnapshotToListener(listener); } catch (err) { /* best-effort */ }
  };
  const syncPropertyListenerFromWindow = () => {
    let current;
    try {
      current = window.wallpaperPropertyListener;
    } catch (err) { return false; }
    if (current === propertyListener) return false;
    const previous = propertyListener;
    propertyListener = current;
    if (previous && previous !== current) {
      try { stopListenerWatchers(previous); } catch (err) { /* stale watchers also self-retire on their next tick */ }
    }
    if (current) {
      try { instrumentPropertyListener(current); } catch (err) { /* dispatch below still uses the switched reference */ }
      // A switched-in listener has also missed the current host-pause
      // state and the directory snapshot (round-37), but those are NOT
      // delivered here (round-38): the sync runs before the caller's
      // buffered-props replay, and the setter order is props -> paused
      // -> files. Each sync caller now runs
      // `deliverSwitchedListenerInitialState` (or, for the host-pause
      // transition, its forced paused delivery followed by the
      // directory snapshot) immediately AFTER `deliverProperties` has
      // replayed the buffered apply* payloads to the new listener.
    }
    return true;
  };
  const deliverProperties = (propsPayload, generalSettings, consultDelivered) => {
    // Sync a page-redefined `wallpaperPropertyListener` first (see
    // `syncPropertyListenerFromWindow`), then capture the listener once
    // at dispatch start: both methods resolve against the same
    // snapshot even if the first callback reassigns
    // `wallpaperPropertyListener` mid-dispatch (that reassignment is
    // picked up at the next dispatch). Round-48 exception: a switch
    // detected after marking (see the identity rechecks below) skips
    // that invocation instead of calling the superseded listener —
    // its setter replay already delivered to the new listener.
    // Delivery-sequence + buffer-generation baselines are captured
    // BEFORE the sync (round-51): the sync instruments a switched-in
    // listener, and instrumentation runs page getters/callbacks that
    // can dispatch a newer generation or record deliveries — baselines
    // taken only afterwards compared equal against the already-moved
    // generation/sequence, so the stale-payload recapture and the
    // in-dispatch suppression below both missed those moves.
    const dispatchStartSeq = deliverySeq;
    const generationAtDispatchStart = {
      applyUserProperties: payloadGeneration('applyUserProperties'),
      applyGeneralProperties: payloadGeneration('applyGeneralProperties'),
    };
    const switchedListener = syncPropertyListenerFromWindow();
    const listener = propertyListener;
    if (!listener) return;
    if (switchedListener) {
      // The listener just switched (page redefined
      // `wallpaperPropertyListener`): it has missed every payload
      // buffered before it appeared, and this dispatch carries only
      // its delta (possibly of only one payload kind). Replay the
      // merged buffered payloads to it — after instrumentation, which
      // `syncPropertyListenerFromWindow` already ran — instead of the
      // delta alone, so the delta (already merged into the cache
      // before this call) is delivered exactly once as part of the
      // merged payload rather than once merged and once as a delta.
      // Consult-delivered semantics (like the setter replay) keep a
      // returning listener that already received the merged payload
      // from receiving it a second time.
      propsPayload = cachedProps || propsPayload;
      generalSettings = cachedGeneral || generalSettings;
      consultDelivered = true;
    }
    // (Baselines captured before the sync above — see the round-51
    // note there; the generation snapshot also serves the round-48
    // earlier-iteration staleness check in the loop below.)
    for (const [name, initialPayload] of [
      ['applyUserProperties', propsPayload],
      ['applyGeneralProperties', generalSettings],
    ]) {
      let payload = initialPayload;
      if (!payload) continue;
      // Two payload identities are in play. Both delivery records (per-fn
      // and the fn-agnostic watcher marker) must name only what was
      // actually called with (`payload`): on a regular dispatch that is
      // just the delta, so recording the merged `cachedProps` would falsely
      // claim this fn received keys it never saw (e.g. a method installed
      // after an earlier dispatch) and watcher/setter replay would then
      // wrongly suppress the merged payload it still needs. Matching keys
      // off identity *or* collective key coverage (`payloadCoveredBy`)
      // keeps suppression accurate once the recorded deltas do collectively
      // cover the merged payload. `deliveredPayload` (merged buffered
      // payload: `cachedProps`/`cachedGeneral`) is retained only for the
      // consult checks and for throw-attempt marking below. (On the
      // setter-replay path `payload` already is the merged payload, so the
      // two coincide there.)
      let deliveredPayload =
        name === 'applyUserProperties' ? (cachedProps || payload) : (cachedGeneral || payload);
      // Generation recapture at iteration start (round-48): if this
      // payload's buffer generation moved since dispatch start (an
      // earlier leg of THIS dispatch dispatched a newer generation
      // through a callback/getter), the loop's `initialPayload` is
      // stale — recapture the fresh buffered payload before any
      // consult check or invocation below keys off it. The settled
      // checks further down (delivered-matches-since and friends)
      // then suppress it when the nested dispatch already delivered
      // the fresh payload to this fn, exactly as at the round-43
      // recheck.
      if (payloadGeneration(name) !== generationAtDispatchStart[name]) {
        const freshPayload =
          name === 'applyUserProperties' ? cachedProps : cachedGeneral;
        if (freshPayload) {
          payload = freshPayload;
          deliveredPayload = freshPayload;
        }
      }
      // Buffer generation the payload above belongs to (round-43): the
      // re-resolves below (method read, `effectiveListenerFn`, the
      // fresh-per-access re-reads) can dispatch a newer generation
      // through a getter mid-resolve, after which `payload` is stale.
      let capturedGeneration = payloadGeneration(name);
      let invocationPayload = payload;
      let fn;
      let effectiveFn;
      // Whether `fn` was actually invoked below (round-45): the catch
      // records a throwing attempt only when the call happened.
      let deliveryCalled = false;
      try {
        // Resolve the method at call time through the listener's getter on
        // every dispatch — never a function snapshot captured earlier, so a
        // method replaced on the instance/prototype since is the one called.
        // The read is inside the try: a throwing getter for one method must
        // not break delivery of the other.
        fn = listener[name];
        if (typeof fn !== 'function') {
          // Payload landed while this method is unresolvable (round-37):
          // mark it so the watcher replays to the same fn if it is
          // restored before the next tick (identity unchanged, dirty
          // sequence changed — see `getUnresolvedMethodSeq`).
          try { bumpUnresolvedMethod(listener, name); } catch (err) { /* best-effort */ }
          continue;
        }
        // A fallback wrapper forwards to its resolved method: consult and
        // record deliveries under that unwrapped fn (watcher/setter
        // replays resolve to it), not under the wrapper identity.
        effectiveFn = effectiveListenerFn(listener, name, fn);
        if (consultDelivered && deliveredMatches(listener, name, effectiveFn, deliveredPayload)) continue;
        if (consultDelivered && watcherReplayMatches(listener, name, deliveredPayload)) {
          // Fn-agnostic suppression is only sound for an unstable method
          // identity (a getter returning a fresh bound fn per access, whose
          // per-fn delivered record can never match). A STABLE fn that has
          // not received this payload — e.g. a replacement installed while
          // this listener was inactive and its watcher stopped — must still
          // receive the buffered payload on reassignment: the earlier fn's
          // delivery does not count for it. Detect fresh-per-access by
          // re-resolving; identical identity means stable, so fall through.
          let freshPerAccess = false;
          try { freshPerAccess = listener[name] !== fn; } catch (err) { freshPerAccess = false; }
          if (freshPerAccess) continue;
        }
        // Regular dispatch only suppresses a delivery already made *during
        // this dispatch*: e.g. the applyUserProperties call above assigned
        // applyGeneralProperties, whose accessor replay delivered this same
        // general payload (recorded by replay) to this same fn before the
        // outer loop reached general properties. An identical payload
        // recorded by an earlier dispatch does not suppress (regular
        // dispatches always deliver), hence the sequence guard.
        if (!consultDelivered) {
          if (deliveredMatchesSince(listener, name, effectiveFn, payload, dispatchStartSeq)) continue;
          // Fresh-bound getter: the replay above recorded under the fn
          // resolved *then*; this access resolved a different bound fn, so
          // the per-fn check misses it. The fn-agnostic watcher record from
          // this dispatch plus a fresh-per-access re-resolve identifies the
          // same method slot and suppresses the duplicate general payload.
          // A fallback wrapper is the same slot under its unwrapped fn.
          if (watcherReplayMatchesSince(listener, name, payload, dispatchStartSeq)) {
            const unwrapped = unwrapFallbackWrapper(fn);
            if (unwrapped && unwrapped !== fn) continue;
            let freshPerAccess = false;
            try { freshPerAccess = listener[name] !== fn; } catch (err) { freshPerAccess = false; }
            if (freshPerAccess) continue;
          }
        }
        // Generation recheck (round-43): a re-resolve above may have
        // dispatched a newer payload generation through a getter. Recapture
        // the fresh buffered payload instead of invoking the stale one
        // captured at this iteration's start; skip entirely when the fresh
        // payload already reached this fn through that nested dispatch.
        if (payloadGeneration(name) !== capturedGeneration) {
          const freshPayload =
            name === 'applyUserProperties' ? cachedProps : cachedGeneral;
          if (!freshPayload) continue;
          if (deliveredMatches(listener, name, effectiveFn, freshPayload)) continue;
          invocationPayload = freshPayload;
          deliveredPayload = freshPayload;
          capturedGeneration = payloadGeneration(name);
        }
        // Record the attempt BEFORE invoking the callback: a callback that
        // reentrantly reassigns the same listener/method triggers setter
        // replay synchronously, and that inner replay must see this attempt
        // (per-fn and fn-agnostic records, exact payload passed) instead of
        // duplicate-applying. On throw the catch below keeps/adds the
        // attempt records per the round-13 semantics there.
        // Generation recheck AFTER record/copy (round-44): recording
        // (fallback-wrapper identity reads) and `copyPayloadForDelivery`
        // (accessor payload reads) can run page getters that dispatch a
        // newer generation — after the round-43 recheck above. Recheck
        // before invoking, in a bounded loop: if the generation moved
        // during record/copy, recapture the fresh buffered payload and
        // record/copy that instead; skip entirely when the fresh
        // payload already reached this fn through the nested dispatch.
        let deliveryCopy;
        let skipDelivery = false;
        for (let attempt = 0; attempt < 8; attempt++) {
          const generationAtRecord = payloadGeneration(name);
          // Delivery sequence at record time (round-52): the post-copy
          // already-called recheck below keys off it to tell a nested
          // replay made *during this copy* (seq after this point) from
          // an earlier dispatch's delivery of the same payload (seq at
          // or before it, which must not suppress a regular dispatch).
          const seqAtRecord = deliverySeq;
          // In-flight attempt only (round-45): `called: false` until
          // the actual call below, so an attempt superseded by the
          // generation recheck (or skipped after the bounded loop)
          // never counts as delivered in `deliveredMatches`.
          recordDelivery(listener, name, effectiveFn, invocationPayload, false);
          // Also record the watcher-replay marker (shared dedupe): a getter
          // returning a fresh bound function per access defeats fn-identity
          // `deliveredMatches` in the watcher, and without this marker the
          // watcher would replay the same payload again on its next tick.
          // Recorded with the exact payload passed, like the per-fn record.
          recordWatcherReplay(listener, name, invocationPayload, false);
          deliveryCopy = copyPayloadForDelivery(invocationPayload);
          if (payloadGeneration(name) === generationAtRecord
              && (deliveredMatchesSince(listener, name, effectiveFn, invocationPayload, seqAtRecord)
                || watcherReplayMatchesSince(listener, name, invocationPayload, seqAtRecord))) {
            // Post-copy already-called recheck (round-52): the copy
            // above can run page getters that trigger a nested replay
            // of this same payload generation to this same fn (recorded
            // called, seq after `seqAtRecord`) without moving the
            // generation. Our own in-flight records are still
            // never-called here, so the called-only matchers see only
            // the nested delivery. It already invoked the fn — skip
            // this outer invocation instead of delivering twice. The
            // nested records stay called (they are the delivery); do
            // not unmark them.
            skipDelivery = true;
            break;
          }
          if (payloadGeneration(name) === generationAtRecord) {
            // Flip the in-flight attempt to called (round-45) and
            // recheck the generation AFTER marking (round-46):
            // marking reads the fallback-wrapper identity, which can
            // run a page getter that dispatches a newer generation.
            // On a move the fn was not yet invoked, so reset
            // `deliveryCalled` and fall through to the recapture
            // below instead of calling with the stale copy.
            deliveryCalled = true;
            // Delivery sequence before marking (round-54): the
            // post-marking already-called recheck below keys off it —
            // our own records carry seq at/before this point, so only
            // a nested delivery made *during* marking matches.
            const seqAtMark = deliverySeq;
            markDeliveryCalled(listener, name, effectiveFn, invocationPayload);
            markWatcherReplayCalled(listener, name, invocationPayload);
            // Listener-identity recheck after marking (round-48, as
            // in the watcher/accessor replays): marking can run a
            // page getter that reassigns the current listener (its
            // setter replay already delivered to the new listener)
            // without bumping this payload's generation — the
            // generation recheck alone would pass and invoke the
            // superseded listener's fn. Skip this delivery and
            // unmark the records (round-48): the fn was never
            // invoked, so a later return of this listener must not
            // read them as delivered.
            if (propertyListener !== listener) {
              deliveryCalled = false;
              markDeliveryCalled(listener, name, effectiveFn, invocationPayload, false);
              markWatcherReplayCalled(listener, name, invocationPayload, false);
              skipDelivery = true;
              break;
            }
            // Post-marking already-called recheck (round-54, as the
            // post-copy recheck above): marking runs page getters
            // (fallback-wrapper identity reads) that can trigger a
            // nested replay of this same payload generation to this
            // same fn (recorded called, seq after `seqAtMark`) without
            // moving the generation. It already invoked the fn —
            // skip this outer invocation instead of delivering twice.
            // The nested records stay called (they are the delivery);
            // do not unmark them.
            if (payloadGeneration(name) === generationAtRecord
                && (deliveredMatchesSince(listener, name, effectiveFn, invocationPayload, seqAtMark)
                  || watcherReplayMatchesSince(listener, name, invocationPayload, seqAtMark))) {
              skipDelivery = true;
              break;
            }
            if (payloadGeneration(name) === generationAtRecord) break;
            // Generation moved after marking (round-49): the fn was
            // never invoked with this stale payload, so roll the
            // just-flipped called records back to never-called before
            // recapturing the fresh generation below — leaving them
            // called would claim a delivery this fn never received
            // (and suppress the fresh replay that checks them).
            deliveryCalled = false;
            markDeliveryCalled(listener, name, effectiveFn, invocationPayload, false);
            markWatcherReplayCalled(listener, name, invocationPayload, false);
          }
          const freshPayload =
            name === 'applyUserProperties' ? cachedProps : cachedGeneral;
          // Generation recapture (round-54): also consult the
          // fn-agnostic watcher record (since `seqAtRecord`, as in
          // the post-copy recheck) — a nested dispatch during
          // record/copy/marking may have delivered the fresh payload
          // to a fresh-bound instance of this slot, which the per-fn
          // `deliveredMatches` above can never see.
          if (!freshPayload
              || deliveredMatches(listener, name, effectiveFn, freshPayload)
              || watcherReplayMatchesSince(listener, name, freshPayload, seqAtRecord)) {
            skipDelivery = true;
            break;
          }
          invocationPayload = freshPayload;
          deliveredPayload = freshPayload;
          capturedGeneration = payloadGeneration(name);
          if (attempt === 7) skipDelivery = true;
        }
        if (skipDelivery) continue;
        // Listener-identity recheck before invoking (round-48): the
        // last page-code-running step was marking inside the loop
        // above (rechecked there too); anything that switched the
        // current listener away from this dispatch's snapshot must
        // not be invoked now. Unmark as in the loop: never called.
        if (propertyListener !== listener) {
          if (deliveryCalled) {
            markDeliveryCalled(listener, name, effectiveFn, invocationPayload, false);
            markWatcherReplayCalled(listener, name, invocationPayload, false);
          }
          deliveryCalled = false;
          continue;
        }
        // Method-identity recheck before invoking (round-50, mirroring
        // the directory stale-handler recheck): marking/copy above can
        // run page getters that replace this method on the listener
        // since `fn` was captured — invoking the stale fn would deliver
        // to a handler no longer installed (the replacement receives
        // this payload via its own setter/watcher replay). A stable
        // replacement (or an unreadable re-read) aborts this delivery:
        // unmark the called records (never invoked) and continue, so a
        // later return of the captured fn still receives the payload.
        // A fresh-per-access getter is not a replacement (see
        // `methodIdentityStablyReplaced`) and proceeds with `fn`. The
        // re-reads can themselves switch the listener or dispatch a
        // newer generation, so both are rechecked last, as in the
        // directory reconcile's post-handler staleness recheck.
        const generationBeforeMethodRecheck = payloadGeneration(name);
        if (methodIdentityStablyReplaced(() => listener[name], fn)
            || propertyListener !== listener
            || payloadGeneration(name) !== generationBeforeMethodRecheck) {
          if (deliveryCalled) {
            markDeliveryCalled(listener, name, effectiveFn, invocationPayload, false);
            markWatcherReplayCalled(listener, name, invocationPayload, false);
          }
          deliveryCalled = false;
          continue;
        }
        // Actual call: the in-flight attempt was already flipped to
        // called inside the loop above, after the last generation
        // recheck (round-46), so reentrant replay during the callback
        // still dedupes against it.
        fn.call(listener, deliveryCopy);
      } catch (err) {
        // Mark the attempt per-fn (like accessor replay) as well as
        // fn-agnostically (per method name): a stable throwing fn must not
        // be retried with the same payload by watcher/setter replay, and a
        // throwing fresh-bound method is not retried every watcher tick.
        // Success records only the delta actually passed, but a throw also
        // records the merged buffered payload: watcher/setter replay checks
        // that identity, and retrying a throwing method with the buffered
        // payload would duplicate its partial init.
        // Only a function that actually existed (and was called) earns a
        // watcher record: a getter that threw before yielding any fn must
        // not mark this payload as attempted for the method.
        if (typeof fn !== 'function') {
          // The getter threw before yielding a fn: this dispatch landed
          // while unresolvable, so dirty-mark it like the non-function
          // branch above (round-37) — a later restore of the same fn
          // must still replay the missed payload.
          try { bumpUnresolvedMethod(listener, name); } catch (err) { /* best-effort */ }
        }
        // Only if actually called (round-45): a throw before
        // `fn.call` (resolve/record/copy) must not mark this payload
        // attempted — the in-flight records stay never-called and a
        // later replay can still deliver it.
        if (deliveryCalled && typeof fn === 'function') {
          const recordFn = typeof effectiveFn === 'function' ? effectiveFn : fn;
          recordDelivery(listener, name, recordFn, invocationPayload);
          if (deliveredPayload !== invocationPayload) recordDelivery(listener, name, recordFn, deliveredPayload);
          recordWatcherReplay(listener, name, invocationPayload);
          if (deliveredPayload !== invocationPayload) recordWatcherReplay(listener, name, deliveredPayload);
        }
        safeConsoleError('[TruongPaper WebBridge] ' + name + ' error:', err);
      }
    }
    // Switched-in listener (round-38): its initial paused+directory
    // state follows the buffered props replayed above (setter order),
    // guarded inside against a mid-dispatch listener replacement.
    if (switchedListener) deliverSwitchedListenerInitialState(listener);
  };
  // A page may assign the listener object first and attach `applyUserProperties`
  // (or `applyGeneralProperties`) to that existing object only later; assignment-
  // time replay alone would then never deliver the buffered payloads. Instrument
  // both methods with accessor properties so attaching a method later also
  // replays the corresponding buffered payload.
  // Tags marking our assignment-fallback wrappers (see the fallback in
  // `instrumentPropertyListener`). A wrapper captures the previous method
  // at install time; on re-instrumentation of a sealed listener (whose
  // accessor marker/wrappers survive a watcher stop) that captured value
  // can be an earlier wrapper of ours, and two such wrappers calling each
  // other's resolved current method mutually recurse. Tagged wrappers are
  // therefore always unwrapped to the first non-wrapper up the chain —
  // both when capturing `previous` and when resolving at call time.
  const FALLBACK_WRAPPER_MARK = '__truongpaperFallbackWrapper';
  const FALLBACK_WRAPPER_PREV = '__truongpaperFallbackPrev';
  const isFallbackWrapper = (fn) => {
    try { return typeof fn === 'function' && fn[FALLBACK_WRAPPER_MARK] === true; }
    catch (err) { return false; }
  };
  const unwrapFallbackWrapper = (fn) => {
    let current = fn;
    for (let hops = 0; hops < 32 && isFallbackWrapper(current); hops++) {
      let prev;
      try { prev = current[FALLBACK_WRAPPER_PREV]; } catch (err) { return undefined; }
      if (prev === current) return undefined;
      current = prev;
    }
    return current;
  };
  const tagFallbackWrapper = (wrapper, prev) => {
    try {
      Object.defineProperty(wrapper, FALLBACK_WRAPPER_MARK, { value: true, configurable: true });
    } catch (err) { try { wrapper[FALLBACK_WRAPPER_MARK] = true; } catch (e) { /* best-effort */ } }
    try {
      Object.defineProperty(wrapper, FALLBACK_WRAPPER_PREV, { value: prev, configurable: true });
    } catch (err) { try { wrapper[FALLBACK_WRAPPER_PREV] = prev; } catch (e) { /* best-effort */ } }
    return wrapper;
  };
  // The getter a plain read on this listener would invoke from the
  // prototype chain (first `name` descriptor up the chain wins, mirroring
  // [[Get]]): only an accessor descriptor there carries a getter. Consulted
  // live when a prototype setter pair stored a wrapped/bound method that
  // the corresponding prototype getter returns.
  const findPrototypeGetter = (listener, name) => {
    try {
      let proto = Object.getPrototypeOf(listener);
      // Capped walk (round-37): a Proxy `getPrototypeOf` trap can hand
      // back a fresh object forever; an unbounded walk would hang the
      // page (and every dispatch resolving through it) instead of
      // simply reporting "no getter found".
      for (let hops = 0; proto && hops < 32; hops++) {
        const desc = Object.getOwnPropertyDescriptor(proto, name);
        if (desc) return typeof desc.get === 'function' ? desc.get : undefined;
        proto = Object.getPrototypeOf(proto);
      }
    } catch (err) { /* exotic prototype chain: no getter to consult */ }
    return undefined;
  };
  // Resolve a listener method *now*, at call time: an own value set through
  // the accessor wins; otherwise walk the prototype chain (skipping the
  // listener itself, whose accessor would recurse) so a method replaced on a
  // prototype after instrumentation is seen, not the snapshot captured when
  // the accessor was installed.
  const resolveListenerMethodInner = (listener, name, own) => {
    // Live own-descriptor check on every resolve (no stale snapshot): a data
    // property installed/replaced after instrumentation wins as-is; a foreign
    // getter is called live; only *our* accessor defers to the own-value box
    // / prototype walk below. If our accessor was deleted, the stale box is
    // ignored and the prototype chain decides.
    let ownDesc;
    try {
      ownDesc = Object.getOwnPropertyDescriptor(listener, name);
    } catch (err) {
      // Unreadable own descriptor (round-43): UNKNOWN, not "no own
      // descriptor". Falling through to the prototype walk misclassifies
      // the hidden own method as the prototype's (delivering to the
      // wrong fn), so report unresolvable here; the plain-read dispatch
      // path still reaches whatever the object actually holds.
      return undefined;
    }
    if (ownDesc) {
      if ('value' in ownDesc) return unwrapFallbackWrapper(ownDesc.value);
      if (ownDesc.get && ownDesc.get !== own.getter) {
        try { return unwrapFallbackWrapper(ownDesc.get.call(listener)); }
        catch (err) { return undefined; }
      }
      // Bridge-owned requires BOTH halves of our accessor to still match:
      // a partial redefinition that kept our getter but replaced/removed
      // the setter (or vice versa) is not ours as a pair — assignments no
      // longer flow through our setter into the box, so the box is stale
      // and must not win. Such a descriptor falls through to the
      // prototype walk below (and is recaptured on re-instrumentation)
      // instead of being treated as bridge-owned on the getter alone.
      const bridgeOwned = !!own.getter
        && ownDesc.get === own.getter
        && ownDesc.set === own.setter;
      if (bridgeOwned) {
        // A value assigned through our setter (`own.hasOwn`) normally wins
        // over the original getter captured at instrumentation time: the
        // page's later assignment replaces the method the getter used to
        // return. Exception: when that assignment also ran through a
        // foreign setter (an own `own.sourceGetter` pair, or a prototype
        // getter/setter pair) that stored a wrapped/bound version readable
        // via the getter, the getter result is the method a plain read of
        // the property would now return, so dispatch must use it rather
        // than the raw boxed assignment. The prototype getter is consulted
        // only when a prototype setter existed AT ASSIGNMENT TIME (the
        // `hadPrototypeSetterAtAssignment` flag recorded by our setter):
        // without a setter then, the assignment never ran through a
        // foreign setter, so a prototype getter gained/present later must
        // not override the boxed value. The getter itself is looked up
        // live. A getter that yields no function (side-effect-only
        // setter) or throws keeps the boxed value, preserving delivery.
        if (own.hasOwn) {
          const effectiveGetter = own.sourceGetter ||
            (own.sourceSetterFromPrototype && own.hadPrototypeSetterAtAssignment
              ? findPrototypeGetter(listener, name) : undefined);
          if (effectiveGetter) {
            try {
              const fromGetter = unwrapFallbackWrapper(effectiveGetter.call(listener));
              if (typeof fromGetter === 'function' && fromGetter !== unwrapFallbackWrapper(own.value)) {
                return fromGetter;
              }
            } catch (err) { /* fall through to the boxed assignment below */ }
          }
          return unwrapFallbackWrapper(own.value);
        }
        // Our accessor replaced the listener's own getter: call that
        // original getter live on every resolve instead of the value it
        // returned at instrumentation time, so later dynamic results
        // (a getter over mutable state) are seen, not a frozen snapshot.
        if (own.sourceGetter) {
          try { return unwrapFallbackWrapper(own.sourceGetter.call(listener)); }
          catch (err) { return undefined; }
        }
      }
      if (!ownDesc.get) return undefined;
    }
    // Guarded walk (round-41), mirroring `findPrototypeGetter` /
    // `findPrototypeSetter` below: a throwing `getPrototypeOf` /
    // descriptor trap on a hostile Proxy must read as "no method",
    // never escape — escaping skipped the fallback-wrapper unwrap
    // at the callers, so the wrapper's target was never invoked.
    try {
      let proto = Object.getPrototypeOf(listener);
      // Capped walk (round-37): see `findPrototypeGetter` — a hostile
      // Proxy prototype chain must terminate as "unresolvable", not hang.
      for (let hops = 0; proto && hops < 32; hops++) {
        const desc = Object.getOwnPropertyDescriptor(proto, name);
        if (desc) {
          if ('value' in desc) return unwrapFallbackWrapper(desc.value);
          if (desc.get) {
            try { return unwrapFallbackWrapper(desc.get.call(listener)); }
            catch (err) { return undefined; }
          }
          return undefined;
        }
        proto = Object.getPrototypeOf(proto);
      }
    } catch (err) { /* exotic prototype chain: unresolvable */ }
    return undefined;
  };
  // Reentry-guarded resolve (round-43): the foreign-getter leg above calls
  // `ownDesc.get` directly, and a getter misclassified as foreign can be
  // our own `listenerGetter` — which itself calls back into this resolve
  // for the same listener+method box, recursing until the stack blows.
  // The per-box flag makes any reentrant resolve for the same box read as
  // unresolvable instead, so the outer resolve simply returns
  // `undefined` (the getter yielded no usable fn) rather than overflowing.
  const resolveListenerMethod = (listener, name, own) => {
    if (!own || typeof own !== 'object') {
      return resolveListenerMethodInner(listener, name, own);
    }
    if (own.__truongpaperResolving) return undefined;
    own.__truongpaperResolving = true;
    try {
      return resolveListenerMethodInner(listener, name, own);
    } finally {
      own.__truongpaperResolving = false;
    }
  };
  // The setter a plain assignment on this listener would invoke from the
  // prototype chain: the first `name` descriptor up the chain wins (mirrors
  // [[Set]]), and only an accessor descriptor there carries a setter worth
  // preserving. Used when instrumentation installs an own accessor that
  // would otherwise shadow a prototype setter-only (or getter+setter)
  // foreign setter and silently discard its side effects.
  const findPrototypeSetter = (listener, name) => {
    try {
      let proto = Object.getPrototypeOf(listener);
      // Capped walk (round-37): see `findPrototypeGetter`.
      for (let hops = 0; proto && hops < 32; hops++) {
        const desc = Object.getOwnPropertyDescriptor(proto, name);
        if (desc) return typeof desc.set === 'function' ? desc.set : undefined;
        proto = Object.getPrototypeOf(proto);
      }
    } catch (err) { /* exotic prototype chain: no setter to preserve */ }
    return undefined;
  };
  // The fn a fallback wrapper delivery should be recorded/checked under:
  // the resolved (unwrapped) method the wrapper forwards to, resolved live
  // through the listener's method box when available, else the wrapper's
  // captured previous fn. Non-wrapper fns pass through unchanged.
  const effectiveListenerFn = (listener, name, fn) => {
    if (!isFallbackWrapper(fn)) return fn;
    try {
      const boxes = listenerMethodOwn.get(listener);
      const own = boxes && boxes[name];
      if (own) {
        const resolved = unwrapFallbackWrapper(resolveListenerMethod(listener, name, own));
        if (typeof resolved === 'function') return resolved;
      }
    } catch (err) { /* fall through to the captured previous fn */ }
    const unwrapped = unwrapFallbackWrapper(fn);
    return typeof unwrapped === 'function' ? unwrapped : fn;
  };
  // --- Host-pause (`setPaused`) delivery (round-37) ---------------------
  // WE calls `wallpaperPropertyListener.setPaused(isPaused)` on host
  // pause/resume and once after load when starting paused. The playback
  // preload owns the freeze and notifies this bridge through the
  // `__truongpaper_host_paused_changed` hook installed below (called
  // after the playback handler accepts a toggle, plus — when this
  // preload runs without the playback preload — through a fallback
  // `__truongpaper_set_paused` installed only if the playback one is
  // absent). `setPaused` is instrumented like `apply*` (accessor +
  // watcher, see `instrumentPropertyListener`), so a late-attached or
  // replaced method replays the current paused state to the new fn.
  const resolveSetPausedFn = (listener) => {
    try {
      const boxes = listenerMethodOwn.get(listener);
      const own = boxes && boxes.setPaused;
      if (own) {
        // Descriptor-unreadable fallback (round-44): when the own
        // descriptor cannot be read at all, `resolveListenerMethod`
        // reports unresolvable (its UNKNOWN leg) even though a plain
        // read may still reach the real method (e.g. a Proxy whose
        // `getOwnPropertyDescriptor` trap throws but whose `get` trap
        // serves `setPaused`). Probe readability first: unreadable
        // skips the box resolve and falls through to the plain read
        // below instead of returning `undefined` outright. A readable
        // descriptor keeps the exact prior semantics (no second getter
        // invocation via the plain read when the resolve legitimately
        // found no function).
        let descriptorUnreadable = false;
        try { Object.getOwnPropertyDescriptor(listener, 'setPaused'); }
        catch (err) { descriptorUnreadable = true; }
        if (!descriptorUnreadable) {
          try {
            const resolved = resolveListenerMethod(listener, 'setPaused', own);
            return typeof resolved === 'function' ? resolved : undefined;
          } catch (err) { /* fall through to the plain read */ }
        }
      }
    } catch (err) { /* fall through to the plain read */ }
    try {
      const fn = listener.setPaused;
      return typeof fn === 'function' ? unwrapFallbackWrapper(fn) : undefined;
    } catch (err) { return undefined; }
  };
  // Deliver `value` to `listener.setPaused` (if any), deduped per pause
  // generation: a delivery already recorded for this fn at the current
  // `hostPausedGeneration` (by the sync/setter initial delivery or the
  // transition delivery, whichever ran first) is not repeated, while
  // the next pause period (generation bumped) delivers again. With
  // `force` false this is the initial-state delivery and is suppressed
  // entirely while unpaused (WE never calls `setPaused(false)` at
  // load). Guarded throughout: a throwing method/getter is recorded as
  // attempted and logged, never escaping into the host pause path.
  const deliverSetPausedValue = (listener, value, force) => {
    if (!listener || (typeof listener !== 'object' && typeof listener !== 'function')) return false;
    if (!value && !force) return false;
    // Bounded generation-recheck loop (round-45): resolving the
    // method (and the effective-fn / fresh-per-access re-resolves in
    // the dedupe check) runs page getters that can dispatch a pause
    // transition, bumping `hostPausedGeneration` and delivering the
    // fresh state reentrantly. `value` captured before the resolve
    // is then stale — delivering (and recording, stamped at the new
    // generation) it would resurrect the old state and poison the
    // new generation's dedupe. Recapture `hostPaused` and retry
    // (the retry's dedupe then suppresses when the nested
    // transition already delivered it); give up after 8 moves.
    for (let attempt = 0; attempt < 8; attempt++) {
      const generationAtResolve = payloadGeneration('setPaused');
      let fn;
      try { fn = resolveSetPausedFn(listener); } catch (err) { return false; }
      if (typeof fn !== 'function') return false;
      if (payloadGeneration('setPaused') !== generationAtResolve) {
        value = hostPaused;
        if (!value && !force) return false;
        if (attempt === 7) return false;
        continue;
      }
      let effectiveFn = fn;
      try { effectiveFn = effectiveListenerFn(listener, 'setPaused', fn); } catch (err) { effectiveFn = fn; }
      if (payloadGeneration('setPaused') !== generationAtResolve) {
        value = hostPaused;
        if (!value && !force) return false;
        if (attempt === 7) return false;
        continue;
      }
      try {
        const entries = deliveredEntries(listener, 'setPaused', effectiveFn);
        if (entries && entries.some((e) => e && !!e.called && e.payload === value && e.gen === hostPausedGeneration)) return false;
        // Fresh-per-access getter: the per-fn record above can never match
        // (a new bound fn every resolve), so also consult the fn-agnostic
        // watcher record — suppressing only when a re-resolve proves this
        // access really is a fresh identity (a stable replacement fn
        // must still receive this pause period's state).
        const rec = watcherReplayed.get(listener);
        const recorded = rec && rec.setPaused;
        if (Array.isArray(recorded) && recorded.some((e) =>
          e && !!e.called && e.payload === value && e.gen === hostPausedGeneration)) {
          let freshPerAccess = false;
          try { freshPerAccess = resolveSetPausedFn(listener) !== fn; } catch (err) { freshPerAccess = false; }
          if (freshPerAccess) return false;
        }
      } catch (err) { /* dedupe is best-effort */ }
      if (payloadGeneration('setPaused') !== generationAtResolve) {
        value = hostPaused;
        if (!value && !force) return false;
        if (attempt === 7) return false;
        continue;
      }
      // In-flight attempt only (round-56, mirroring the round-52
      // post-record recheck in `deliverProperties`): record
      // never-called first, so the post-record recheck below can tell
      // a nested delivery made *during* recording (called, seq after
      // `seqAtRecord`) from this attempt — recording called-by-default
      // here made the two indistinguishable, and a nested delivery
      // during the fallback-identity read was then duplicated by the
      // outer invoke below. Flipped to called at the marking step
      // further down, after the listener/generation rechecks.
      const seqAtRecord = deliverySeq;
      try { recordDelivery(listener, 'setPaused', effectiveFn, value, false); } catch (err) { /* best-effort */ }
      try { recordWatcherReplay(listener, 'setPaused', value, false); } catch (err) { /* best-effort */ }
      // Post-record already-delivered recheck (round-56, as in
      // `deliverProperties`): recording runs page getters
      // (fallback-wrapper identity reads, exotic listener/fn traps)
      // that can trigger a nested delivery of this same value at this
      // generation to this fn, recorded called with seq after
      // `seqAtRecord` without moving the generation. Our in-flight
      // records are still never-called, so the called-only matchers
      // see only the nested delivery. It already invoked the fn —
      // skip this outer invocation instead of delivering twice. The
      // nested records stay called (they are the delivery); our
      // never-called records stay as-is; unmark nothing.
      if (payloadGeneration('setPaused') === generationAtResolve
          && (deliveredMatchesSince(listener, 'setPaused', effectiveFn, value, seqAtRecord)
            || watcherReplayMatchesSince(listener, 'setPaused', value, seqAtRecord))) {
        return false;
      }
      // Listener-identity recheck after recording (round-48): the
      // records above can run page getters that reassign the current
      // listener (its sync/setter initial delivery already delivered
      // this pause state to the new listener) without bumping the
      // pause generation — invoking `listener` now would resurrect
      // the state on the superseded listener. Skip this delivery
      // and unmark the records just written (still never-called
      // in-flight records, round-56): the fn was never invoked, so a
      // later return of this listener must not read them as
      // delivered for this generation.
      if (propertyListener !== listener) {
        markDeliveryCalled(listener, 'setPaused', effectiveFn, value, false);
        markWatcherReplayCalled(listener, 'setPaused', value, false);
        return false;
      }
      // Recheck after recording (round-46): the records above can run
      // page getters (fallback-wrapper identity reads, exotic
      // listener/fn traps) that dispatch a newer pause generation —
      // the nested transition already delivered that fresh state, so
      // invoking with the now-stale `value` would resurrect the old
      // state. Recapture and retry in the bounded loop (its dedupe
      // suppresses when the fresh state already reached this fn).
      // Unmark the in-flight records first (round-50, mirroring the
      // round-49 generation-move rollback in `deliverProperties`):
      // this fn was never invoked with the stale `value`, so leaving
      // them marked would claim a delivery it never received (and
      // suppress the fresh replay that checks them at the new
      // generation).
      if (payloadGeneration('setPaused') !== generationAtResolve) {
        markDeliveryCalled(listener, 'setPaused', effectiveFn, value, false);
        markWatcherReplayCalled(listener, 'setPaused', value, false);
        value = hostPaused;
        if (!value && !force) return false;
        if (attempt === 7) return false;
        continue;
      }
      // Flip the in-flight attempt to called now (round-56, as in
      // `deliverProperties`): the listener/generation rechecks above
      // passed, so from here a reentrant replay during the callback
      // (or during the method-identity re-resolves below) dedupes
      // against this attempt. Marking reads the fallback-wrapper
      // identity, so it can itself run a page getter — hence the
      // post-marking recheck keyed on `seqAtMark` (captured before
      // marking, so our own flipped records, whose seq is at/before
      // it, never match): a nested delivery made *during* marking
      // already invoked the fn, so skip this outer invocation
      // instead of delivering twice, leaving the nested records
      // called (they are the delivery) and unmarking nothing. A
      // listener switch or generation move during marking is caught
      // by the rechecks after the method-identity recheck below,
      // which unmark as before.
      const seqAtMark = deliverySeq;
      markDeliveryCalled(listener, 'setPaused', effectiveFn, value);
      markWatcherReplayCalled(listener, 'setPaused', value);
      if (payloadGeneration('setPaused') === generationAtResolve
          && (deliveredMatchesSince(listener, 'setPaused', effectiveFn, value, seqAtMark)
            || watcherReplayMatchesSince(listener, 'setPaused', value, seqAtMark))) {
        return false;
      }
      // Method-identity recheck before invoking (round-50, mirroring
      // the directory stale-handler recheck and the apply delivery
      // above): recording above can run page getters that replace
      // `setPaused` since `fn` was resolved — invoking the stale fn
      // would resurrect the pause state on a superseded handler (the
      // replacement receives this generation via its setter/watcher
      // replay). A stable replacement aborts with the just-written
      // records unmarked (never invoked, so a later return of this
      // listener must not read them as delivered); a fresh-per-access
      // getter is not a replacement and proceeds with `fn`. The
      // re-resolves can themselves switch the listener or dispatch a
      // newer generation, so both are rechecked last and handled
      // exactly as the post-recording rechecks above.
      if (methodIdentityStablyReplaced(() => resolveSetPausedFn(listener), fn)) {
        markDeliveryCalled(listener, 'setPaused', effectiveFn, value, false);
        markWatcherReplayCalled(listener, 'setPaused', value, false);
        return false;
      }
      if (propertyListener !== listener) {
        markDeliveryCalled(listener, 'setPaused', effectiveFn, value, false);
        markWatcherReplayCalled(listener, 'setPaused', value, false);
        return false;
      }
      if (payloadGeneration('setPaused') !== generationAtResolve) {
        markDeliveryCalled(listener, 'setPaused', effectiveFn, value, false);
        markWatcherReplayCalled(listener, 'setPaused', value, false);
        value = hostPaused;
        if (!value && !force) return false;
        if (attempt === 7) return false;
        continue;
      }
      try {
        fn.call(listener, value);
      } catch (err) {
        try { recordDelivery(listener, 'setPaused', effectiveFn, value); } catch (e) { /* best-effort */ }
        try { recordWatcherReplay(listener, 'setPaused', value); } catch (e) { /* best-effort */ }
        safeConsoleError('[TruongPaper WebBridge] setPaused error:', err);
      }
      return true;
    }
    return false;
  };
  // Host pause/resume transition entry (playback hook + standalone
  // fallback below): update the tracked state (bumping the generation
  // only on a real change), sync a page-redefined listener first
  // (switch + instrument inside the sync; replay the buffered apply*
  // payloads to it here), then deliver the new state to the current
  // listener, then its directory snapshot when it just switched in
  // (props -> paused -> files, round-38). Repeated calls with the
  // same value are deduped by the per-generation record inside
  // `deliverSetPausedValue`.
  const handleHostPausedTransition = (next) => {
    let value = !!next;
    if (value !== hostPaused) {
      hostPaused = value;
      hostPausedGeneration += 1;
    }
    let switched = false;
    try { switched = syncPropertyListenerFromWindow(); } catch (err) { switched = false; }
    if (switched) {
      try { deliverProperties(cachedProps, cachedGeneral, true); } catch (err) { /* best-effort */ }
    }
    // Recapture after sync/replay (round-47): those steps run page
    // getters/callbacks that can dispatch a newer pause transition
    // (bumping `hostPausedGeneration` and delivering the fresh state
    // reentrantly). Delivering the entry-captured `value` then would
    // resurrect the old state under the new generation (the dedupe in
    // `deliverSetPausedValue` compares against the fresh recorded
    // value, so the stale one is not suppressed). The fresh
    // `hostPaused` is suppressed by that dedupe when the nested
    // transition already delivered it.
    value = hostPaused;
    const listener = propertyListener;
    if (!listener) return;
    try { deliverSetPausedValue(listener, value, true); } catch (err) { /* guarded inside; belt-and-braces */ }
    if (switched && propertyListener === listener) {
      try { deliverDirectorySnapshotToListener(listener); } catch (err) { /* best-effort */ }
    }
  };
  try {
    Object.defineProperty(window, '__truongpaper_host_paused_changed', {
      configurable: false, writable: false, enumerable: false,
      value: handleHostPausedTransition,
    });
  } catch (err) {
    try { window.__truongpaper_host_paused_changed = handleHostPausedTransition; } catch (e) { /* best-effort */ }
  }
  try {
    let existingPausedControl;
    try { existingPausedControl = window.__truongpaper_set_paused; } catch (err) { existingPausedControl = undefined; }
    if (typeof existingPausedControl !== 'function') {
      // Standalone preload (no playback preload installed its token-gated
      // control): accept `(paused)` or `(token, paused)` — the last
      // boolean argument wins, mirroring the host call shape.
      Object.defineProperty(window, '__truongpaper_set_paused', {
        configurable: true, writable: true, enumerable: false,
        value: function (...args) {
          let value;
          for (let i = args.length - 1; i >= 0; i--) {
            if (typeof args[i] === 'boolean') { value = args[i]; break; }
          }
          if (value === undefined) value = args[0];
          handleHostPausedTransition(value);
        },
      });
    }
  } catch (err) { /* best-effort: the playback hook above is the primary path */ }
  // --- Directory-files (`userDirectoryFiles*`) delivery (round-37) -----
  // For `fetchall` directory properties WE calls
  // `userDirectoryFilesAddedOrChanged(propertyName, changedFiles)` /
  // `userDirectoryFilesRemoved(propertyName, removedFiles)` with file
  // lists. There is no filesystem watcher on our side: the host serves
  // a snapshot (`window.__truongpaper_files_by_prop`, rebuilt on load
  // and on directory-property changes by the Rust bridge). This bridge
  // hooks that snapshot — an accessor on the window property whose
  // setter reconciles the new snapshot — and reconciles the same
  // snapshot to a listener on registration/switch, on directory-method
  // appearance (watcher below), and on random-file requests, so every
  // path that can observe a new snapshot delivers the diff exactly
  // once per listener (tracked per listener+property as a Set of the
  // files that listener has been told about).
  let directorySnapshotMap = new Map();
  let lastDirectorySource = undefined;
  let hasDirectorySource = false;
  const directoryDelivered = new WeakMap();
  // Last `userDirectoryFilesAddedOrChanged` fn reconciled per listener:
  // an appearance/replacement since the last reconcile forgets that
  // listener's delivered set (the new fn's list starts empty and must
  // receive the full snapshot), while the same fn returning after an
  // interlude reconciles differentially against its retained set.
  // `directoryAddedFnUnknown` is the sentinel stored as the recorded fn
  // after a throwing identity read (round-43): that record also keeps
  // the last known fn (`lastKnownFn`, round-44), and the next successful
  // read adopts WITHOUT clearing the delivered set only when it is
  // that same last-known fn — a stable replacement fn appearing while
  // the identity was unreadable clears the set, so the new fn receives
  // the full snapshot instead of having the old fn's deliveries
  // suppress them.
  const directoryAddedFnUnknown = {};
  // Bound-getter adoption sentinel (round-50): stored as the recorded
  // fn once a fresh-per-access (bound) Added handler has been adopted
  // for a listener, so that adoption — and only that first one —
  // clears the delivered set (see the identity check in
  // `deliverDirectorySnapshotToListener`). Later bound ticks keep the
  // sentinel and never re-clear (the set alone dedupes them).
  const directoryAddedFnBound = {};
  const directoryAddedFnByListener = new WeakMap();
  // A throwing read anywhere in this conversion is an UNKNOWN snapshot
  // and propagates (round-42): the old per-leg catches turned a hostile
  // source (throwing `ownKeys`/descriptor/getter/`getPrototypeOf`) into
  // an empty or partial map, which callers then reconciled as genuine —
  // spurious Removed deliveries for every known file and wiped delivered
  // sets. Callers already skip the reconcile on a throw (see
  // `snapshotFromLiveDirectorySource` and its callers, the assignment
  // handler, the random-file whole-handler guard), preserving the
  // delivered sets for the next readable snapshot. Only a genuinely
  // absent/non-object source is the empty snapshot here.
  const directoryMapFromSource = (source) => {
    const map = new Map();
    if (!source || typeof source !== 'object') return map;
    const keys = Object.getOwnPropertyNames(source);
    for (const key of keys) {
      const desc = Object.getOwnPropertyDescriptor(source, key);
      let value;
      if (desc && 'value' in desc) value = desc.value;
      else if (desc && desc.get) value = source[key];
      else continue;
      if (Array.isArray(value)) map.set(key, value.slice());
    }
    // A literal-arrived `__proto__` entry sets the prototype instead of
    // creating an own key (see the random-file snapshot read below).
    if (!map.has('__proto__')) {
      const proto = Object.getPrototypeOf(source);
      if (Array.isArray(proto)) map.set('__proto__', proto.slice());
    }
    return map;
  };
  const readFilesByPropSource = () => {
    // Deliberately UNGUARDED (round-41): a throwing getter is
    // UNKNOWN, and every caller already handles that — the watcher
    // start/tick catch below (`hasLastSource`/`sourceReadable`),
    // and `snapshotFromLiveDirectorySource`'s caller catching the
    // throw and returning before any reconcile. Swallowing the
    // throw into `undefined` here (the old shape) conflated a
    // transient getter failure with a genuine empty snapshot: the
    // reconcile then fired spurious Removed deliveries for every
    // known file and wiped the delivered sets. A genuine
    // `undefined` value still reads as the empty snapshot.
    return window.__truongpaper_files_by_prop;
  };
  const snapshotFromLiveDirectorySource = () => {
    // Stale-overwrite guard (round-52): capture the current snapshot
    // map as the token BEFORE reading/converting the source. Both
    // steps can run page code (a redefined source getter, accessor
    // values, proxy traps, a page `slice`) that assigns a newer
    // snapshot — its setter reconcile runs reentrantly and installs a
    // fresh `directorySnapshotMap`. If the token moved, this call's
    // map is stale: assigning it (and its source) would overwrite the
    // fresh snapshot, and this caller would then reconcile the stale
    // map (its token check passes against the map it just assigned,
    // losing the newer snapshot). Return the fresh map instead and
    // leave the fresh source/token state untouched; the nested
    // reconcile already delivered its diffs, so this caller's diff
    // against the fresh snapshot is a no-op.
    const token = directorySnapshotMap;
    const source = readFilesByPropSource();
    const map = directoryMapFromSource(source);
    if (directorySnapshotMap !== token) return directorySnapshotMap;
    lastDirectorySource = source;
    hasDirectorySource = true;
    directorySnapshotMap = map;
    return map;
  };
  // Returns whether the reconcile ran to completion (round-42): the
  // directory watcher advances its `last*` baselines only on `true`, so a
  // re-read throw (or a stale abort superseded by a newer reconcile) leaves
  // them unchanged for a retry instead of losing the pending change. Other
  // callers ignore the return.
  const deliverDirectorySnapshotToListener = (listener) => {
    if (!listener || (typeof listener !== 'object' && typeof listener !== 'function')) return false;
    let snapshot;
    try { snapshot = snapshotFromLiveDirectorySource(); } catch (err) { return false; }
    // Stale-reconcile guard (round-38, mirroring the identity rechecks
    // in the apply* watcher/replay): after any directory callback, a
    // listener switch (`propertyListener` moved on) or a newer snapshot
    // assignment (a fresh `directorySnapshotMap`, whose own reconcile
    // already ran reentrantly) aborts the rest of this stale pass
    // instead of delivering more diffs to the old listener from the
    // old snapshot.
    const reconciliationStale = () => propertyListener !== listener || directorySnapshotMap !== snapshot;
    let delivered;
    try {
      delivered = directoryDelivered.get(listener);
      if (!delivered) {
        delivered = new Map();
        directoryDelivered.set(listener, delivered);
      }
    } catch (err) { return false; }
    // Added-handler identity check (see `directoryAddedFnByListener`):
    // a stable fn that appeared or replaced the previously reconciled
    // one forgets the delivered set below; a fresh-per-access getter
    // (re-resolve differs) resets only on its first adoption
    // (round-50, clearing delivered-known marks — see below), after
    // which its set alone dedupes.
    try {
      let addedFnNow;
      // A throwing getter is UNKNOWN, not "no handler" (round-38), and
      // recording `undefined` for it would make the next successful read
      // look like a handler replacement, clearing the delivered set and
      // re-delivering the full snapshot the same fn already received.
      // Round-43: store the unknown sentinel (`directoryAddedFnUnknown`)
      // for a throwing read, keeping the last known fn alongside it
      // (round-44); the next successful read then adopts WITHOUT
      // clearing the delivered set only when it is that same fn
      // (below), so files this listener was already told about are
      // never re-delivered just because the handler was transiently
      // unreadable — while a stable replacement clears the set. Only a
      // genuine non-function read records `undefined` below.
      let addedFnKnown = false;
      try {
        const fn = listener.userDirectoryFilesAddedOrChanged;
        addedFnNow = typeof fn === 'function' ? fn : undefined;
        addedFnKnown = true;
      } catch (err) {
        addedFnKnown = false;
        try {
          // Preserve the last known fn alongside the sentinel
          // (round-44): overwriting the record with the sentinel alone
          // forgot which fn the delivered set belongs to, so a stable
          // replacement appearing during the unreadable window was
          // adopted without clearing and never received the snapshot.
          // An already-sentinel record keeps its earlier `lastKnownFn`.
          const prior = directoryAddedFnByListener.get(listener);
          const lastKnownFn = prior
            ? (prior.fn === directoryAddedFnUnknown ? prior.lastKnownFn : prior.fn)
            : undefined;
          // Preserve an earlier bound-getter adoption alongside the
          // sentinel (round-50): a bound handler returning after a
          // throwing-read interlude is the SAME slot already adopted,
          // so its next adoption below must not re-clear (and
          // re-deliver) the set it already received.
          const boundAdopted = !!prior
            && (prior.fn === directoryAddedFnBound || !!prior.boundAdopted);
          // Staleness recheck before recording (round-55): the
          // throwing read above ran page code (the getter's own
          // throw path) that can switch the listener or assign a
          // newer snapshot, whose reconcile already adopted/recorded
          // state for this pass — recording the unknown sentinel now
          // would clobber that fresh record. Abort this stale pass
          // (the nested reconcile already delivered its diffs).
          if (reconciliationStale()) return false;
          directoryAddedFnByListener.set(listener, {
            fn: directoryAddedFnUnknown, lastKnownFn, boundAdopted,
          });
        } catch (e) { /* best-effort */ }
      }
      if (addedFnKnown && typeof addedFnNow === 'function') {
        let freshPerAccess = false;
        let reresolveKnown = true;
        try {
          const again = listener.userDirectoryFilesAddedOrChanged;
          freshPerAccess = again !== addedFnNow;
        } catch (err) { reresolveKnown = false; }
        if (reresolveKnown && !freshPerAccess) {
          const recorded = directoryAddedFnByListener.get(listener);
          const adoptedFromUnknown =
            !!recorded && recorded.fn === directoryAddedFnUnknown;
          // Adopted-from-unknown clears unless the fn is the very one
          // recorded before the throw (round-44): same fn returning
          // keeps its delivered set (no re-delivery); a different
          // stable fn clears it so the replacement receives the full
          // snapshot. With no last-known fn at all, any fn differs
          // from `undefined` and clears, as a first appearance would.
          const clearDelivered = adoptedFromUnknown
            ? recorded.lastKnownFn !== addedFnNow
            : (!recorded || recorded.fn !== addedFnNow);
          // Staleness recheck before clear/record (round-55): the
          // reads above (first resolve + re-resolve) ran page getters
          // that can switch the listener or assign a newer snapshot,
          // whose own reconcile already cleared/delivered/recorded
          // for the fresh state. Clearing this pass's delivered set
          // now would wipe the nested marks (re-delivering them next
          // pass), and recording `addedFnNow` would clobber the fresh
          // adoption. Abort the stale pass before either mutation.
          if (reconciliationStale()) return false;
          if (clearDelivered) delivered.clear();
          // Staleness recheck AFTER the clear (round-56): `clear()`
          // itself can run page code (a replaced Map primitive),
          // which can switch the listener or assign a newer snapshot
          // whose reconcile already adopted state — recording
          // `addedFnNow` now would clobber that fresh adoption.
          // Abort the stale pass before recording (the nested
          // reconcile already delivered its diffs).
          if (reconciliationStale()) return false;
          directoryAddedFnByListener.set(listener, { fn: addedFnNow });
        } else if (reresolveKnown && freshPerAccess) {
          // Bound-getter first adoption (round-50): a fresh-per-access
          // handler can never be recorded by identity, so this branch
          // used to skip adoption entirely — and the delivered-known
          // marks added while no Added handler existed (the
          // `deliveredAdded === false` leg below, which marks files
          // known so a later removal reconciles) then suppressed the
          // new bound handler's first Added delivery forever. Clear
          // those marks on the FIRST bound adoption only (no record,
          // a genuine non-function record, a stable-fn record, or an
          // adopted-from-unknown record without a bound adoption),
          // so the bound handler receives the full snapshot like a
          // stable first appearance; record the bound sentinel so
          // later bound ticks (which re-resolve to a new identity
          // every time) never re-clear the set they just delivered
          // into. A genuine non-function reconcile in between resets
          // the record to `undefined` below, so a bound handler
          // reappearing after a real absence clears again, exactly
          // as a stable fn would.
          const recorded = directoryAddedFnByListener.get(listener);
          const alreadyBoundAdopted = !!recorded
            && (recorded.fn === directoryAddedFnBound || !!recorded.boundAdopted);
          // Staleness recheck before clear/record (round-55, twin of
          // the stable branch above): the resolve/re-resolve reads
          // ran page getters that can switch the listener or assign
          // a newer snapshot whose reconcile already ran — clearing
          // the delivered-known marks or recording the bound adoption
          // now would clobber that fresh state. Abort stale.
          if (reconciliationStale()) return false;
          if (!alreadyBoundAdopted) delivered.clear();
          // Staleness recheck AFTER the clear (round-56, twin of the
          // stable branch above): `clear()` can run page code (a
          // replaced Map primitive) that switches the
          // listener/snapshot, whose reconcile already recorded its
          // own adoption — recording the bound adoption now would
          // clobber it. Abort the stale pass before recording.
          if (reconciliationStale()) return false;
          directoryAddedFnByListener.set(listener, {
            fn: directoryAddedFnBound, boundAdopted: true,
          });
        }
      } else if (addedFnKnown) {
        // Staleness recheck before recording (round-55, twin above):
        // the read that found no handler ran a page getter that can
        // switch the listener/snapshot, whose reconcile already
        // recorded its own adoption — a stale `undefined` record here
        // would clobber it (forcing a spurious clear+replay later).
        if (reconciliationStale()) return false;
        directoryAddedFnByListener.set(listener, { fn: undefined });
      }
    } catch (err) { /* best-effort */ }
    // Tri-state return (round-42): `true` = handler found and invoked
    // (files recorded below, even if the callback itself throws);
    // `false` = handler genuinely missing/non-function (the Added
    // caller marks the files known so a later removal reconciles);
    // `null` = the handler getter THREW, which is unknown, not missing —
    // the caller must not mark the files known on `null`, or a handler
    // that appears later would never receive them as Added (the identity
    // reset only fires on a recorded-fn change, and a throw records
    // none — see the identity check above).
    const deliverFiles = (name, propertyName, files) => {
      if (!files.length) return false;
      let fn;
      try { fn = listener[name]; } catch (err) { return null; }
      if (typeof fn !== 'function') return false;
      let set = delivered.get(propertyName);
      if (!set) {
        set = new Set();
        delivered.set(propertyName, set);
      }
      // Recorded-fn consistency before invoking (round-52): the identity
      // check at the top of this reconcile recorded the Added fn it
      // adopted (`directoryAddedFnByListener`). Page code since then (a
      // Removed callback, a hostile snapshot array) may have replaced
      // that handler: `fn` captured above is then a NEW fn, but `files`
      // is only the diff against the OLD fn's delivered set and the
      // record still names the old fn — delivering the diff to the new
      // fn would credit the old fn's set with files the new fn never
      // saw (and leave it missing the pre-existing ones), while the
      // stale record makes a later identity check clear+replay. Deliver
      // to the re-resolved fn as a replacement instead: forget every
      // delivered set (in place, so the caller's per-property set refs
      // stay live and later properties recompute as full), expand this
      // delivery to the property's full snapshot (mirroring the Added
      // computation below: holes/null skipped, deduped), and update the
      // recorded fn to the fn actually invoked (applied only after the
      // rechecks below pass — an aborted delivery must not adopt it).
      // The forget itself runs BEFORE the final handler / post-copy /
      // staleness rechecks below (round-55; round-53 deferred it until
      // after them): the clear/add steps can themselves run page code
      // (a replaced `Set` primitive), and as the last step before
      // invocation a switch made during the clear went unchecked —
      // the stale full-snapshot delivery then invoked anyway. Moved
      // before the rechecks, any such switch is caught by them and
      // aborts with the record undone, and the snapshot below
      // (`deliveredSnapshot`, round-53) lets that undo restore ALL
      // delivered sets (not only this property's) to their pre-record
      // state — the record-before-invoke mutation and the clear may
      // already have changed them by the time a recheck aborts. Only
      // the recorded-fn adoption stays deferred until after the
      // rechecks (an aborted delivery must not adopt the new fn).
      // A bound-getter adoption (sentinel/`boundAdopted`) is the same
      // slot, not a replacement; a fresh-per-access re-read likewise
      // proves no stable replacement, so the diff proceeds unchanged.
      // The unknown-sentinel record resolves to its `lastKnownFn`
      // (round-44); a `undefined` record is a first appearance.
      let effectiveFiles = files;
      let pendingRecordedFn;
      // Replacement forget (see above): set only when the replacement
      // branch below fires; applied before the final rechecks
      // (round-55), with the snapshot undo covering an abort.
      let pendingReplacementClear = false;
      // Snapshot of every delivered set taken when the replacement
      // branch fires (before the record-before-invoke mutation), so an
      // aborted delivery's undo can restore all sets, not only this
      // property's (round-53).
      let deliveredSnapshot = null;
      if (name === 'userDirectoryFilesAddedOrChanged') {
        let recorded;
        try { recorded = directoryAddedFnByListener.get(listener); } catch (err) { recorded = undefined; }
        const boundAdopted = !!recorded
          && (recorded.fn === directoryAddedFnBound || !!recorded.boundAdopted);
        if (!boundAdopted && recorded) {
          const recordedFn = recorded.fn === directoryAddedFnUnknown
            ? recorded.lastKnownFn : recorded.fn;
          if (recordedFn !== fn) {
            let stableFn = false;
            try { stableFn = listener[name] === fn; } catch (err) { stableFn = false; }
            if (stableFn) {
              const fullFiles = [];
              const seenFull = new Set();
              const snapshotFiles = snapshot.get(propertyName) ?? [];
              for (let i = 0; i < snapshotFiles.length; i++) {
                if (!(i in snapshotFiles)) continue;
                const file = snapshotFiles[i];
                if (file === null || file === undefined || seenFull.has(file)) continue;
                seenFull.add(file);
                fullFiles.push(file);
              }
              if (fullFiles.length) {
                // Snapshot every delivered set for the undo below: the
                // clear is applied before the final rechecks
                // (round-55, see the note above), so an aborted
                // delivery restores every set from this snapshot
                // instead of leaving them wiped.
                try {
                  deliveredSnapshot = new Map();
                  for (const [existingProperty, existingSet] of delivered) {
                    deliveredSnapshot.set(existingProperty, new Set(existingSet));
                  }
                } catch (err) { deliveredSnapshot = null; }
                pendingReplacementClear = true;
                effectiveFiles = fullFiles;
                pendingRecordedFn = fn;
              }
            }
          }
        }
      }
      // Record before invoking (like the apply* paths): a reentrant
      // snapshot assignment / registration during the callback must
      // not re-deliver the same diff.
      if (name === 'userDirectoryFilesAddedOrChanged') {
        for (const file of effectiveFiles) set.add(file);
      } else {
        for (const file of effectiveFiles) set.delete(file);
      }
      const undoRecord = () => {
        if (deliveredSnapshot) {
          // Replacement delivery aborted (round-53): restore EVERY
          // delivered set from the snapshot taken before the record
          // (in place, so the caller's per-property set refs stay live;
          // a set the snapshot holds but `delivered` no longer does is
          // recreated). Union restore (round-54): MERGE the snapshot
          // into the current sets instead of replacing them — a nested
          // reconcile during a recheck may already have delivered
          // files to this listener (its Added marks are in the current
          // sets), and the old clear-to-snapshot restore wiped those
          // marks, so the next pass re-delivered the nested files a
          // second time. Sets created since the snapshot (by that
          // nested reconcile) are left alone — they are not this
          // delivery's to undo. This delivery's own record is still
          // rolled back: the files it added to THIS property's set
          // (the full snapshot, above) that were not already in the
          // snapshot are removed again, so the aborted replacement
          // delivery leaves no delivered mark on files its fn never
          // received.
          try {
            for (const [existingProperty, snapshotSet] of deliveredSnapshot) {
              let existingSet = delivered.get(existingProperty);
              if (!existingSet) {
                existingSet = new Set(snapshotSet);
                delivered.set(existingProperty, existingSet);
              } else {
                for (const file of snapshotSet) existingSet.add(file);
              }
              if (existingProperty === propertyName) {
                for (const file of effectiveFiles) {
                  if (!snapshotSet.has(file)) existingSet.delete(file);
                }
              }
            }
          } catch (err) { /* best-effort restore */ }
          return;
        }
        if (name === 'userDirectoryFilesAddedOrChanged') {
          for (const file of effectiveFiles) set.delete(file);
        } else {
          for (const file of effectiveFiles) set.add(file);
        }
      };
      // Replacement forget before the final rechecks (round-55, see
      // the round-52 note above): forget every delivered set (in
      // place) and re-add this delivery's full snapshot to this
      // property's set (the record-before-invoke above added it
      // already; the clear wipes it along with the rest). An abort in
      // any recheck below restores every set from `deliveredSnapshot`
      // via `undoRecord` — now defined above this clear — so no
      // delivered mark is lost, while a listener/snapshot switch or
      // handler replacement made BY the clear/add steps themselves
      // (a replaced `Set` primitive) is caught by the rechecks below
      // instead of reaching invocation unchecked.
      if (pendingReplacementClear) {
        try {
          for (const existingSet of delivered.values()) existingSet.clear();
          for (const file of effectiveFiles) set.add(file);
        } catch (err) { /* best-effort, as above */ }
      }
      // Stale-handler recheck before invoking (round-44): re-read the
      // handler after recording — record-time page code (a replaced
      // `Set` primitive, a hostile `files` array) may have swapped the
      // handler since `fn` was captured above, and invoking the stale
      // fn would deliver this diff to a handler that is no longer
      // installed. A stable replacement (two further reads agree on a
      // different fn) aborts this delivery: the record is undone and
      // `null` (unknown/abort, caller retries the reconcile) or
      // `false` (handler now genuinely gone) is returned. A
      // fresh-per-access getter (every read a new bound identity)
      // is NOT a replacement — any bound instance is the same method
      // slot — so delivery proceeds with the captured fn.
      let currentFn;
      try { currentFn = listener[name]; } catch (err) { undoRecord(); return null; }
      if (currentFn !== fn) {
        let checkFn;
        let checkKnown = true;
        try { checkFn = listener[name]; } catch (err) { checkKnown = false; }
        if (!checkKnown) { undoRecord(); return null; }
        if (checkFn === currentFn) {
          undoRecord();
          return typeof currentFn === 'function' ? null : false;
        }
      }
      // Reconcile-staleness recheck after the handler re-read
      // (round-47): that re-read's getter can switch the listener or
      // assign a newer snapshot (whose own reconcile already delivered
      // the current diff) before returning — the handler identity
      // checks above still pass, but invoking now would deliver this
      // stale snapshot's diff to the superseded pass. Checked after
      // the `files.slice()` copy below too (and again after the
      // post-copy handler recheck, round-52, as the last step before
      // invocation). Undo the pre-invoke record and return
      // `null` (unknown/abort): the caller aborts this reconcile and
      // the next pass re-derives the diff against the undo-restored
      // delivered set.
      const fileCopy = effectiveFiles.slice();
      // Handler recheck after the copy (round-52): `slice()` is the last
      // page-code-running step before invocation (a hostile array/copy
      // can swap the handler), and the round-44 recheck above predates
      // it — invoking now could deliver to a handler no longer
      // installed. Re-resolve here with the same stable-replacement
      // rule: a stable different fn (or a throwing re-read) aborts with
      // the record undone (`null`, or `false` when the handler is now
      // genuinely gone); a fresh-per-access getter proceeds with the
      // captured fn. The reconcile-staleness check then runs LAST,
      // covering listener/snapshot switches made by these re-reads.
      let currentFnAfterCopy;
      try { currentFnAfterCopy = listener[name]; } catch (err) { undoRecord(); return null; }
      if (currentFnAfterCopy !== fn) {
        let checkFnAfterCopy;
        let checkKnownAfterCopy = true;
        try { checkFnAfterCopy = listener[name]; } catch (err) { checkKnownAfterCopy = false; }
        if (!checkKnownAfterCopy) { undoRecord(); return null; }
        if (checkFnAfterCopy === currentFnAfterCopy) {
          undoRecord();
          return typeof currentFnAfterCopy === 'function' ? null : false;
        }
      }
      // Removed-leg Added-handler replacement recheck after the
      // reads above (round-55): the callers' round-53 check
      // (`addedHandlerStablyReplaced`, below) ran BEFORE this
      // delivery's own reads — the Removed handler read at entry,
      // the record mutations, the `slice()` copy and the handler
      // re-reads above can each run page code that stably replaces
      // the Added handler since that check. The Removed diff is
      // still computed against the OLD Added fn's delivered set, so
      // delivering it now would notify a replacement Added fn of
      // removals it never received Added for (its full-snapshot
      // replacement delivery supersedes any Removed). Abort with
      // the record undone (`null`: the caller aborts this reconcile
      // and the retry's identity check adopts the new fn). Placed
      // before the staleness check so that check still runs LAST,
      // covering listener/snapshot switches made by THIS recheck's
      // own reads. (`addedHandlerStablyReplaced` is defined below,
      // before any `deliverFiles` call runs.)
      if (name === 'userDirectoryFilesRemoved' && addedHandlerStablyReplaced()) {
        undoRecord();
        return null;
      }
      if (reconciliationStale()) { undoRecord(); return null; }
      // Delivering to a new Added fn (above): update its record now —
      // after every recheck, immediately before invocation (no page
      // code runs between), so a reentrant reconcile during the
      // callback sees the recipient the record names instead of
      // clearing+replaying the set this delivery just recorded. The
      // delivered-set forget itself already ran before the rechecks
      // (round-55, above); every abort above restored the snapshot.
      if (pendingRecordedFn) {
        try {
          directoryAddedFnByListener.set(listener, { fn: pendingRecordedFn });
        } catch (err) { /* best-effort, as above */ }
      }
      try {
        fn.call(listener, propertyName, fileCopy);
      } catch (err) {
        safeConsoleError('[TruongPaper WebBridge] ' + name + ' error:', err);
      }
      return true;
    };
    // Recorded-Added-fn replacement check for the Removed legs below
    // (round-53): the reconcile's identity check adopted the Added fn
    // the delivered sets belong to (`directoryAddedFnByListener`), but
    // page code since then (a hostile snapshot array/iterator, a
    // Removed callback for an earlier property) may have stably
    // replaced that handler. The Removed diff is computed against the
    // OLD fn's delivered set, so delivering it would notify the
    // listener of removals of files the new Added fn never received —
    // its full-snapshot replacement delivery (in `deliverFiles` above)
    // supersedes any Removed for those files. Mirrors that branch's
    // rule exactly: a bound-getter adoption is the same slot, the
    // unknown sentinel resolves to its `lastKnownFn`, a throwing or
    // fresh-per-access re-read proves no stable replacement, and a
    // non-function read is a disappearance (the Removed leg still
    // owes the listener its removals), not a replacement.
    const addedHandlerStablyReplaced = () => {
      let recorded;
      try { recorded = directoryAddedFnByListener.get(listener); } catch (err) { return false; }
      if (!recorded) return false;
      if (recorded.fn === directoryAddedFnBound || !!recorded.boundAdopted) return false;
      const recordedFn = recorded.fn === directoryAddedFnUnknown
        ? recorded.lastKnownFn : recorded.fn;
      let currentFn;
      try { currentFn = listener.userDirectoryFilesAddedOrChanged; } catch (err) { return false; }
      if (typeof currentFn !== 'function' || currentFn === recordedFn) return false;
      try { return listener.userDirectoryFilesAddedOrChanged === currentFn; } catch (err) { return false; }
    };
    for (const [propertyName, files] of snapshot) {
      if (reconciliationStale()) return false;
      let set = delivered.get(propertyName);
      if (!set) {
        set = new Set();
        delivered.set(propertyName, set);
      }
      const snapshotSet = new Set(files);
      const removed = [];
      for (const file of [...set]) {
        if (!snapshotSet.has(file)) removed.push(file);
      }
      if (removed.length && addedHandlerStablyReplaced()) {
        // The Added handler was stably replaced since the identity
        // check adopted the fn these delivered sets belong to
        // (round-53, see `addedHandlerStablyReplaced`): skip the
        // Removed leg — the new fn never received `removed`, and the
        // Added leg below delivers it the full snapshot as a
        // replacement (forgetting every delivered set). Forget this
        // property's set now (in place) so the Added computation
        // below recomputes as the full snapshot even when the
        // snapshot for this property is empty (where no Added call
        // would fire to forget it). A stale pass aborts first,
        // leaving every set untouched for the retry.
        if (reconciliationStale()) return false;
        set.clear();
      } else if (removed.length) {
        const removedResult = deliverFiles('userDirectoryFilesRemoved', propertyName, removed);
        // A `null` here is a THROWING Removed getter: UNKNOWN, not
        // "delivered" and not "no handler" (round-43). Abort the whole
        // reconcile with `false` so the directory watcher advances none
        // of its baselines and the next readable tick retries the
        // removal instead of losing it.
        if (removedResult === null) return false;
        if (reconciliationStale()) return false;
      }
      const added = [];
      const seenLocal = new Set();
      // Index loop skipping holes (round-45): `for…of` yields
      // `undefined` for a sparse hole, which would be delivered as
      // an added "file" (and tracked in the delivered set). A hole
      // is not a file — skip it, mirroring the random-pick loop.
      for (let i = 0; i < files.length; i++) {
        if (!(i in files)) continue;
        const file = files[i];
        // Skip null/undefined elements (round-46): an explicit
        // null/undefined entry is not a file (a hole is skipped
        // above; an explicit undefined/null reads back the same as
        // a pick miss in the random-file path) — delivering it as an
        // Added "file" (and tracking it in the delivered set) would
        // send a bogus removal for it later.
        if (file === null || file === undefined) continue;
        if (!set.has(file) && !seenLocal.has(file)) {
          seenLocal.add(file);
          added.push(file);
        }
      }
      const deliveredAdded = added.length
        ? deliverFiles('userDirectoryFilesAddedOrChanged', propertyName, added)
        : true;
      // Re-check after the Added callback (round-38): a callback that
      // switched the listener or assigned a newer snapshot already had
      // its own reconcile deliver the current diff — abort this stale
      // pass instead of falling through to more properties.
      if (reconciliationStale()) return false;
      // A `null` Added result is a throwing getter: UNKNOWN (round-43).
      // Abort with `false` (watcher advances nothing, next readable tick
      // retries) instead of merely not marking the files known — the
      // files were not delivered, so this reconcile did not complete.
      if (deliveredAdded === null) return false;
      if (added.length && deliveredAdded === false) {
        // No Added handler (genuinely missing — `deliverFiles` returns
        // `false` only for that; a throwing getter returns `null` and
        // must NOT mark the files known, round-42): still track the
        // files as known for this listener, so a later snapshot
        // removal reconciles to its Removed handler (WE reports
        // removals for the directory's files, not only for files this
        // listener was previously Added-notified about). A handler
        // appearing later resets the set in the identity check above
        // and receives the full snapshot then.
        for (const file of added) set.add(file);
      }
      if (!set.size) delivered.delete(propertyName);
    }
    // Properties gone from the snapshot entirely: everything the
    // listener was told about for them has been removed.
    for (const propertyName of [...delivered.keys()]) {
      if (reconciliationStale()) return false;
      if (snapshot.has(propertyName)) continue;
      const set = delivered.get(propertyName);
      if (set && set.size) {
        if (addedHandlerStablyReplaced()) {
          // Twin of the per-property check above (round-53): the new
          // Added fn never received this gone property's files, so no
          // Removed is owed for them — forget the entry instead (a
          // stale pass aborts first, leaving the sets for the retry).
          if (reconciliationStale()) return false;
          delivered.delete(propertyName);
          continue;
        }
        const removedResult = deliverFiles('userDirectoryFilesRemoved', propertyName, [...set]);
        // Throwing Removed getter = UNKNOWN (round-43, twin of the
        // per-property site above): return `false` before the entry
        // cleanup below so the delivered set (and the watcher's
        // baselines) survive for the retry.
        if (removedResult === null) return false;
        if (reconciliationStale()) return false;
      }
      if (!set || !set.size) delivered.delete(propertyName);
    }
    return true;
  };
  const handleDirectorySnapshotAssignment = (value) => {
    // Stale-token guard (round-54, mirroring
    // `snapshotFromLiveDirectorySource`): capture the current snapshot
    // map BEFORE converting `value` — the conversion runs page code
    // (accessor values, proxy traps, a page `slice`) that can assign a
    // newer snapshot, whose setter reconcile runs reentrantly and
    // installs a fresh `directorySnapshotMap` (delivering its diffs).
    // If the token moved, this call's map/source are stale: assigning
    // them would overwrite the fresh snapshot (and the reconcile below
    // would then run against the regressed cache), so bail out
    // entirely — the nested assignment already synced and delivered.
    const directoryToken = directorySnapshotMap;
    try {
      const map = directoryMapFromSource(value);
      if (directorySnapshotMap !== directoryToken) return;
      directorySnapshotMap = map;
      lastDirectorySource = value;
      hasDirectorySource = true;
    } catch (err) { /* reconcile below recomputes from the live read */ }
    let switched = false;
    try { switched = syncPropertyListenerFromWindow(); } catch (err) { switched = false; }
    if (switched) {
      try { deliverProperties(cachedProps, cachedGeneral, true); } catch (err) { /* best-effort */ }
      // Initial paused (and directory) for the switched-in listener,
      // after its props and before the reconcile below (round-38).
      deliverSwitchedListenerInitialState(propertyListener);
    }
    try {
      if (propertyListener) deliverDirectorySnapshotToListener(propertyListener);
    } catch (err) { /* best-effort */ }
  };
  // One watcher per listener for the two directory methods (mirrors the
  // apply* watcher): a method appearing/replaced after registration —
  // by plain assignment, prototype change, or fallback overwrite —
  // reconciles the current snapshot to the new fn; a snapshot source
  // identity change bypassing the accessor below (data-property
  // redefinition) is picked up here too. Syncs the window listener at
  // each tick like the apply* watcher (round-37, item 1).
  const startDirectoryWatcher = (listener) => {
    if (!listener || (typeof listener !== 'object' && typeof listener !== 'function')) return;
    try { if (directoryWatcherStops.has(listener)) return; } catch (err) { /* fall through */ }
    // A throwing handler getter resolves to a sentinel UNKNOWN
    // (round-42), never `undefined`: conflating a transient throw with a
    // genuinely absent handler advanced the `last*` baselines to
    // `undefined` and lost the pending change (or reconciled against a
    // handler that was never readable). Ticks seeing the sentinel skip
    // entirely and advance nothing, so the next readable tick retries.
    const directoryFnUnknown = {};
    const resolveDirectoryFn = (name) => {
      try {
        const fn = listener[name];
        return typeof fn === 'function' ? fn : undefined;
      } catch (err) { return directoryFnUnknown; }
    };
    // Baselines are captured ONLY after the first successful
    // reconcile (round-49): eagerly capturing the handler/source
    // identities at watcher start (the old shape) made the first tick
    // see "nothing changed" and skip — relying on the registration-time
    // reconcile (the `wallpaperPropertyListener` setter's
    // `deliverDirectorySnapshotToListener`) having already delivered.
    // When that initial reconcile failed (a throwing getter aborting
    // it), the change was lost forever: every later tick still matched
    // the captured baselines. Leaving every `hasLast*` unset until a
    // reconcile actually succeeds forces the first tick to reconcile
    // (idempotently — the delivered sets dedupe a snapshot the
    // registration path already delivered) and to retry on every tick
    // until one succeeds; only then do the `last*` baselines below
    // take over change detection.
    let lastAdded;
    let lastRemoved;
    let hasLastAdded = false;
    let hasLastRemoved = false;
    let lastSource;
    let hasLastSource = false;
    let hasEstablishedBaseline = false;
    let stopped = false;
    let timer;
    const stop = () => {
      if (stopped) return;
      stopped = true;
      try { if (timer !== undefined) clearInterval(timer); } catch (err) { /* best-effort */ }
      try {
        if (directoryWatcherStops.get(listener) === stop) directoryWatcherStops.delete(listener);
      } catch (err) { /* best-effort */ }
    };
    try { directoryWatcherStops.set(listener, stop); } catch (err) { /* best-effort */ }
    try {
      timer = setInterval(() => {
        try {
          if (stopped) return;
          let switched = false;
          try { switched = syncPropertyListenerFromWindow(); } catch (err) { switched = false; }
          if (switched) {
            try { deliverProperties(cachedProps, cachedGeneral, true); } catch (err) { /* best-effort */ }
            // Initial paused+directory for the new listener, after its
            // props (round-38), before this stale watcher retires below.
            deliverSwitchedListenerInitialState(propertyListener);
          }
          if (propertyListener !== listener) {
            stop();
            return;
          }
          const currentAdded = resolveDirectoryFn('userDirectoryFilesAddedOrChanged');
          const currentRemoved = resolveDirectoryFn('userDirectoryFilesRemoved');
          // Unreadable handler = UNKNOWN (round-42): skip this tick and
          // advance NOTHING (every `last*` keeps its last readable value,
          // delivered sets untouched and the reconcile not attempted), so
          // the next readable tick re-detects the pending change.
          if (currentAdded === directoryFnUnknown || currentRemoved === directoryFnUnknown) return;
          let source;
          let sourceReadable = true;
          try { source = readFilesByPropSource(); } catch (err) { sourceReadable = false; }
          // Unreadable source = UNKNOWN snapshot (round-41): skip
          // this tick's reconcile entirely and advance NOTHING
          // (`lastAdded`/`lastRemoved`/`lastSource` keep their last
          // readable values, delivered sets untouched), so the next
          // readable tick re-detects the pending change instead of
          // the old shape — advance-then-abort inside the reconcile
          // — losing it, or worse, reconciling against a conflated
          // empty snapshot (spurious Removed + wiped delivered sets).
          if (!sourceReadable) return;
          const sourceChanged = !hasLastSource || source !== lastSource;
          const addedChanged = !hasLastAdded || currentAdded !== lastAdded;
          const removedChanged = !hasLastRemoved || currentRemoved !== lastRemoved;
          // Until the first successful reconcile establishes the
          // baselines (round-49), never take this no-change exit:
          // retry the reconcile every tick instead.
          if (hasEstablishedBaseline && !addedChanged && !removedChanged && !sourceChanged) return;
          // The reconcile itself forgets the delivered set when the
          // Added handler appeared/was replaced since its last run
          // (see `directoryAddedFnByListener`), so a changed fn here
          // replays the full snapshot to the new handler.
          // Advance the `last*` baselines ONLY after the reconcile
          // succeeds (round-42): it re-reads the live source internally,
          // and a throw there (or a stale abort) used to find the
          // baselines already advanced by this tick, losing the change
          // until the next source/handler change. A failed reconcile
          // leaves every `last*` unchanged and the next tick retries.
          let reconciled = false;
          try { reconciled = deliverDirectorySnapshotToListener(listener) === true; } catch (err) { reconciled = false; }
          if (!reconciled) return;
          lastSource = source;
          hasLastSource = true;
          lastAdded = currentAdded;
          hasLastAdded = true;
          lastRemoved = currentRemoved;
          hasLastRemoved = true;
          hasEstablishedBaseline = true;
        } catch (err) { /* the watcher must never break the page */ }
      }, 50);
    } catch (err) {
      stop();
    }
  };
  // Accessor over the host-served snapshot so plain assignments
  // (`window.__truongpaper_files_by_prop = {...}` from the Rust bridge,
  // on load and on directory-property changes) reconcile to the
  // listener immediately. A pre-existing value is captured as the
  // backing store; a page redefinition (configurable) bypasses the
  // setter but is still picked up on registration/requests/watcher
  // ticks through the live reads above.
  let filesByPropBacking = undefined;
  try { filesByPropBacking = window.__truongpaper_files_by_prop; } catch (err) { filesByPropBacking = undefined; }
  // Re-read the backing after converting (round-54): the conversion
  // runs page code (accessor values, proxy traps, a page `slice`) that
  // can assign a newer `__truongpaper_files_by_prop` — still a plain
  // data property here, so no setter fires and `filesByPropBacking`
  // would keep pointing at the superseded source the accessor
  // installed below then serves forever. Re-read the live value after
  // each conversion and reconvert when it moved (bounded: a getter
  // handing back a fresh object per read must not spin), so the
  // backing store (and the cached map/source) the accessor starts
  // from is the newest assignment.
  for (let attempt = 0; attempt < 8; attempt++) {
    const backingAtConversion = filesByPropBacking;
    try {
      directorySnapshotMap = directoryMapFromSource(backingAtConversion);
      lastDirectorySource = backingAtConversion;
      hasDirectorySource = true;
    } catch (err) { /* best-effort */ }
    let movedBacking;
    try { movedBacking = window.__truongpaper_files_by_prop; } catch (err) { break; }
    if (movedBacking === backingAtConversion) break;
    filesByPropBacking = movedBacking;
  }
  try {
    Object.defineProperty(window, '__truongpaper_files_by_prop', {
      configurable: true,
      enumerable: true,
      get() { return filesByPropBacking; },
      set(value) {
        filesByPropBacking = value;
        handleDirectorySnapshotAssignment(value);
      },
    });
  } catch (err) { /* live reads still serve the random-file helper */ }
  // Polls the *resolved* identity of one listener method. This covers the
  // two late-appearance paths no assignment-time hook can see: a method
  // appearing on the prototype after the listener was assigned (instance
  // accessors shadow the prototype, so nothing fires), and a page assignment
  // overwriting the fallback wrapper (no setter exists on that path). When
  // the resolved method changes to a function that has not yet received the
  // current buffered payload, replay that payload to it (once per
  // fn+payload, via `lastDelivered`). Stops when the listener is replaced.
  const watchListenerMethod = (listener, name, own) => {
    // Join this listener's watcher refcount and claim this method's
    // liveness slot (see `listenerWatcherCounts`) before anything else: a
    // second watcher for a method that already has a live one is a
    // duplicate and must not start (no second timer, no extra refcount).
    let watcherToken = {};
    try {
      let rec = listenerWatcherCounts.get(listener);
      if (!rec) {
        rec = { count: 0, live: Object.create(null) };
        listenerWatcherCounts.set(listener, rec);
      }
      if (!rec.live) rec.live = Object.create(null);
      if (rec.live[name]) return;
      rec.live[name] = watcherToken;
      rec.count += 1;
    } catch (err) {
      watcherToken = null; /* best-effort refcounting/liveness */
    }
    let lastSeen;
    try {
      lastSeen = resolveListenerMethod(listener, name, own);
    } catch (err) {
      lastSeen = undefined;
    }
    // Buffer generation + unresolvable-dispatch sequence at `lastSeen`
    // (round-37): a tick whose resolved identity is unchanged still
    // replays when either moved — a payload dispatched while the
    // method was unresolvable and then restored to the same fn (with
    // no tick in between to observe the gap) must not be lost to the
    // identity early-return below. The delivered-record checks below
    // still suppress payloads this fn already received.
    let lastSeenGeneration = payloadGeneration(name);
    let lastSeenUnresolvedSeq = getUnresolvedMethodSeq(listener, name);
    let stopped = false;
    const releaseWatcher = (clearInstrumented) => {
      try {
        const rec = listenerWatcherCounts.get(listener);
        if (!rec) return;
        // Release only this watcher's own liveness slot: with a sibling
        // active the shared entry stays, and the released method is the
        // one a reassignment of this listener may rewatch.
        if (watcherToken && rec.live && rec.live[name] === watcherToken) {
          delete rec.live[name];
        }
        rec.count -= 1;
        if (rec.count > 0) return; // sibling watcher still active: keep entry
        listenerWatcherCounts.delete(listener);
      } catch (err) { return; }
      if (!clearInstrumented) return;
      // Last watcher for this listener stopped: allow a later
      // reassignment of this same listener to be instrumented (and
      // watched) again — without clearing, the instrumented marker/
      // WeakSet entry made re-instrumentation a no-op and no watcher
      // ever restarted.
      try { instrumentedListeners.delete(listener); } catch (err) { /* best-effort */ }
      try { delete listener.__truongpaperPropsInstrumented; } catch (err) { /* best-effort */ }
    };
    let timer;
    // Synchronous retirement for this watcher (registered below once its
    // interval exists): `syncPropertyListenerFromWindow` flushes the
    // previous listener's watchers on a switch through this, instead of
    // waiting for the next tick to notice. Idempotent — a tick that is
    // already running when the flush lands finishes without releasing
    // twice, because `stopped` is set here first.
    const stopWatcher = () => {
      if (stopped) return;
      stopped = true;
      try { if (timer !== undefined) clearInterval(timer); } catch (err) { /* best-effort */ }
      try {
        const stops = listenerWatcherStops.get(listener);
        if (stops && stops[name] === stopWatcher) {
          delete stops[name];
          if (!Object.keys(stops).length) listenerWatcherStops.delete(listener);
        }
      } catch (err) { /* best-effort */ }
      // Clears the shared instrumented entry only when no sibling
      // watcher for this listener remains active (refcount).
      releaseWatcher(true);
    };
    try {
      timer = setInterval(() => {
        try {
          if (stopped) return;
          // Sync a page-redefined `wallpaperPropertyListener` at the
          // tick (round-37): the dispatch path already does this, but a
          // redefinition with no following dispatch would otherwise
          // leave this watcher polling the stale listener forever (and
          // the new listener uninstrumented). On a switch the sync
          // instruments the new listener; replay the buffered apply*
          // payloads here too, deliver its initial setPaused/directory
          // state after them (round-38), then retire this watcher below.
          let switchedAtTick = false;
          try { switchedAtTick = syncPropertyListenerFromWindow(); } catch (err) { switchedAtTick = false; }
          if (switchedAtTick) {
            try { deliverProperties(cachedProps, cachedGeneral, true); } catch (err) { /* best-effort */ }
            deliverSwitchedListenerInitialState(propertyListener);
          }
          if (propertyListener !== listener) {
            stopWatcher();
            return;
          }
          const current = resolveListenerMethod(listener, name, own);
          // Re-check identity after resolving: the method getter may have
          // reassigned `wallpaperPropertyListener` mid-resolve, in which
          // case the new listener already received the buffered payload
          // (its setter/sync replay ran during the getter). Invoking the
          // now-stale listener with the same payload would duplicate it.
          if (propertyListener !== listener) return;
          const bufferGeneration = payloadGeneration(name);
          const unresolvedSeq = getUnresolvedMethodSeq(listener, name);
          const dirtySinceResolve =
            bufferGeneration !== lastSeenGeneration || unresolvedSeq !== lastSeenUnresolvedSeq;
          if (current === lastSeen && !dirtySinceResolve) return;
          // Snapshot the pre-tick baselines (round-51): the assignments
          // below advance them before the delivery attempt, so an abort
          // that never invoked `current` (the method-identity recheck
          // below) must roll all three back — otherwise the next tick
          // sees the same identity with no generation/sequence move and
          // early-returns above, losing the undelivered payload forever
          // when the replacement that caused the abort is itself
          // transient (or the re-resolve merely threw).
          const prevLastSeen = lastSeen;
          const prevLastSeenGeneration = lastSeenGeneration;
          const prevLastSeenUnresolvedSeq = lastSeenUnresolvedSeq;
          lastSeen = current;
          lastSeenGeneration = bufferGeneration;
          lastSeenUnresolvedSeq = unresolvedSeq;
          if (typeof current !== 'function') return;
          let payloadGenerationAtCapture = payloadGeneration(name);
          let payload = name === 'applyUserProperties' ? cachedProps
            : name === 'setPaused' ? (hostPaused ? true : null)
            : cachedGeneral;
          if (!payload) return;
          if (deliveredMatches(listener, name, current, payload)) return;
          // A getter returning a fresh bound function per access resolves
          // to a different identity every tick, so fn-identity dedupe can
          // never match and the same payload would replay every 50 ms.
          // Detect that (a second resolve within this tick differs) and
          // replay at most once per payload per method unless the payload
          // changed. A stable replacement function resolves identically
          // twice and still replays whenever it has not received this
          // payload (above).
          let freshPerAccess = false;
          try {
            freshPerAccess = resolveListenerMethod(listener, name, own) !== current;
          } catch (err) { freshPerAccess = false; }
          if (freshPerAccess && watcherReplayMatches(listener, name, payload)) return;
          // Re-check again before invoking: the fresh-per-access
          // re-resolve above is another resolve that may have reassigned
          // the current listener mid-resolve (see the check after the
          // first resolve). Drop this delivery if it changed; record
          // nothing for the stale listener.
          if (propertyListener !== listener) return;
          // Generation recheck (round-43): that re-resolve may also have
          // dispatched a newer payload generation through a getter, leaving
          // the payload captured above stale. Recapture the fresh buffered
          // payload instead of invoking the stale one; skip when the fresh
          // payload already reached this fn through the nested dispatch.
          if (payloadGeneration(name) !== payloadGenerationAtCapture) {
            const freshPayload = name === 'applyUserProperties' ? cachedProps
              : name === 'setPaused' ? (hostPaused ? true : null)
              : cachedGeneral;
            if (!freshPayload) return;
            if (deliveredMatches(listener, name, current, freshPayload)) return;
            payload = freshPayload;
            lastSeenGeneration = payloadGeneration(name);
          }
          // Whether `current` was actually invoked below (round-45):
          // the catch records a throwing attempt only when called.
          let deliveryCalled = false;
          try {
            // Record the attempt before invoking (see `deliverProperties`):
            // a reentrant reassignment during the callback must not
            // duplicate-apply via the inner accessor replay.
            // Generation recheck AFTER record/copy (round-44): those
            // steps can run payload getters that dispatch a newer
            // generation. Recheck before invoking in a bounded loop —
            // recapture/record/copy the fresh payload if the generation
            // moved during record/copy, and skip this tick entirely
            // when the fresh payload already reached this fn.
            // In-flight attempts are `called: false` (round-45) until
            // the actual call, so a superseded attempt never counts
            // as delivered.
            let deliveryCopy;
            let skipDelivery = false;
            for (let attempt = 0; attempt < 8; attempt++) {
              const generationAtRecord = payloadGeneration(name);
              // Delivery sequence at record time (round-53, as in
              // `deliverProperties` round-52): the post-copy
              // already-called recheck below keys off it to tell a
              // nested replay made *during this copy* (seq after this
              // point) from our own in-flight records.
              const seqAtRecord = deliverySeq;
              recordDelivery(listener, name, current, payload, false);
              recordWatcherReplay(listener, name, payload, false);
              deliveryCopy = copyPayloadForDelivery(payload);
              if (payloadGeneration(name) === generationAtRecord
                  && (deliveredMatchesSince(listener, name, current, payload, seqAtRecord)
                    || watcherReplayMatchesSince(listener, name, payload, seqAtRecord))) {
                // Post-copy already-called recheck (round-53, as in
                // `deliverProperties`): the copy above can run page
                // getters that trigger a nested replay of this same
                // payload generation to this same fn (recorded called,
                // seq after `seqAtRecord`) without moving the
                // generation. Our own in-flight records are still
                // never-called here, so the called-only matchers see
                // only the nested delivery. It already invoked the
                // fn — skip this tick's invocation instead of
                // delivering twice. The nested records stay called
                // (they are the delivery); do not unmark them. The
                // tick's baselines were already advanced above, which
                // is correct here: the payload did reach this fn.
                skipDelivery = true;
                break;
              }
              if (payloadGeneration(name) === generationAtRecord) {
                // Flip the in-flight attempt to called (round-45) and
                // recheck AFTER marking (round-46, as in
                // `deliverProperties`): marking can run a page getter
                // that dispatches a newer generation. On a move the
                // fn was not yet invoked, so reset `deliveryCalled`
                // and fall through to recapture below.
                deliveryCalled = true;
                // Delivery sequence before marking (round-54, as in
                // `deliverProperties`): the post-marking
                // already-called recheck below keys off it.
                const seqAtMark = deliverySeq;
                markDeliveryCalled(listener, name, current, payload);
                markWatcherReplayCalled(listener, name, payload);
                // Listener-identity recheck after marking (round-47):
                // marking can run a page getter that reassigns the
                // current listener (its setter replay already delivered
                // to the new listener) without bumping this payload's
                // generation — the generation recheck alone would pass
                // and invoke the superseded listener's fn. Skip this
                // tick instead (fn not yet invoked, like a generation
                // move). Unmark on switch (round-48): the records
                // above were just flipped to called, but this fn was
                // never invoked — leaving them called would let a
                // later return of this listener read the buffered
                // payload as already delivered and suppress it.
                if (propertyListener !== listener) {
                  deliveryCalled = false;
                  markDeliveryCalled(listener, name, current, payload, false);
                  markWatcherReplayCalled(listener, name, payload, false);
                  skipDelivery = true;
                  break;
                }
                // Post-marking already-called recheck (round-54, as
                // in `deliverProperties`): marking can run page
                // getters that trigger a nested replay of this same
                // payload generation to this same fn (recorded
                // called, seq after `seqAtMark`) without moving the
                // generation — it already invoked the fn, so skip
                // this tick's invocation. The nested records stay
                // called; the tick's baselines were already advanced
                // above, correctly (the payload reached this fn).
                if (payloadGeneration(name) === generationAtRecord
                    && (deliveredMatchesSince(listener, name, current, payload, seqAtMark)
                      || watcherReplayMatchesSince(listener, name, payload, seqAtMark))) {
                  skipDelivery = true;
                  break;
                }
                if (payloadGeneration(name) === generationAtRecord) break;
                // Generation moved after marking (round-49, as in
                // `deliverProperties`): roll the just-flipped called
                // records back to never-called before recapturing —
                // this fn was never invoked with the stale payload.
                deliveryCalled = false;
                markDeliveryCalled(listener, name, current, payload, false);
                markWatcherReplayCalled(listener, name, payload, false);
              }
              const freshPayload = name === 'applyUserProperties' ? cachedProps
                : name === 'setPaused' ? (hostPaused ? true : null)
                : cachedGeneral;
              // Generation recapture (round-54, as in
              // `deliverProperties`): also consult the fn-agnostic
              // watcher record since `seqAtRecord` — the fresh
              // payload may already have reached a fresh-bound
              // instance of this slot through a nested dispatch.
              if (!freshPayload
                  || deliveredMatches(listener, name, current, freshPayload)
                  || watcherReplayMatchesSince(listener, name, freshPayload, seqAtRecord)) {
                skipDelivery = true;
                break;
              }
              payload = freshPayload;
              // Do NOT advance `lastSeenGeneration` here (round-46):
              // this attempt has not been delivered yet, and advancing
              // it meant a later skip (bounded-loop exhaustion, or a
              // further move whose fresh payload this fn missed)
              // recorded the fresh generation as seen — the next tick
              // then saw neither a generation change nor an identity
              // change and never retried the undelivered payload.
              // Leaving it behind keeps the next tick dirty so the
              // payload is retried (the delivered records above then
              // suppress it if a nested dispatch did deliver it).
              payloadGenerationAtCapture = payloadGeneration(name);
              if (attempt === 7) skipDelivery = true;
            }
            if (skipDelivery) return;
            // Listener-identity recheck after the mark loop (round-47,
            // belt-and-braces with the in-loop check above): marking
            // was the last page-code-running step, and anything it
            // switched away from `listener` must not be invoked now.
            // Unmark on switch (round-48), as in the loop: never
            // invoked, so never read back as delivered.
            if (propertyListener !== listener) {
              if (deliveryCalled) {
                markDeliveryCalled(listener, name, current, payload, false);
                markWatcherReplayCalled(listener, name, payload, false);
              }
              return;
            }
            // Method-identity recheck before invoking (round-50,
            // mirroring the directory stale-handler recheck): the
            // record/copy/mark steps above can run page getters that
            // replace this method since `current` was resolved —
            // invoking the stale fn would replay to a handler no
            // longer installed (the replacement is picked up by the
            // next tick's `lastSeen` identity change, its records
            // unmarked here so it still receives this payload). A
            // fresh-per-access getter is not a replacement and
            // proceeds with `current`. The re-resolves can themselves
            // switch the listener or dispatch a newer generation, so
            // both are rechecked last against a just-captured
            // generation. Abort unmarks (never invoked) and returns;
            // the next tick retries against the fresh state.
            const generationBeforeMethodRecheck = payloadGeneration(name);
            if (methodIdentityStablyReplaced(() => resolveListenerMethod(listener, name, own), current)
                || propertyListener !== listener
                || payloadGeneration(name) !== generationBeforeMethodRecheck) {
              if (deliveryCalled) {
                markDeliveryCalled(listener, name, current, payload, false);
                markWatcherReplayCalled(listener, name, payload, false);
              }
              // Roll the tick's `lastSeen*` advancement back (round-51):
              // `current` was never invoked, so the next tick must still
              // see the identity/generation/sequence delta that brought
              // us here (against the replacement, a restored same fn, or
              // a healed re-resolve) instead of early-returning on the
              // already-advanced baselines.
              lastSeen = prevLastSeen;
              lastSeenGeneration = prevLastSeenGeneration;
              lastSeenUnresolvedSeq = prevLastSeenUnresolvedSeq;
              return;
            }
            // The attempt was already flipped to called inside the
            // loop, after the last generation recheck (round-46).
            current.call(listener, deliveryCopy);
          } catch (err) {
            // Mark the attempt per-fn (like accessor replay) as well as
            // fn-agnostically (per method name + payload): a throwing
            // fresh-bound method resolves to a new identity every tick, so
            // without these markers it would be retried (and log) every
            // 50 ms with the same payload. It is retried only when the
            // buffered payload itself changes. Only if actually
            // called (round-45): a throw in record/copy before the
            // call leaves the attempt never-called for a later tick.
            if (deliveryCalled) {
              recordDelivery(listener, name, current, payload);
              recordWatcherReplay(listener, name, payload);
            }
            safeConsoleError('[TruongPaper WebBridge] ' + name + ' error:', err);
          }
        } catch (err) { /* the watcher must never break the page */ }
      }, 50);
      // Register this watcher's stop function so a listener switch can
      // flush it synchronously (see `stopListenerWatchers`).
      try {
        let stops = listenerWatcherStops.get(listener);
        if (!stops) {
          stops = {};
          listenerWatcherStops.set(listener, stops);
        }
        stops[name] = stopWatcher;
      } catch (err) { /* best-effort: the tick identity check still retires it */ }
    } catch (err) {
      // No timers in this environment: dispatch-time delivery still works.
      // This watcher never started, so it must not hold a refcount share.
      // It never became the active watcher, so it does not clear the
      // instrumented entry either.
      stopped = true;
      releaseWatcher(false);
    }
  };
  const instrumentPropertyListener = (listener) => {
    if (!listener || (typeof listener !== 'object' && typeof listener !== 'function')) return;
    // Identity-based guard first: a WeakSet entry needs no property on the
    // listener, so frozen/non-extensible listeners (whose marker property
    // cannot be defined) are still instrumented exactly once instead of
    // accumulating a fresh pair of watchers on every assignment. The
    // watcher clears this entry when it stops (listener replaced), so a
    // later reassignment of the same listener re-instruments.
    // Already instrumented with *both* method watchers live: nothing to
    // do. Instrumented with a watcher dead (it stopped while its sibling
    // kept the shared entry — see `listenerWatcherCounts`): fall through
    // so the loop below restarts just the dead method's watcher (and its
    // accessor/wrapper) while skipping the live method, instead of the
    // retained WeakSet entry making re-instrumentation a no-op and
    // leaving that method unwatched for as long as this listener is
    // active again.
    let alreadyInstrumented = false;
    try { alreadyInstrumented = instrumentedListeners.has(listener); } catch (err) { /* WeakSet is best-effort for exotic objects; fall through */ }
    if (alreadyInstrumented) {
      let allWatchersLive = false;
      try {
        const rec = listenerWatcherCounts.get(listener);
        allWatchersLive = !!(
          rec && rec.live
          && rec.live.applyUserProperties && rec.live.applyGeneralProperties && rec.live.setPaused
        );
      } catch (err) { /* best-effort liveness check */ }
      if (allWatchersLive) {
        try { startDirectoryWatcher(listener); } catch (err) { /* best-effort */ }
        return;
      }
    } else {
      try { instrumentedListeners.add(listener); } catch (err) { /* WeakSet is best-effort for exotic objects; fall through */ }
    }
    try {
      Object.defineProperty(listener, '__truongpaperPropsInstrumented', {
        configurable: true,
        value: true,
      });
    } catch (err) {
      // Marker cannot be defined (frozen/non-extensible listener): do NOT abort
      // instrumentation wholesale — the WeakSet above already tracks this
      // listener, and each method below is tried anyway (writable existing
      // methods can still be wrapped by assignment). Assignment-time replay
      // in the setter of `wallpaperPropertyListener` still applies regardless.
    }
    try { startDirectoryWatcher(listener); } catch (err) { /* best-effort */ }
    for (const name of ['applyUserProperties', 'applyGeneralProperties', 'setPaused']) {
      // A sibling watcher for this method is still live (re-instrumentation
      // after the other method's watcher stopped): leave its accessor/
      // wrapper and watcher exactly as they are — reinstalling either
      // could duplicate the watcher or strand the live one's box.
      let watcherLive = false;
      try {
        const rec = listenerWatcherCounts.get(listener);
        watcherLive = !!(rec && rec.live && rec.live[name]);
      } catch (err) { /* best-effort liveness check */ }
      if (watcherLive) continue;
      // Own value assigned through the accessor, if any. Kept in a box so the
      // assignment fallback's wrapper can share the same call-time resolution.
      // Reused across re-instrumentation of the same listener (see
      // `listenerMethodOwn`): a box from an earlier instrumentation already
      // distinguishes own assignments from prototype methods.
      let own;
      try {
        const boxes = listenerMethodOwn.get(listener);
        own = boxes && boxes[name];
      } catch (err) { own = undefined; }
      if (!own) {
        own = { hasOwn: false, value: undefined, getter: undefined, sourceGetter: undefined, sourceSetter: undefined, sourceSetterFromPrototype: false, hadPrototypeSetterAtAssignment: false, setter: undefined, callingSourceSetter: false };
        try {
          let boxes = listenerMethodOwn.get(listener);
          if (!boxes) {
            boxes = {};
            listenerMethodOwn.set(listener, boxes);
          }
          boxes[name] = own;
        } catch (err) { /* box reuse is best-effort */ }
      }
      // Capture (first instrumentation) / recapture (re-instrumentation of a
      // reused box) a pre-existing *own* method before the accessor below
      // replaces its descriptor (an own data property shadows the prototype,
      // so it is the current method; resolveListenerMethod's proto-walk
      // alone would miss it and return undefined / a prototype method).
      // Recapture runs whenever the descriptor changed since the box was
      // filled — a page that deleted our accessor and assigned a new own
      // method (or a new own getter) must not be hidden behind the box's
      // stale snapshot when we now overwrite that descriptor. A descriptor
      // that is still *our* accessor is the one unchanged case: page
      // assignments then already flowed through our setter into the box,
      // so the box is kept as-is. Prototype-only methods stay unresolved
      // here so the getter tracks later prototype changes. An own getter
      // is never snapshot-called: its function is kept (`sourceGetter`)
      // and invoked live at every resolve (see resolveListenerMethod).
      let preserveForeignSetter = false;
      let descriptorUnreadable = false;
      try {
        const existing = Object.getOwnPropertyDescriptor(listener, name);
        if (existing && 'value' in existing) {
          own.hasOwn = true;
          own.value = unwrapFallbackWrapper(existing.value);
          own.sourceGetter = undefined;
          // An own data property shadows any prototype setter (assignment
          // never calls it), so there is no foreign setter to preserve.
          own.sourceSetter = undefined;
          own.sourceSetterFromPrototype = false;
          own.hadPrototypeSetterAtAssignment = false;
        } else if (existing && existing.get && existing.get === own.getter && existing.set !== own.setter) {
          // Partial redefinition: our getter survived but the setter was
          // replaced (or removed). Not bridge-owned as a pair (see
          // `resolveListenerMethod`), so recapture the foreign setter for
          // the accessor installed below — installing it must not silently
          // discard the new setter's side effects. The box itself (an
          // assignment made through our old setter, any source getter) is
          // preserved; `own.getter`/`own.setter` are refreshed to the new
          // pair once that installation is verified below.
          own.sourceSetter = typeof existing.set === 'function' ? existing.set : undefined;
          own.sourceSetterFromPrototype = false;
          own.hadPrototypeSetterAtAssignment = false;
        } else if (existing && existing.get && existing.get !== own.getter) {
          own.sourceGetter = existing.get;
          // Getter+setter foreign accessor: installing our accessor below
          // would discard the foreign setter. Capture it (unless it is a
          // setter of ours left behind by a mixed redefinition) so our
          // setter can still run its side effects on assignment.
          own.sourceSetter = (typeof existing.set === 'function' && existing.set !== own.setter)
            ? existing.set : undefined;
          // This setter (if any) came from the listener's own foreign
          // accessor, which shadows the prototype: never recapture a
          // prototype setter in its place.
          own.sourceSetterFromPrototype = false;
          own.hadPrototypeSetterAtAssignment = false;
          own.hasOwn = false;
          own.value = undefined;
        } else if (existing && !existing.get && existing.set && existing.set !== own.setter) {
          // Setter-only foreign accessor (not our setter left behind by a
          // partial getter removal — that case falls through, preserving
          // the box, and the full accessor below is reinstalled): there is
          // no getter to capture the method through, so clear the
          // (possibly stale, reused) box and
          // preserve the foreign setter below instead of overwriting its
          // descriptor (see the `preserveForeignSetter` guard).
          own.hasOwn = false;
          own.value = undefined;
          own.sourceGetter = undefined;
          own.sourceSetter = undefined;
          own.sourceSetterFromPrototype = false;
          own.hadPrototypeSetterAtAssignment = false;
          preserveForeignSetter = true;
        } else if (!existing) {
          // No own descriptor on re-instrumentation (our accessor was
          // deleted, or never installed): clear the reused box entirely —
          // `hasOwn` plus the stale bridge getter/setter identities, so a
          // later descriptor reusing the old getter function is not
          // mistaken for our (both-halves-matching) accessor. The new
          // pair below reclaims `own.getter`/`own.setter` only once its
          // installation is descriptor-verified.
          own.hasOwn = false;
          own.value = undefined;
          own.sourceGetter = undefined;
          own.getter = undefined;
          own.setter = undefined;
          // No own descriptor: our accessor shadows any prototype setter
          // (setter-only or getter+setter). Capture the nearest one so
          // assignments through our setter still run its side effects;
          // delivery itself stays via the own-value box. A prototype
          // getter is not captured: resolve walks the chain live.
          own.sourceSetter = findPrototypeSetter(listener, name);
          // Remember this setter came from the prototype so the assignment
          // path can recapture it if the prototype gains/replaces its
          // setter after instrumentation (see listenerSetter).
          own.sourceSetterFromPrototype = true;
          // No assignment through our setter has happened for this box yet:
          // a prototype getter may be consulted only once an assignment
          // actually runs a prototype setter (see listenerSetter).
          own.hadPrototypeSetterAtAssignment = false;
        }
      } catch (err) {
        // Unreadable descriptor (round-43): the capture above may not have
        // run at all, so the box below cannot be trusted to describe the
        // method currently on the listener. Installing our accessor over
        // it would shadow the (unknown) original with an empty/stale box,
        // so installation for this method is aborted further below —
        // the original method is left exactly as found.
        descriptorUnreadable = true;
      }
      const replay = (fn) => {
        let payload = null;
        let payloadGenerationAtCapture = null;
        let targetFn = fn;
        let effectiveFn = fn;
        // Whether `targetFn` was actually invoked below (round-45).
        let deliveryCalled = false;
        try {
          // Sync a page-redefined `wallpaperPropertyListener` at the
          // replay entry (round-37): if the window value was redefined
          // without our setter running, switch + instrument the new
          // listener and replay the buffered apply* payloads to it
          // here; its initial setPaused/directory deliveries follow
          // the props (round-38) via the helper below, before the
          // active-listener guard returns for this stale replay.
          let switchedAtReplay = false;
          try { switchedAtReplay = syncPropertyListenerFromWindow(); } catch (err) { switchedAtReplay = false; }
          if (switchedAtReplay) {
            try { deliverProperties(cachedProps, cachedGeneral, true); } catch (err) { /* best-effort */ }
            deliverSwitchedListenerInitialState(propertyListener);
          }
          // Only the *active* listener replays: an instrumented listener
          // that has been replaced keeps its setter, and a late assignment
          // on it must not receive payloads meant for the current listener.
          if (propertyListener !== listener) return;
          // Late-attach replay must keep the listener as receiver: pages may
          // rely on `this` when a method is attached after the payload arrived.
          // Consult the delivered set first: re-attaching (or re-assigning)
          // a method that already received this exact buffered payload via
          // dispatch/the watcher must not deliver it a second time.
          if (name === 'setPaused') {
            // Initial-state replay only while paused (WE never calls
            // `setPaused(false)` at load/attach): a late-attached
            // setPaused receives the current `true`; transitions are
            // delivered by `handleHostPausedTransition`.
            if (!hostPaused) return;
            payload = true;
          } else {
            payload =
              name === 'applyUserProperties' ? cachedProps :
              name === 'applyGeneralProperties' ? cachedGeneral : null;
            if (!payload) return;
          }
          payloadGenerationAtCapture = payloadGeneration(name);
          // If a foreign setter (own pair, or a prototype getter/setter
          // pair) stored a wrapped/bound fn readable via its getter, replay
          // to that getter result (see resolveListenerMethod box
          // precedence), not the raw assigned fn. Skipped while a foreign
          // setter is on the stack (reentrant inner assignment): that
          // setter has not run for this fn, so its getter is stale.
          if ((own.sourceGetter || own.sourceSetterFromPrototype) && !own.callingSourceSetter) {
            try {
              const resolved = resolveListenerMethod(listener, name, own);
              // Re-check identity after resolving: the getter may have
              // reassigned `wallpaperPropertyListener` mid-resolve, in
              // which case the new listener already received this
              // payload (its setter/sync replay ran during the getter).
              // Drop this delivery instead of invoking the stale
              // listener with the same buffered payload.
              if (propertyListener !== listener) return;
              if (typeof resolved === 'function') targetFn = resolved;
            } catch (err) { /* keep the assigned fn */ }
          }
          // Record/check under the unwrapped resolved fn when the target
          // is a fallback wrapper (e.g. this replay was triggered by the
          // fallback assignment): the wrapper forwards to that fn, and
          // outer setter/dispatch replays resolving to it must skip a
          // payload the wrapper already delivered to it.
          effectiveFn = effectiveListenerFn(listener, name, targetFn);
          if (deliveredMatches(listener, name, effectiveFn, payload)) return;
          // Watcher/fresh-bound guard parity with the setter replay in
          // `deliverProperties`: a getter returning a fresh bound fn per
          // access defeats the per-fn check above, so consult the
          // fn-agnostic watcher record too — suppressing only when a
          // re-resolve proves this access is fresh-per-access (a stable
          // replacement fn must still receive this payload).
          if (watcherReplayMatches(listener, name, payload)) {
            let freshPerAccess = false;
            try {
              const reresolved = resolveListenerMethod(listener, name, own);
              freshPerAccess = typeof reresolved === 'function' && reresolved !== effectiveFn;
            } catch (err) { freshPerAccess = false; }
            if (freshPerAccess) return;
          }
          // Re-check identity before invoking: every resolve above
          // (the getter-result resolve, `effectiveListenerFn`, and the
          // fresh-per-access re-resolve) may have reassigned the current
          // listener mid-resolve, delivering this payload to the new
          // listener already. Drop the delivery if it changed; record
          // nothing for the stale listener.
          if (propertyListener !== listener) return;
          // Generation recheck (round-43): those same resolves may have
          // dispatched a newer payload generation through a getter,
          // leaving the payload captured at replay entry stale. Recapture
          // the fresh buffered payload instead of invoking the stale one;
          // skip when the fresh payload already reached this fn through
          // the nested dispatch.
          if (payloadGenerationAtCapture !== null
              && payloadGeneration(name) !== payloadGenerationAtCapture) {
            const freshPayload = name === 'setPaused'
              ? (hostPaused ? true : null)
              : name === 'applyUserProperties' ? cachedProps : cachedGeneral;
            if (!freshPayload) return;
            if (deliveredMatches(listener, name, effectiveFn, freshPayload)) return;
            payload = freshPayload;
          }
          // Record the attempt before invoking (see `deliverProperties`):
          // a reentrant reassignment of this method during the callback
          // must not duplicate-apply via the inner replay.
          // Generation recheck AFTER record/copy (round-44): those
          // steps can run payload getters that dispatch a newer
          // generation. Recheck before invoking in a bounded loop —
          // recapture/record/copy the fresh payload if the generation
          // moved during record/copy, and skip this replay entirely
          // when the fresh payload already reached this fn.
          let deliveryCopy;
          let skipDelivery = false;
          for (let attempt = 0; attempt < 8; attempt++) {
            const generationAtRecord = payloadGeneration(name);
            // Delivery sequence at record time (round-53, as in
            // `deliverProperties` round-52): the post-copy
            // already-called recheck below keys off it.
            const seqAtRecord = deliverySeq;
            // In-flight attempt only (round-45): `called: false`
            // until the actual call below.
            recordDelivery(listener, name, effectiveFn, payload, false);
            recordWatcherReplay(listener, name, payload, false);
            deliveryCopy = copyPayloadForDelivery(payload);
            if (payloadGeneration(name) === generationAtRecord
                && (deliveredMatchesSince(listener, name, effectiveFn, payload, seqAtRecord)
                  || watcherReplayMatchesSince(listener, name, payload, seqAtRecord))) {
              // Post-copy already-called recheck (round-53, as in
              // `deliverProperties`): the copy above can run page
              // getters that trigger a nested replay of this same
              // payload generation to this same fn (recorded called,
              // seq after `seqAtRecord`) without moving the
              // generation. Our own in-flight records are still
              // never-called here, so the called-only matchers see
              // only the nested delivery. It already invoked the
              // fn — skip this replay instead of delivering twice.
              // The nested records stay called (they are the
              // delivery); do not unmark them.
              skipDelivery = true;
              break;
            }
            if (payloadGeneration(name) === generationAtRecord) {
              // Flip the in-flight attempt to called (round-45) and
              // recheck AFTER marking (round-46, as in
              // `deliverProperties`): marking can run a page getter
              // that dispatches a newer generation. On a move the fn
              // was not yet invoked, so reset `deliveryCalled` and
              // fall through to recapture below.
              deliveryCalled = true;
              // Delivery sequence before marking (round-54, as in
              // `deliverProperties`): the post-marking
              // already-called recheck below keys off it.
              const seqAtMark = deliverySeq;
              markDeliveryCalled(listener, name, effectiveFn, payload);
              markWatcherReplayCalled(listener, name, payload);
              // Listener-identity recheck after marking (round-47, as
              // in the watcher loop): marking can run a page getter
              // that reassigns the current listener without bumping
              // this payload's generation — skip this replay instead
              // of invoking the superseded listener's fn (the new
              // listener's setter replay already delivered).
              // Unmark on switch (round-48): the records were just
              // flipped to called, but this fn was never invoked —
              // leaving them called would suppress this payload if
              // this listener later becomes current again.
              if (propertyListener !== listener) {
                deliveryCalled = false;
                markDeliveryCalled(listener, name, effectiveFn, payload, false);
                markWatcherReplayCalled(listener, name, payload, false);
                skipDelivery = true;
                break;
              }
              // Post-marking already-called recheck (round-54, as
              // in `deliverProperties`): marking can run page
              // getters that trigger a nested replay of this same
              // payload generation to this same fn (recorded called,
              // seq after `seqAtMark`) without moving the generation
              // — it already invoked the fn, so skip this replay
              // instead of delivering twice. The nested records stay
              // called (they are the delivery); do not unmark them.
              if (payloadGeneration(name) === generationAtRecord
                  && (deliveredMatchesSince(listener, name, effectiveFn, payload, seqAtMark)
                    || watcherReplayMatchesSince(listener, name, payload, seqAtMark))) {
                skipDelivery = true;
                break;
              }
              if (payloadGeneration(name) === generationAtRecord) break;
              // Generation moved after marking (round-49, as in
              // `deliverProperties`): roll the just-flipped called
              // records back to never-called before recapturing —
              // this fn was never invoked with the stale payload.
              deliveryCalled = false;
              markDeliveryCalled(listener, name, effectiveFn, payload, false);
              markWatcherReplayCalled(listener, name, payload, false);
            }
            const freshPayload = name === 'setPaused'
              ? (hostPaused ? true : null)
              : name === 'applyUserProperties' ? cachedProps : cachedGeneral;
            // Generation recapture (round-54, as in
            // `deliverProperties`): also consult the fn-agnostic
            // watcher record since `seqAtRecord` — the fresh payload
            // may already have reached a fresh-bound instance of
            // this slot through a nested dispatch.
            if (!freshPayload
                || deliveredMatches(listener, name, effectiveFn, freshPayload)
                || watcherReplayMatchesSince(listener, name, freshPayload, seqAtRecord)) {
              skipDelivery = true;
              break;
            }
            payload = freshPayload;
            payloadGenerationAtCapture = payloadGeneration(name);
            if (attempt === 7) skipDelivery = true;
          }
          if (skipDelivery) return;
          // Listener-identity recheck after the mark loop (round-47,
          // belt-and-braces with the in-loop check above). Unmark on
          // switch (round-48), as in the loop: never invoked, so
          // never read back as delivered.
          if (propertyListener !== listener) {
            if (deliveryCalled) {
              markDeliveryCalled(listener, name, effectiveFn, payload, false);
              markWatcherReplayCalled(listener, name, payload, false);
            }
            return;
          }
          // Method-identity recheck before invoking (round-50,
          // mirroring the directory stale-handler recheck): the
          // record/copy/mark steps above can run page getters that
          // replace this method since `targetFn` was captured —
          // invoking it would replay to a handler no longer
          // installed (the replacement receives this payload via its
          // own setter/watcher replay). Installed identity here is
          // the setter box (`own.value` still the assigned `fn`) plus
          // a stable re-resolve: a box change, or two further
          // resolves agreeing on a different value than
          // `effectiveFn` — a different FUNCTION, or (round-51) a
          // stable NON-function (the method was replaced with
          // null/a string/removed behind our setter's back) — aborts
          // with the called records unmarked (never invoked). A
          // fresh-per-access getter is not a replacement and proceeds
          // with `targetFn`; a re-resolve yielding no function keeps
          // the assigned fn ONLY when the own descriptor is unreadable
          // (that resolves to no function without proving any
          // replacement, and must not suppress a valid assigned
          // target — a readable descriptor yielding a stable
          // non-function IS the replacement). Skipped while a foreign setter
          // is on the stack (reentrant inner assignment): its getter
          // is stale there, exactly as at that earlier resolve — the
          // box check still applies. The re-resolves can themselves
          // switch the listener or dispatch a newer generation, so
          // both are rechecked last against a just-captured
          // generation.
          const generationBeforeMethodRecheck = payloadGeneration(name);
          let methodReplaced = false;
          if (own.hasOwn && own.value !== fn) {
            methodReplaced = true;
          } else if (!own.callingSourceSetter) {
            try {
              const resolvedNow = resolveListenerMethod(listener, name, own);
              if (resolvedNow !== effectiveFn) {
                if (typeof resolvedNow === 'function') {
                  methodReplaced = resolveListenerMethod(listener, name, own) === resolvedNow;
                } else {
                  // Stable non-function (round-51): abort unless the
                  // own descriptor cannot even be read — unreadable
                  // resolves to `undefined` without proving a
                  // replacement (see the block comment above). A
                  // readable descriptor whose two resolves agree on a
                  // non-function is an installed replacement: invoking
                  // the assigned fn would deliver to a handler that is
                  // no longer installed.
                  let descriptorUnreadable = false;
                  try { Object.getOwnPropertyDescriptor(listener, name); }
                  catch (err) { descriptorUnreadable = true; }
                  if (!descriptorUnreadable) {
                    methodReplaced = resolveListenerMethod(listener, name, own) === resolvedNow;
                  }
                }
              }
            } catch (err) { methodReplaced = true; }
          }
          if (methodReplaced
              || propertyListener !== listener
              || payloadGeneration(name) !== generationBeforeMethodRecheck) {
            if (deliveryCalled) {
              markDeliveryCalled(listener, name, effectiveFn, payload, false);
              markWatcherReplayCalled(listener, name, payload, false);
            }
            return;
          }
          // The attempt was already flipped to called inside the
          // loop, after the last generation recheck (round-46).
          targetFn.call(listener, deliveryCopy);
        } catch (err) {
          // Record the attempt per-fn as well as fn-agnostically: a stable
          // throwing fn resolved by the watcher on its next tick must not be
          // invoked a second time with the same payload (its `lastSeen`
          // change would otherwise replay it, duplicating partial init).
          // Only if actually called (round-45): a throw before the
          // call (resolve/record/copy) leaves it never-called.
          if (deliveryCalled && payload) {
            recordDelivery(listener, name, effectiveFn, payload);
            recordWatcherReplay(listener, name, payload);
          }
          safeConsoleError('[TruongPaper WebBridge] ' + name + ' error:', err);
        }
      };
      if (preserveForeignSetter) {
        // Do not overwrite the foreign setter-only descriptor (and do not
        // assign through it either): a write-only method cannot be read
        // back, so neither our accessor nor the assignment fallback can
        // discover it. The watcher still notices a later descriptor
        // replacement (e.g. the page deletes it and assigns a data method).
        watchListenerMethod(listener, name, own);
        continue;
      }
      if (descriptorUnreadable) {
        // Abort this method's installation (round-43): the descriptor
        // capture threw, so installing our accessor (or the assignment
        // fallback's wrapper) could overwrite the unknown original
        // method with an empty/stale box. Leave the original exactly as
        // found — plain-read dispatch still reaches it — and let the
        // watcher (whose resolve now also reads an unreadable descriptor
        // as unresolvable) pick the method up once it becomes readable.
        watchListenerMethod(listener, name, own);
        continue;
      }
      try {
        // Named getter/setter: `own.getter` lets resolveListenerMethod tell
        // our accessor apart from a foreign/data descriptor installed later.
        const listenerGetter = function () { return resolveListenerMethod(listener, name, own); };
        const listenerSetter = function (fn) {
          own.hasOwn = true;
          own.value = fn;
          // Run the shadowed foreign setter (own getter+setter's setter, or
          // the nearest prototype setter) for its side effects: without
          // this, installing our accessor would silently discard them.
          // Delivery stays via the box above, so a side-effect-only foreign
          // setter cannot break it. The reentry guard covers a foreign
          // setter that assigns this same property. A throwing foreign
          // setter is logged, not allowed to break replay below.
          // A prototype setter captured at instrumentation time may since
          // have been added/replaced on the prototype: when the captured
          // setter came from the prototype (or none existed then), re-resolve
          // it on every assignment instead of trusting the stale capture.
          let sourceSetter = own.sourceSetter;
          if (own.sourceSetterFromPrototype) {
            sourceSetter = findPrototypeSetter(listener, name);
            own.sourceSetter = sourceSetter;
            // Captured-at-assignment flag for resolveListenerMethod: the
            // prototype getter is consulted only when a prototype setter
            // existed for THIS assignment (resolved live just now), not
            // merely because one exists when the method is later read.
            own.hadPrototypeSetterAtAssignment = typeof sourceSetter === 'function';
          }
          if (sourceSetter && sourceSetter !== listenerSetter && !own.callingSourceSetter) {
            own.callingSourceSetter = true;
            try {
              sourceSetter.call(listener, fn);
            } catch (err) {
              safeConsoleError('[TruongPaper WebBridge] ' + name + ' setter error:', err);
            } finally {
              own.callingSourceSetter = false;
            }
          }
          // Reentrant assignment during the foreign setter replaced the box
          // (and the inner setter already replayed the newer fn): the outer
          // assignment is superseded and must not replay its stale fn.
          if (!own.hasOwn || own.value !== fn) return;
          if (typeof fn !== 'function') return;
          replay(fn);
        };
        Object.defineProperty(listener, name, {
          configurable: true,
          enumerable: true,
          // Forward to the listener's *current* method at access time (own
          // assignment or whatever the prototype chain now provides), never a
          // value captured at instrumentation time.
          get: listenerGetter,
          set: listenerSetter,
        });
        // Only claim this accessor as ours (`own.getter`/`own.setter`, which
        // resolveListenerMethod compares against the installed descriptor)
        // once defineProperty has actually installed it — verified by
        // descriptor identity. Pre-setting them before a define that is
        // refused would make resolve treat a foreign/previous getter as
        // ours (or recurse through it) instead of as a foreign getter.
        let installedDesc;
        try {
          installedDesc = Object.getOwnPropertyDescriptor(listener, name);
        } catch (err) {
          // Verification descriptor threw (round-43) AFTER defineProperty
          // above succeeded, so our accessor IS installed but cannot be
          // verified through a throwing descriptor trap. Claim it as ours
          // (`own.getter`/`own.setter`) and start the watcher instead of
          // falling through to the assignment fallback, whose plain read
          // would invoke this very getter while `own.getter` is still
          // unset — misclassified as a foreign getter and recursed
          // through (now reentry-guarded) — and then overwrite the
          // installed accessor with an empty-box wrapper.
          own.getter = listenerGetter;
          own.setter = listenerSetter;
          try { watchListenerMethod(listener, name, own); } catch (e) { /* best-effort */ }
          continue;
        }
        if (!installedDesc || installedDesc.get !== listenerGetter || installedDesc.set !== listenerSetter) {
          throw new Error('[TruongPaper WebBridge] accessor installation not verified for ' + name);
        }
        own.getter = listenerGetter;
        own.setter = listenerSetter;
        watchListenerMethod(listener, name, own);
        continue;
      } catch (err) {
        // Accessor rejected (non-configurable method, sealed/frozen object):
        // fall back to wrapping by assignment below instead of giving up on
        // this method (and, previously, on all of them via the marker abort).
      }
      try {
        // No accessor was installed (it was refused), so a plain lookup is
        // safe and includes an existing own data property the proto-walk in
        // resolveListenerMethod deliberately skips.
        // Capture the first *non-wrapper* method up the chain: on
        // re-instrumentation of a sealed listener `listener[name]` may be
        // an earlier wrapper of ours, and capturing it as `previous` made
        // the wrappers call each other in mutual recursion (each resolved
        // "current" to the other's wrapper). Wrappers are tagged and
        // unwrapped both here and at call time below.
        const previous = unwrapFallbackWrapper(listener[name]);
        // Dispatch-depth guard for this wrapper: a foreign setter that
        // stored a bound/wrapped *copy* of this wrapper (e.g.
        // `fn.bind(this)` or an arrow forwarding to it) defeats identity
        // checks — the copy is neither `wrapper` nor tagged — and
        // resolving `current` to that copy would call the wrapper from
        // itself without bound. Depth in the reentrant branch below is
        // capped by construction: level 1 may retry the active target
        // once, deeper levels dispatch only the captured previous
        // (unwrapped) fn, so a self-copy cycle terminates with the real
        // fn called once instead of overflowing the stack.
        let wrapperDispatchDepth = 0;
        let activeWrapperTarget;
        const wrapper = function (...args) {
          // Generation captured at ENTRY (round-47), before any
          // resolve/unwrap/record below can run a page getter: those
          // steps can dispatch a newer generation (delivering the
          // fresh payload reentrantly), and a capture taken only after
          // the resolve (the previous round-46 placement) compared
          // against the already-moved generation and passed the stale
          // `args` through. Both branches recheck against this entry
          // capture after resolving and again after recording.
          const generationAtEntry = payloadGeneration(name);
          // Delivery sequence at ENTRY (round-54): the
          // already-delivered-since rechecks below key off it — a
          // nested delivery made during the resolve/record steps
          // (seq after this point, recorded called) must suppress
          // this stale call instead of applying the payload twice.
          // Our own record below is written after this capture, so
          // the before-record recheck cannot self-match.
          const seqAtEntry = deliverySeq;
          if (wrapperDispatchDepth > 0) {
            // Re-entered while this wrapper is already dispatching: this
            // call arrived through a copy of the wrapper (or a recursive
            // call from the active target). Do not resolve again —
            // resolution is what produced the copy. At depth 1 the
            // active target gets one retry (it may be the real fn,
            // recursively calling the method); past that, resolve
            // through the wrapper's captured target chain (`previous`,
            // already unwrapped at install) only.
            const resolvedPrevious = unwrapFallbackWrapper(previous);
            const fromPrevious =
              typeof resolvedPrevious === 'function' && resolvedPrevious !== wrapper
                ? resolvedPrevious : undefined;
            const fromActive =
              wrapperDispatchDepth === 1
              && typeof activeWrapperTarget === 'function'
              && activeWrapperTarget !== wrapper
              && !isFallbackWrapper(activeWrapperTarget)
                ? activeWrapperTarget : undefined;
            const target = fromActive || fromPrevious;
            if (typeof target !== 'function') return undefined;
            const savedActiveTarget = activeWrapperTarget;
            activeWrapperTarget = target;
            wrapperDispatchDepth += 1;
            try {
              // Already-delivered recheck (round-54, twin below): the
              // target selection above can run page getters dispatching
              // this same payload generation to `target` reentrantly
              // (recorded called, seq after `seqAtEntry`) — suppress
              // this stale call instead of recording/applying twice.
              if (args.length && deliveredMatchesSince(listener, name, target, canonicalDeliveredPayload(args[0]), seqAtEntry)) return undefined;
              if (args.length) recordDelivery(listener, name, target, canonicalDeliveredPayload(args[0]));
              const seqAfterRecord = deliverySeq;
              // Generation recheck after recording (round-47, as in
              // the outer branch): the unwrap/record above can run a
              // page getter dispatching a newer generation whose fresh
              // payload already reached the target — suppress this
              // stale reentrant call instead of resurrecting the old
              // args after it. The `finally` still restores state.
              // Listener-identity recheck too (round-49, twin below),
              // and roll the record back to never-called on either
              // suppress: the target was never invoked, so leaving it
              // called (the record's default) would claim a delivery
              // that never happened.
              if (propertyListener !== listener
                  || (args.length && payloadGeneration(name) !== generationAtEntry)) {
                if (args.length) {
                  markDeliveryCalled(listener, name, target, canonicalDeliveredPayload(args[0]), false);
                }
                return undefined;
              }
              // Method-identity recheck before applying (round-51,
              // twin below): recording above can run a page getter
              // that replaces this method since `target` was selected
              // — invoking it would deliver to a handler no longer
              // installed (the replacement receives this payload via
              // its own setter/watcher replay, records unmarked here).
              // The recheck resolves only to COMPARE identities; the
              // call still goes to the depth-selected `target` above,
              // never to a fresh resolve (which is what produced the
              // wrapper copy this branch exists for). A
              // fresh-per-access getter is not a replacement and
              // proceeds; the re-resolves can themselves switch the
              // listener or dispatch a newer generation, so both are
              // rechecked last against the entry captures.
              if (methodIdentityStablyReplaced(
                    () => unwrapFallbackWrapper(resolveListenerMethod(listener, name, own)),
                    target)
                  || propertyListener !== listener
                  || (args.length && payloadGeneration(name) !== generationAtEntry)) {
                if (args.length) {
                  markDeliveryCalled(listener, name, target, canonicalDeliveredPayload(args[0]), false);
                }
                return undefined;
              }
              // Already-delivered recheck after recording (round-54,
              // twin below): the re-resolves above can run page getters
              // dispatching this same payload generation to `target`
              // (recorded called, seq after `seqAfterRecord` — our own
              // record is at/before it, so it cannot self-match). The
              // nested delivery stands; suppress this duplicate apply
              // (records stay called: the target did receive it).
              if (args.length && deliveredMatchesSince(listener, name, target, canonicalDeliveredPayload(args[0]), seqAfterRecord)) return undefined;
              // Generation/listener recheck AFTER that final check
              // (round-55): `deliveredMatchesSince` itself reads the
              // fallback identity / payload keys, which can run page
              // getters dispatching a newer generation (or switching
              // the listener) — applying now would resurrect the stale
              // `args` after the fresh payload. Suppress and roll this
              // call's record back to never-called (the target was
              // never invoked with it), as the rechecks above do.
              if (args.length && (propertyListener !== listener
                  || payloadGeneration(name) !== generationAtEntry)) {
                markDeliveryCalled(listener, name, target, canonicalDeliveredPayload(args[0]), false);
                return undefined;
              }
              const result = target.apply(this, args);
              return result;
            } catch (err) {
              if (args.length) recordDelivery(listener, name, target, canonicalDeliveredPayload(args[0]));
              throw err;
            } finally {
              wrapperDispatchDepth -= 1;
              activeWrapperTarget = savedActiveTarget;
            }
          }
          // Resolve at call time: the prototype may have gained the real
          // method since wrapping; never call a wrapper (ourselves or an
          // earlier one), only the first non-wrapper up the chain.
          const current = unwrapFallbackWrapper(resolveListenerMethod(listener, name, own));
          const target =
            typeof current === 'function' && current !== wrapper && !isFallbackWrapper(current)
              ? current
              : previous;
          if (typeof target === 'function') {
            // Generation recheck after resolving (round-47): the
            // resolve/unwrap above can run a page getter dispatching a
            // newer generation — already delivered reentrantly to this
            // target or its replacement — so suppress this stale call
            // before recording anything under the new generation.
            if (args.length && payloadGeneration(name) !== generationAtEntry) return undefined;
            // Listener-identity recheck before applying (round-49,
            // mirroring the dispatch/watcher/accessor rechecks): the
            // resolve above can run a page getter that reassigns the
            // current listener (its setter replay already delivered to
            // the new listener) without bumping this payload's
            // generation. Suppress the stale call before recording
            // anything under the superseded listener.
            if (propertyListener !== listener) return undefined;
            // Record under the resolved (unwrapped) target actually called,
            // not under this wrapper: dispatch/setter replays that resolve
            // to `target` must recognise a payload already delivered
            // through this fallback (e.g. when the assignment installing
            // this wrapper itself triggered a replay through an outer
            // setter, the outer replay then skips the same payload).
            const savedActiveTarget = activeWrapperTarget;
            activeWrapperTarget = target;
            wrapperDispatchDepth += 1;
            try {
              // Record before invoking (see `deliverProperties`) so a
              // reentrant reassignment during the target call cannot
              // duplicate-apply via an inner replay. `args[0]` here is
              // the deep copy handed to the callback: record under its
              // canonical source payload (interned in
              // `copyPayloadForDelivery`) so the record identity-matches
              // the cached/delta payload the other paths recorded,
              // instead of consuming a second dedupe slot per delivery.
              // Generation recheck after recording (round-46): the
              // record (fallback-wrapper identity reads) can run a
              // page getter that dispatches a newer generation — the
              // nested dispatch already delivered that fresh payload
              // (to this target, or to its replacement), so applying
              // with the now-stale `args` would resurrect the old
              // payload after the fresh one. Suppress this call; the
              // `finally` below still restores the dispatch state.
              // Compared against the ENTRY capture (round-47), not a
              // post-resolve capture: the resolve above has its own
              // recheck, and the record here is the last page-code step
              // before the call.
              // Already-delivered recheck (round-54): the resolve above
              // can run page getters dispatching this same payload
              // generation to `target` reentrantly (recorded called,
              // seq after `seqAtEntry`) — suppress this stale call
              // instead of recording/applying it a second time. Checked
              // BEFORE recording below, so our own record cannot
              // self-match.
              if (args.length && deliveredMatchesSince(listener, name, target, canonicalDeliveredPayload(args[0]), seqAtEntry)) return undefined;
              if (args.length) recordDelivery(listener, name, target, canonicalDeliveredPayload(args[0]));
              const seqAfterRecord = deliverySeq;
              // Listener-identity recheck before applying (round-49):
              // the record above can run a page getter that reassigns
              // the current listener without bumping this payload's
              // generation — the generation recheck alone would pass
              // and invoke the superseded listener's target. On either
              // suppress, roll the just-written record back to
              // never-called: it was recorded with the default
              // `called: true`, but the target is never invoked on
              // this path, so a later return of this listener must not
              // read it as delivered.
              if (propertyListener !== listener
                  || (args.length && payloadGeneration(name) !== generationAtEntry)) {
                if (args.length) {
                  markDeliveryCalled(listener, name, target, canonicalDeliveredPayload(args[0]), false);
                }
                return undefined;
              }
              // Method-identity recheck before applying (round-51,
              // twin above): recording above can run a page getter
              // that replaces this method since `target` was resolved
              // at entry — invoking it would deliver to a handler no
              // longer installed (the replacement receives this
              // payload via its own setter/watcher replay, records
              // unmarked here). A stable replacement — including a
              // stable non-function resolve — aborts; a
              // fresh-per-access getter is not a replacement and
              // proceeds with `target`. The re-resolves can themselves
              // switch the listener or dispatch a newer generation, so
              // both are rechecked last against the entry captures.
              if (methodIdentityStablyReplaced(
                    () => unwrapFallbackWrapper(resolveListenerMethod(listener, name, own)),
                    target)
                  || propertyListener !== listener
                  || (args.length && payloadGeneration(name) !== generationAtEntry)) {
                if (args.length) {
                  markDeliveryCalled(listener, name, target, canonicalDeliveredPayload(args[0]), false);
                }
                return undefined;
              }
              // Already-delivered recheck after recording (round-54):
              // the re-resolves above can run page getters dispatching
              // this same payload generation to `target` (recorded
              // called, seq after `seqAfterRecord` — our own record is
              // at/before it, so it cannot self-match). The nested
              // delivery stands; suppress this duplicate apply
              // (records stay called: the target did receive it).
              if (args.length && deliveredMatchesSince(listener, name, target, canonicalDeliveredPayload(args[0]), seqAfterRecord)) return undefined;
              // Generation/listener recheck AFTER that final check
              // (round-55, twin above): `deliveredMatchesSince` itself
              // reads the fallback identity / payload keys, which can
              // run page getters dispatching a newer generation (or
              // switching the listener) — applying now would resurrect
              // the stale `args` after the fresh payload. Suppress and
              // roll this call's record back to never-called (the
              // target was never invoked with it), as the rechecks
              // above do.
              if (args.length && (propertyListener !== listener
                  || payloadGeneration(name) !== generationAtEntry)) {
                markDeliveryCalled(listener, name, target, canonicalDeliveredPayload(args[0]), false);
                return undefined;
              }
              const result = target.apply(this, args);
              return result;
            } catch (err) {
              if (args.length) recordDelivery(listener, name, target, canonicalDeliveredPayload(args[0]));
              throw err;
            } finally {
              wrapperDispatchDepth -= 1;
              activeWrapperTarget = savedActiveTarget;
            }
          }
          return undefined;
        };
        tagFallbackWrapper(wrapper, previous);
        // Plain assignment: works for an existing writable property even when
        // defineProperty was refused. A later page assignment overwrites the
        // wrapper with no setter to intercept: the identity watcher below
        // (started unconditionally after this fallback) detects the resolved
        // method change within ~50ms and replays the buffered payload.
        listener[name] = wrapper;
      } catch (err) {
        // Frozen/non-extensible and unwritable: leave it alone; the dispatch
        // path checks whatever is currently installed on the object.
      }
      watchListenerMethod(listener, name, own);
    }
  };

  // Guarded install (round-43): a page/host-defined non-configurable
  // `wallpaperPropertyListener` (or a throwing `defineProperty` on an
  // exotic `window`) must not unwind out of the preload and lose the
  // dispatch/random-file definitions below. Without our accessor the
  // `syncPropertyListenerFromWindow` paths still pick a page-assigned
  // listener up at the next dispatch/watcher tick.
  // Pre-existing value captured BEFORE the accessor replaces the
  // property (round-51, mirroring the `__truongpaper_files_by_prop`
  // backing capture above and the `__truongpaper_set_paused` existing-
  // control capture): a listener assigned before this preload ran (a
  // page script that executed first, a host-injected assignment) sat in
  // a plain data property that our `defineProperty` would otherwise
  // silently replace with an accessor returning the still-undefined
  // captured `propertyListener` — the listener was lost for good, never
  // instrumented and never replayed to, and `syncPropertyListenerFromWindow`
  // only ever read it back through our own getter. The capture is a
  // guarded read (a throwing pre-existing getter captures nothing); on
  // a successful install the captured value becomes the backing store
  // and a truthy listener is adopted through the setter's legs below.
  let preExistingPropertyListener;
  let preExistingListenerCaptured = false;
  try {
    preExistingPropertyListener = window.wallpaperPropertyListener;
    preExistingListenerCaptured = true;
  } catch (err) { preExistingListenerCaptured = false; }
  try {
    Object.defineProperty(window, 'wallpaperPropertyListener', {
      configurable: true,
      enumerable: true,
      get() { return propertyListener; },
      set(listener) {
        propertyListener = listener;
        if (listener) {
          instrumentPropertyListener(listener);
          // Setter replay: consult `lastDelivered` (via `deliverProperties`)
          // so re-assigning a listener that already received the buffered
          // payloads does not deliver them again.
          deliverProperties(cachedProps, cachedGeneral, true);
          // Initial host-pause + directory snapshot for the newly
          // registered listener (round-37), guarded against a callback
          // above having already replaced it.
          if (propertyListener === listener) {
            try { deliverSetPausedValue(listener, hostPaused, false); } catch (err) { /* best-effort */ }
            try { deliverDirectorySnapshotToListener(listener); } catch (err) { /* best-effort */ }
          }
        }
      },
    });
    // Adopt the captured pre-existing listener (round-51, see the
    // capture note above): our getter now returns the backing store, so
    // restoring the captured value there keeps the very object the page
    // assigned visible through the accessor, and a truthy listener runs
    // the setter's legs (instrument -> buffered-props replay -> initial
    // paused/directory), each guarded so an exotic adopted listener
    // cannot lose the dispatch definitions below. A falsy capture
    // (null/undefined/…) is backing-only, exactly as a falsy assignment
    // through the setter above.
    if (preExistingListenerCaptured) {
      propertyListener = preExistingPropertyListener;
      if (preExistingPropertyListener) {
        try { instrumentPropertyListener(preExistingPropertyListener); } catch (err) { /* dispatch below still resolves its methods */ }
        try { deliverProperties(cachedProps, cachedGeneral, true); } catch (err) { /* best-effort */ }
        if (propertyListener === preExistingPropertyListener) {
          try { deliverSetPausedValue(preExistingPropertyListener, hostPaused, false); } catch (err) { /* best-effort */ }
          try { deliverDirectorySnapshotToListener(preExistingPropertyListener); } catch (err) { /* best-effort */ }
        }
      }
    }
  } catch (err) {
    safeConsoleError('[TruongPaper WebBridge] wallpaperPropertyListener install error:', err);
  }

  // Called by Rust backend on startup and whenever user changes a property in PropertyInspector
  window.__truongpaper_dispatch_properties = function (propsPayload, generalSettings) {
    // Whole-body guard (round-42): a hostile payload (throwing getters,
    // a Proxy whose traps/`Array.isArray` throw, exotic prototypes)
    // must never unwind out of this Rust-dispatched entry point into the
    // page/evaluate caller. Any throw — normalize, cache merge,
    // zero-key probe, or delivery — is logged and swallowed here; the
    // cache mutations above a throw point are the ones that already
    // landed (a merge whose right-hand side throws never assigns).
    try {
    // Normalize literal-arrived payloads up front: a `__proto__` property in
    // the Rust JS-literal dispatch arrives as the object's prototype, not an
    // own key (see `recoveredProtoValue`). Rebuilding each payload through
    // `normalizePayloadForDispatch` materializes it (at any depth) as an own
    // enumerable data property, so the cache merge, the delivery
    // records/coverage checks, and listener reads all see the same key set.
    if (propsPayload && typeof propsPayload === 'object' && !Array.isArray(propsPayload)) {
      propsPayload = normalizePayloadForDispatch(propsPayload);
    }
    if (generalSettings && typeof generalSettings === 'object' && !Array.isArray(generalSettings)) {
      generalSettings = normalizePayloadForDispatch(generalSettings);
    }
    if (propsPayload) {
      // Own-key merge via defineProperty (`assignOwnKeys`): Object.assign
      // would route an own `__proto__` key through the prototype setter,
      // replacing this object's prototype instead of storing the property.
      const previousProps = cachedProps;
      cachedProps = assignOwnKeys(assignOwnKeys({}, cachedProps), propsPayload);
      // Generation advance (round-30): an empty delta merged into an
      // already-empty buffer leaves the buffered content unchanged, so
      // it must NOT advance the buffer generation — otherwise a
      // zero-key delivery recorded at the previous generation (e.g. to
      // listener A before an A -> B -> A reassignment with an
      // intervening host `{}` dispatch, the general-only dispatch shape)
      // stops matching and the same empty payload re-delivers on
      // reassignment, breaking exact-once. The first empty dispatch
      // into a null buffer still advances (nothing was buffered before).
      if (!(previousProps && isZeroKeyPayload(previousProps) && isZeroKeyPayload(cachedProps))) {
        cachedPropsGeneration += 1;
      }
    }
    if (generalSettings) {
      const previousGeneral = cachedGeneral;
      cachedGeneral = generalSettings;
      // Empty-into-empty wholesale replacement likewise keeps the
      // generation (see the props note above).
      if (!(previousGeneral && isZeroKeyPayload(previousGeneral) && isZeroKeyPayload(cachedGeneral))) {
        cachedGeneralGeneration += 1;
      }
    }
    deliverProperties(propsPayload, generalSettings);
    } catch (err) {
      safeConsoleError('[TruongPaper WebBridge] dispatch properties error:', err);
    }
  };

  // 3. Random file helper for directory properties. Always answers the callback (with
  // '' on a miss, as in WE) so pages awaiting it never hang. The answer is
  // delivered asynchronously (queueMicrotask) with the callback's errors
  // isolated, so a throwing callback never unwinds this caller. Picks come
  // from a per-property shuffled bag (WE's shuffled cycle): every file is
  // served once before any repeats, and a reshuffle avoids an immediate
  // repeat of the previous pick when the list has more than one file.
  const randomBags = new Map();
  // Bounded bag cache (round-37): a strong Map keyed by property name
  // grew without limit as pages requested files for ever-new names.
  // Cap it like the other caches here; eviction is oldest-first by
  // insertion order, with use refreshing an entry to the recent end —
  // evicting only loses the no-repeat shuffle memory for that property.
  const RANDOM_BAG_LIMIT = 64;
  const sameFileList = (a, b) => a.length === b.length && a.every((v, i) => v === b[i]);
  const pickFromBag = (propertyName, items) => {
    let state = randomBags.get(propertyName);
    // A changed list (a rebuilt snapshot, in-place edits) resets the bag;
    // the previous pick is carried over so the no-immediate-repeat rule
    // still applies against it when it is present in the new list.
    if (!state || !sameFileList(state.items, items)) {
      state = {
        items: items.slice(),
        bag: [],
        lastPick: state ? state.lastPick : undefined,
        hasLastPick: state ? state.hasLastPick : false,
      };
      // delete+set refreshes insertion order for a replaced entry, then
      // evict oldest-first past the cap (round-37).
      randomBags.delete(propertyName);
      randomBags.set(propertyName, state);
      while (randomBags.size > RANDOM_BAG_LIMIT) {
        const first = randomBags.keys().next();
        if (!first || first.done) break;
        randomBags.delete(first.value);
      }
    } else {
      // LRU touch: a bag in active use must not be the eviction victim.
      randomBags.delete(propertyName);
      randomBags.set(propertyName, state);
    }
    if (state.bag.length === 0) {
      // Fisher-Yates shuffle of a fresh copy; draws pop from the end.
      const bag = state.items.slice();
      for (let i = bag.length - 1; i > 0; i--) {
        // Validated random draw (round-48): `Math.random` is
        // page-replaceable, and a tampered/non-conforming result
        // (NaN, negative, >= 1, non-finite, non-number, or a throw)
        // would floor to an out-of-range/NaN index and corrupt the
        // bag (undefined holes, phantom properties). Only a finite
        // number in [0, 1) is used; anything else falls back to
        // index 0, keeping the bag a permutation of the items.
        let r;
        try { r = Math.random(); } catch (err) { r = undefined; }
        const j = (typeof r === 'number' && r >= 0 && r < 1)
          ? Math.max(0, Math.min(i, Math.floor(r * (i + 1))))
          : 0;
        [bag[i], bag[j]] = [bag[j], bag[i]];
      }
      // Avoid an immediate repeat across the reshuffle boundary: if the
      // next draw (the bag's end) is the previous pick, swap it with the
      // last other entry that differs from it.
      if (bag.length > 1 && state.hasLastPick && bag[bag.length - 1] === state.lastPick) {
        for (let i = bag.length - 2; i >= 0; i--) {
          if (bag[i] !== state.lastPick) {
            [bag[bag.length - 1], bag[i]] = [bag[i], bag[bag.length - 1]];
            break;
          }
        }
      }
      state.bag = bag;
    }
    const pick = state.bag.pop();
    state.lastPick = pick;
    state.hasLastPick = true;
    return pick;
  };
  const deliverRandomFile = (propertyName, callback, value) => {
    // Once-guard (round-46): the scheduling legs below can both run
    // `invoke` for one request — a scheduling function that invokes
    // its callback and then throws (caught → direct invoke), or a
    // promise leg that fires synchronously then throws — which would
    // answer the requester twice. The first invocation wins.
    let invoked = false;
    const invoke = () => {
      if (invoked) return;
      invoked = true;
      try {
        callback(propertyName, value);
      } catch (err) {
        safeConsoleError('[TruongPaper WebBridge] Random file callback error:', err);
      }
    };
    // queueMicrotask where available (real webviews); some embeddings
    // (fresh vm contexts) lack the global, where a resolved promise is
    // the same microtask turn. Either way the callback never runs
    // synchronously inside the request call — unless scheduling itself
    // throws (round-37), in which case invoke directly rather than
    // leaving the requester unanswered.
    try {
      if (typeof queueMicrotask === 'function') {
        queueMicrotask(invoke);
        return;
      }
    } catch (err) { /* fall through to the promise leg */ }
    try {
      Promise.resolve().then(invoke);
    } catch (err) {
      invoke();
    }
  };
  window.wallpaperRequestRandomFileForProperty = function (propertyName, callback) {
    if (typeof callback !== 'function') return;
    // Whole-handler guard (round-37): the snapshot read, per-element
    // reads, the bag pick and even the safe-console warn can all throw on an
    // exotic page (throwing snapshot getter, throwing array-element
    // getters, a replaced console) — none of that may leave the
    // requester unanswered. Any failure answers '' exactly once.
    let answered = false;
    const answer = (value) => {
      if (answered) return;
      answered = true;
      deliverRandomFile(propertyName, callback, value);
    };
    try {
      // Reconcile the directory snapshot on requests too (round-37,
      // item 3): a snapshot that bypassed the accessor setter, or a
      // directory method attached since registration, is delivered
      // here before answering. Guarded separately so a reconcile
      // failure never costs the random pick below.
      try {
        let switched = false;
        try { switched = syncPropertyListenerFromWindow(); } catch (err) { switched = false; }
        if (switched) {
          try { deliverProperties(cachedProps, cachedGeneral, true); } catch (err) { /* best-effort */ }
          // Initial paused+directory for the switched-in listener,
          // after its props (round-38); the reconcile below then
          // dedupes against the helper's directory delivery.
          deliverSwitchedListenerInitialState(propertyListener);
        }
        if (propertyListener) deliverDirectorySnapshotToListener(propertyListener);
      } catch (err) { /* best-effort */ }
      // Own-property lookup only, through a Map: inherited members
      // (`constructor`, `hasOwnProperty`, ...) are not file lists and must
      // miss ('' below), and a Map (like an `Object.create(null)` map)
      // treats `__proto__` as an ordinary key instead of the prototype
      // accessor a plain-object read would hit. The Rust snapshot is an
      // object literal, where a `__proto__` entry instead *sets the
      // prototype* to its array value and creates no own property —
      // `directoryMapFromSource` recovers that entry from an array
      // prototype when no own one exists.
      // Stale-overwrite guard (round-53, mirroring
      // `snapshotFromLiveDirectorySource`): capture the current
      // snapshot map as the token BEFORE reading/converting the
      // source. Both steps can run page code (a redefined source
      // getter, accessor values, proxy traps) that assigns a newer
      // snapshot — its setter reconcile runs reentrantly and installs
      // a fresh `directorySnapshotMap`. If the token moved, the map
      // converted here is stale: assigning it (and its source) would
      // overwrite the fresh snapshot, and the pick below would answer
      // from the superseded file list. Serve the pick (and leave the
      // fresh source/token state untouched) from the fresh map
      // instead; the nested reconcile already delivered its diffs.
      const directoryToken = directorySnapshotMap;
      const filesByProp = window.__truongpaper_files_by_prop;
      const convertedByProp = directoryMapFromSource(filesByProp);
      const byProp = directorySnapshotMap !== directoryToken
        ? directorySnapshotMap : convertedByProp;
      if (directorySnapshotMap === directoryToken) {
        try {
          directorySnapshotMap = byProp;
          lastDirectorySource = filesByProp;
          hasDirectorySource = true;
        } catch (err) { /* baseline tracking is best-effort */ }
      }
      const list = byProp.get(propertyName);
      // Sparse holes (round-44): a hole reads back as `undefined`, and
      // pushing it put `undefined` into the pick bag — the callback
      // could then be answered `undefined` instead of a file or ''.
      // Skip holes (and explicit `undefined` elements) entirely; a
      // list of only holes therefore answers '' below, like a miss.
      // Explicit `null` elements are skipped too (round-45): a null
      // pick would answer the callback `null` instead of a file/''.
      const items = [];
      if (list) {
        for (let i = 0; i < list.length; i++) {
          if (!(i in list)) continue;
          const item = list[i];
          if (item !== undefined && item !== null) items.push(item);
        }
      }
      if (items.length > 0) {
        answer(pickFromBag(propertyName, items));
      } else {
        safeConsoleWarn('[TruongPaper WebBridge] No files known for property:', propertyName);
        answer('');
      }
    } catch (err) {
      safeConsoleWarn('[TruongPaper WebBridge] Random file request failed:', err);
      try { answer(''); } catch (e) { /* guarded: nothing left to answer with */ }
    }
  };
})();
