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
  const instrumentPropertyListener = (listener) => {
    if (!listener || (typeof listener !== 'object' && typeof listener !== 'function')) return;
    try {
      if (listener.__truongpaperPropsInstrumented) return;
      Object.defineProperty(listener, '__truongpaperPropsInstrumented', {
        configurable: true,
        value: true,
      });
    } catch (err) {
      return; // frozen/non-extensible listener: assignment-time replay still applies
    }
    for (const name of ['applyUserProperties', 'applyGeneralProperties']) {
      let current;
      try {
        current = listener[name];
      } catch (err) {
        continue;
      }
      try {
        Object.defineProperty(listener, name, {
          configurable: true,
          enumerable: true,
          get() { return current; },
          set(fn) {
            current = fn;
            if (typeof fn !== 'function') return;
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
          },
        });
      } catch (err) {
        // Non-configurable method (e.g. on a prototype): leave it alone; the
        // dispatch path checks whatever is currently installed on the object.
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
