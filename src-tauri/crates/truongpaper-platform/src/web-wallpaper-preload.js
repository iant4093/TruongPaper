// src-tauri/crates/truongpaper-platform/src/web-wallpaper-preload.js
(function () {
  'use strict';

  const audioCallbacks = [];
  const audioErrorCounts = new Map();
  window.__truongpaper_fps_limit = 60;

  // 1. Wallpaper Engine Audio Listener Registration (128-float array: 0..63 Left, 64..127 Right)
  // Returns an unsubscribe function (Wallpaper Engine ignores the return value).
  window.wallpaperRegisterAudioListener = function (callback) {
    if (typeof callback !== 'function') return function () {};
    if (!audioCallbacks.includes(callback)) {
      audioCallbacks.push(callback);
    }
    return function () {
      const at = audioCallbacks.indexOf(callback);
      if (at >= 0) audioCallbacks.splice(at, 1);
      audioErrorCounts.delete(callback);
    };
  };

  // Called by Rust backend at 60 Hz with a 128-element Array<number>
  window.__truongpaper_dispatch_audio = function (stereo128Array) {
    // Iterate a snapshot copy: callbacks may register/unregister (or throw and be
    // pruned) during dispatch, which would corrupt live-array index iteration.
    const snapshot = audioCallbacks.slice().reverse();
    for (const cb of snapshot) {
      try {
        cb(stereo128Array);
        audioErrorCounts.delete(cb);
      } catch (err) {
        // A consistently throwing listener is pruned after 3 strikes instead of spamming
        // the console (and burning frame time) forever; fresh closures from re-init are
        // new registrations and get their own budget.
        const n = (audioErrorCounts.get(cb) || 0) + 1;
        if (n >= 3) {
          const at = audioCallbacks.indexOf(cb);
          if (at >= 0) audioCallbacks.splice(at, 1);
          audioErrorCounts.delete(cb);
          console.error('[TruongPaper WebBridge] Audio callback removed after repeated errors:', err);
        } else {
          audioErrorCounts.set(cb, n);
          console.error('[TruongPaper WebBridge] Audio callback error:', err);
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
  let propertyListener = undefined;
  // Successful deliveries per listener+method: a small bounded set of
  // {fn, payload} pairs (by identity), so the late-appearance watcher below
  // can replay a buffered payload to a newly-appearing method exactly once —
  // never duplicating a delivery the setter/dispatch path already made with
  // that same payload object, and never re-delivering to a method that
  // returns (A -> B -> A) while the same payload is still buffered (a single
  // remembered pair per method forgot A as soon as B was delivered to).
  const lastDelivered = new WeakMap();
  const DELIVERED_SET_LIMIT = 8;
  const recordDelivery = (listener, name, fn, payload) => {
    try {
      let rec = lastDelivered.get(listener);
      if (!rec) {
        rec = {};
        lastDelivered.set(listener, rec);
      }
      let entries = rec[name];
      if (!Array.isArray(entries)) {
        entries = [];
        rec[name] = entries;
      }
      for (let i = entries.length - 1; i >= 0; i--) {
        if (entries[i].fn === fn && entries[i].payload === payload) entries.splice(i, 1);
      }
      entries.push({ fn, payload });
      while (entries.length > DELIVERED_SET_LIMIT) entries.shift();
    } catch (err) { /* non-object listener: delivery tracking is best-effort */ }
  };
  const deliveredMatches = (listener, name, fn, payload) => {
    try {
      const rec = lastDelivered.get(listener);
      const entries = rec && rec[name];
      return !!entries && entries.some((e) => e.fn === fn && e.payload === payload);
    } catch (err) {
      return false;
    }
  };
  // Last payload the watcher replayed per listener+method, regardless of the
  // function identity it replayed to. A getter that returns a fresh bound
  // function on every access defeats fn-identity dedupe (the resolved fn
  // differs every 50 ms tick); the watcher still replays at most once per
  // payload per method unless the payload itself changed.
  const watcherReplayed = new WeakMap();
  const watcherReplayMatches = (listener, name, payload) => {
    try {
      const rec = watcherReplayed.get(listener);
      return !!rec && rec[name] === payload;
    } catch (err) {
      return false;
    }
  };
  const recordWatcherReplay = (listener, name, payload) => {
    try {
      let rec = watcherReplayed.get(listener);
      if (!rec) {
        rec = {};
        watcherReplayed.set(listener, rec);
      }
      rec[name] = payload;
    } catch (err) { /* best-effort, as above */ }
  };
  // Listeners already instrumented, by object identity. A WeakSet needs no
  // property on the listener, so it also covers frozen/non-extensible
  // listeners whose marker property cannot be defined (those previously
  // accumulated a fresh pair of watchers on every assignment).
  const instrumentedListeners = new WeakSet();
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
  const deliverProperties = (propsPayload, generalSettings, consultDelivered) => {
    // Capture the listener once at dispatch start: both methods go to the
    // same snapshot even if the first callback reassigns
    // `wallpaperPropertyListener` mid-dispatch.
    const listener = propertyListener;
    if (!listener) return;
    for (const [name, payload] of [
      ['applyUserProperties', propsPayload],
      ['applyGeneralProperties', generalSettings],
    ]) {
      if (!payload) continue;
      // Record the *merged* buffered payload (what the watcher/setter
      // replay paths compare against), not the raw dispatch delta: for
      // user properties `payload` here may be just the delta, while the
      // buffered/replayed payload is the merged `cachedProps`. Recording
      // the delta made watcher dedupe miss and replay the merged payload
      // a second time. General settings are replaced wholesale, so their
      // merged payload is the payload itself. Computed before the call so
      // a throwing method can still be marked attempted below.
      const deliveredPayload =
        name === 'applyUserProperties' ? (cachedProps || payload) : (cachedGeneral || payload);
      try {
        // Resolve the method at call time through the listener's getter on
        // every dispatch — never a function snapshot captured earlier, so a
        // method replaced on the instance/prototype since is the one called.
        // The read is inside the try: a throwing getter for one method must
        // not break delivery of the other.
        const fn = listener[name];
        if (typeof fn !== 'function') continue;
        if (consultDelivered && deliveredMatches(listener, name, fn, deliveredPayload)) continue;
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
        fn.call(listener, payload);
        recordDelivery(listener, name, fn, deliveredPayload);
        // Also record the watcher-replay marker (shared dedupe): a getter
        // returning a fresh bound function per access defeats fn-identity
        // `deliveredMatches` in the watcher, and without this marker the
        // watcher would replay the same payload again on its next tick.
        recordWatcherReplay(listener, name, deliveredPayload);
      } catch (err) {
        // Mark the attempt (fn-agnostic, per method name) so a throwing
        // fresh-bound method is not retried every watcher tick with the
        // same payload.
        recordWatcherReplay(listener, name, deliveredPayload);
        console.error('[TruongPaper WebBridge] ' + name + ' error:', err);
      }
    }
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
  // Resolve a listener method *now*, at call time: an own value set through
  // the accessor wins; otherwise walk the prototype chain (skipping the
  // listener itself, whose accessor would recurse) so a method replaced on a
  // prototype after instrumentation is seen, not the snapshot captured when
  // the accessor was installed.
  const resolveListenerMethod = (listener, name, own) => {
    // Live own-descriptor check on every resolve (no stale snapshot): a data
    // property installed/replaced after instrumentation wins as-is; a foreign
    // getter is called live; only *our* accessor defers to the own-value box
    // / prototype walk below. If our accessor was deleted, the stale box is
    // ignored and the prototype chain decides.
    let ownDesc;
    try {
      ownDesc = Object.getOwnPropertyDescriptor(listener, name);
    } catch (err) {
      ownDesc = undefined;
    }
    if (ownDesc) {
      if ('value' in ownDesc) return unwrapFallbackWrapper(ownDesc.value);
      if (ownDesc.get && ownDesc.get !== own.getter) {
        try { return unwrapFallbackWrapper(ownDesc.get.call(listener)); }
        catch (err) { return undefined; }
      }
      if (ownDesc.get === own.getter) {
        // A value assigned through our setter (`own.hasOwn`) wins over the
        // original getter captured at instrumentation time: the page's
        // later assignment replaces the method the getter used to return.
        if (own.hasOwn) return unwrapFallbackWrapper(own.value);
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
    let proto = Object.getPrototypeOf(listener);
    while (proto) {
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
    return undefined;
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
      while (proto) {
        const desc = Object.getOwnPropertyDescriptor(proto, name);
        if (desc) return typeof desc.set === 'function' ? desc.set : undefined;
        proto = Object.getPrototypeOf(proto);
      }
    } catch (err) { /* exotic prototype chain: no setter to preserve */ }
    return undefined;
  };
  // Polls the *resolved* identity of one listener method. This covers the
  // two late-appearance paths no assignment-time hook can see: a method
  // appearing on the prototype after the listener was assigned (instance
  // accessors shadow the prototype, so nothing fires), and a page assignment
  // overwriting the fallback wrapper (no setter exists on that path). When
  // the resolved method changes to a function that has not yet received the
  // current buffered payload, replay that payload to it (once per
  // fn+payload, via `lastDelivered`). Stops when the listener is replaced.
  const watchListenerMethod = (listener, name, own) => {
    let lastSeen;
    try {
      lastSeen = resolveListenerMethod(listener, name, own);
    } catch (err) {
      lastSeen = undefined;
    }
    try {
      const timer = setInterval(() => {
        try {
          if (propertyListener !== listener) {
            clearInterval(timer);
            // Allow a later reassignment of this same listener to be
            // instrumented (and watched) again: without clearing, the
            // instrumented marker/WeakSet entry made re-instrumentation a
            // no-op and this watcher never restarted.
            try { instrumentedListeners.delete(listener); } catch (err) { /* best-effort */ }
            try { delete listener.__truongpaperPropsInstrumented; } catch (err) { /* best-effort */ }
            return;
          }
          const current = resolveListenerMethod(listener, name, own);
          if (current === lastSeen) return;
          lastSeen = current;
          if (typeof current !== 'function') return;
          const payload = name === 'applyUserProperties' ? cachedProps : cachedGeneral;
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
          try {
            current.call(listener, payload);
            recordDelivery(listener, name, current, payload);
            recordWatcherReplay(listener, name, payload);
          } catch (err) {
            // Mark the attempt fn-agnostically (per method name + payload):
            // a throwing fresh-bound method resolves to a new identity
            // every tick, so without this marker it would be retried (and
            // log) every 50 ms with the same payload. It is retried only
            // when the buffered payload itself changes.
            recordWatcherReplay(listener, name, payload);
            console.error('[TruongPaper WebBridge] ' + name + ' error:', err);
          }
        } catch (err) { /* the watcher must never break the page */ }
      }, 50);
    } catch (err) { /* no timers in this environment: dispatch-time delivery still works */ }
  };
  const instrumentPropertyListener = (listener) => {
    if (!listener || (typeof listener !== 'object' && typeof listener !== 'function')) return;
    // Identity-based guard first: a WeakSet entry needs no property on the
    // listener, so frozen/non-extensible listeners (whose marker property
    // cannot be defined) are still instrumented exactly once instead of
    // accumulating a fresh pair of watchers on every assignment. The
    // watcher clears this entry when it stops (listener replaced), so a
    // later reassignment of the same listener re-instruments.
    try {
      if (instrumentedListeners.has(listener)) return;
      instrumentedListeners.add(listener);
    } catch (err) { /* WeakSet is best-effort for exotic objects; fall through */ }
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
    for (const name of ['applyUserProperties', 'applyGeneralProperties']) {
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
        own = { hasOwn: false, value: undefined, getter: undefined, sourceGetter: undefined, sourceSetter: undefined, setter: undefined, callingSourceSetter: false };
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
      try {
        const existing = Object.getOwnPropertyDescriptor(listener, name);
        if (existing && 'value' in existing) {
          own.hasOwn = true;
          own.value = unwrapFallbackWrapper(existing.value);
          own.sourceGetter = undefined;
          // An own data property shadows any prototype setter (assignment
          // never calls it), so there is no foreign setter to preserve.
          own.sourceSetter = undefined;
        } else if (existing && existing.get && existing.get !== own.getter) {
          own.sourceGetter = existing.get;
          // Getter+setter foreign accessor: installing our accessor below
          // would discard the foreign setter. Capture it (unless it is a
          // setter of ours left behind by a mixed redefinition) so our
          // setter can still run its side effects on assignment.
          own.sourceSetter = (typeof existing.set === 'function' && existing.set !== own.setter)
            ? existing.set : undefined;
          own.hasOwn = false;
          own.value = undefined;
        } else if (existing && !existing.get && existing.set) {
          // Setter-only foreign accessor: there is no getter to capture the
          // method through, so clear the (possibly stale, reused) box and
          // preserve the foreign setter below instead of overwriting its
          // descriptor (see the `preserveForeignSetter` guard).
          own.hasOwn = false;
          own.value = undefined;
          own.sourceGetter = undefined;
          own.sourceSetter = undefined;
          preserveForeignSetter = true;
        } else if (!existing) {
          own.hasOwn = false;
          own.value = undefined;
          own.sourceGetter = undefined;
          // No own descriptor: our accessor shadows any prototype setter
          // (setter-only or getter+setter). Capture the nearest one so
          // assignments through our setter still run its side effects;
          // delivery itself stays via the own-value box. A prototype
          // getter is not captured: resolve walks the chain live.
          own.sourceSetter = findPrototypeSetter(listener, name);
        }
      } catch (err) { /* unreadable descriptor: resolve dynamically below */ }
      const replay = (fn) => {
        let payload = null;
        try {
          // Only the *active* listener replays: an instrumented listener
          // that has been replaced keeps its setter, and a late assignment
          // on it must not receive payloads meant for the current listener.
          if (propertyListener !== listener) return;
          // Late-attach replay must keep the listener as receiver: pages may
          // rely on `this` when a method is attached after the payload arrived.
          // Consult the delivered set first: re-attaching (or re-assigning)
          // a method that already received this exact buffered payload via
          // dispatch/the watcher must not deliver it a second time.
          payload =
            name === 'applyUserProperties' ? cachedProps :
            name === 'applyGeneralProperties' ? cachedGeneral : null;
          if (!payload) return;
          if (deliveredMatches(listener, name, fn, payload)) return;
          fn.call(listener, payload);
          recordDelivery(listener, name, fn, payload);
          recordWatcherReplay(listener, name, payload);
        } catch (err) {
          // Record the attempt per-fn as well as fn-agnostically: a stable
          // throwing fn resolved by the watcher on its next tick must not be
          // invoked a second time with the same payload (its `lastSeen`
          // change would otherwise replay it, duplicating partial init).
          if (payload) {
            recordDelivery(listener, name, fn, payload);
            recordWatcherReplay(listener, name, payload);
          }
          console.error('[TruongPaper WebBridge] ' + name + ' error:', err);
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
          if (own.sourceSetter && own.sourceSetter !== listenerSetter && !own.callingSourceSetter) {
            own.callingSourceSetter = true;
            try {
              own.sourceSetter.call(listener, fn);
            } catch (err) {
              console.error('[TruongPaper WebBridge] ' + name + ' setter error:', err);
            } finally {
              own.callingSourceSetter = false;
            }
          }
          if (typeof fn !== 'function') return;
          replay(fn);
        };
        own.getter = listenerGetter;
        own.setter = listenerSetter;
        Object.defineProperty(listener, name, {
          configurable: true,
          enumerable: true,
          // Forward to the listener's *current* method at access time (own
          // assignment or whatever the prototype chain now provides), never a
          // value captured at instrumentation time.
          get: listenerGetter,
          set: listenerSetter,
        });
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
        const wrapper = function (...args) {
          // Resolve at call time: the prototype may have gained the real
          // method since wrapping; never call a wrapper (ourselves or an
          // earlier one), only the first non-wrapper up the chain.
          const current = unwrapFallbackWrapper(resolveListenerMethod(listener, name, own));
          const target =
            typeof current === 'function' && current !== wrapper && !isFallbackWrapper(current)
              ? current
              : previous;
          if (typeof target === 'function') {
            return target.apply(this, args);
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
      }
    },
  });

  // Called by Rust backend on startup and whenever user changes a property in PropertyInspector
  window.__truongpaper_dispatch_properties = function (propsPayload, generalSettings) {
    if (propsPayload) {
      cachedProps = Object.assign({}, cachedProps, propsPayload);
    }
    if (generalSettings) {
      cachedGeneral = generalSettings;
    }
    deliverProperties(propsPayload, generalSettings);
  };

  // 3. Random file helper for directory properties. Always answers the callback (with
  // null on a miss) so pages awaiting it never hang.
  window.wallpaperRequestRandomFileForProperty = function (propertyName, callback) {
    const list = window.__truongpaper_files_by_prop && window.__truongpaper_files_by_prop[propertyName];
    if (list && list.length > 0 && typeof callback === 'function') {
      const pick = list[Math.floor(Math.random() * list.length)];
      callback(propertyName, pick);
    } else if (typeof callback === 'function') {
      console.warn('[TruongPaper WebBridge] No files known for property:', propertyName);
      callback(propertyName, null);
    }
  };
})();
