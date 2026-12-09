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
  const deliverProperties = (propsPayload, generalSettings) => {
    if (!propertyListener) return;
    if (
      propsPayload &&
      typeof propertyListener.applyUserProperties === 'function'
    ) {
      try {
        propertyListener.applyUserProperties(propsPayload);
      } catch (err) {
        console.error('[TruongPaper WebBridge] applyUserProperties error:', err);
      }
    }
    if (
      generalSettings &&
      typeof propertyListener.applyGeneralProperties === 'function'
    ) {
      try {
        propertyListener.applyGeneralProperties(generalSettings);
      } catch (err) {
        console.error('[TruongPaper WebBridge] applyGeneralProperties error:', err);
      }
    }
  };
  // A page may assign the listener object first and attach `applyUserProperties`
  // (or `applyGeneralProperties`) to that existing object only later; assignment-
  // time replay alone would then never deliver the buffered payloads. Instrument
  // both methods with accessor properties so attaching a method later also
  // replays the corresponding buffered payload.
  // Resolve a listener method *now*, at call time: an own value set through
  // the accessor wins; otherwise walk the prototype chain (skipping the
  // listener itself, whose accessor would recurse) so a method replaced on a
  // prototype after instrumentation is seen, not the snapshot captured when
  // the accessor was installed.
  const resolveListenerMethod = (listener, name, own) => {
    if (own.hasOwn) return own.value;
    let proto = Object.getPrototypeOf(listener);
    while (proto) {
      const desc = Object.getOwnPropertyDescriptor(proto, name);
      if (desc) {
        if ('value' in desc) return desc.value;
        if (desc.get) {
          try { return desc.get.call(listener); } catch (err) { return undefined; }
        }
        return undefined;
      }
      proto = Object.getPrototypeOf(proto);
    }
    return undefined;
  };
  const instrumentPropertyListener = (listener) => {
    if (!listener || (typeof listener !== 'object' && typeof listener !== 'function')) return;
    try {
      if (listener.__truongpaperPropsInstrumented) return;
      Object.defineProperty(listener, '__truongpaperPropsInstrumented', {
        configurable: true,
        value: true,
      });
    } catch (err) {
      // Marker cannot be defined (frozen/non-extensible listener): do NOT abort
      // instrumentation wholesale — fall through and try each method anyway
      // (writable existing methods can still be wrapped by assignment below).
      // Assignment-time replay in the setter of `wallpaperPropertyListener`
      // still applies regardless.
    }
    for (const name of ['applyUserProperties', 'applyGeneralProperties']) {
      // Own value assigned through the accessor, if any. Kept in a box so the
      // assignment fallback's wrapper can share the same call-time resolution.
      const own = { hasOwn: false, value: undefined };
      // Capture a pre-existing *own* method before the accessor replaces its
      // descriptor (an own data property shadows the prototype, so it is the
      // current method; resolveListenerMethod's proto-walk alone would miss
      // it and return undefined / a prototype method). Prototype-only methods
      // stay unresolved here so the getter tracks later prototype changes.
      try {
        const existing = Object.getOwnPropertyDescriptor(listener, name);
        if (existing && 'value' in existing) {
          own.hasOwn = true;
          own.value = existing.value;
        } else if (existing && existing.get) {
          const v = existing.get.call(listener);
          if (v !== undefined) { own.hasOwn = true; own.value = v; }
        }
      } catch (err) { /* unreadable descriptor: resolve dynamically below */ }
      const replay = (fn) => {
        try {
          // Late-attach replay must keep the listener as receiver: pages may
          // rely on `this` when a method is attached after the payload arrived.
          if (name === 'applyUserProperties' && cachedProps) {
            fn.call(listener, cachedProps);
          } else if (name === 'applyGeneralProperties' && cachedGeneral) {
            fn.call(listener, cachedGeneral);
          }
        } catch (err) {
          console.error('[TruongPaper WebBridge] ' + name + ' error:', err);
        }
      };
      try {
        Object.defineProperty(listener, name, {
          configurable: true,
          enumerable: true,
          // Forward to the listener's *current* method at access time (own
          // assignment or whatever the prototype chain now provides), never a
          // value captured at instrumentation time.
          get() { return resolveListenerMethod(listener, name, own); },
          set(fn) {
            own.hasOwn = true;
            own.value = fn;
            if (typeof fn !== 'function') return;
            replay(fn);
          },
        });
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
        const previous = listener[name];
        const wrapper = function (...args) {
          // Resolve at call time: the prototype may have gained the real
          // method since wrapping; never call the wrapper itself.
          const current = resolveListenerMethod(listener, name, own);
          const target = (typeof current === 'function' && current !== wrapper) ? current : previous;
          if (typeof target === 'function') {
            return target.apply(this, args);
          }
          return undefined;
        };
        // Plain assignment: works for an existing writable property even when
        // defineProperty was refused. A later page assignment overwrites the
        // wrapper (no late-attach replay on that path — assignment-time and
        // dispatch-time delivery still reach whatever is installed then).
        listener[name] = wrapper;
      } catch (err) {
        // Frozen/non-extensible and unwritable: leave it alone; the dispatch
        // path checks whatever is currently installed on the object.
      }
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
        deliverProperties(cachedProps, cachedGeneral);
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
