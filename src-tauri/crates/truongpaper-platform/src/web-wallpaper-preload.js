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
    for (let i = audioCallbacks.length - 1; i >= 0; i--) {
      const cb = audioCallbacks[i];
      try {
        cb(stereo128Array);
        audioErrorCounts.delete(cb);
      } catch (err) {
        // A consistently throwing listener is pruned after 3 strikes instead of spamming
        // the console (and burning frame time) forever; fresh closures from re-init are
        // new registrations and get their own budget.
        const n = (audioErrorCounts.get(cb) || 0) + 1;
        if (n >= 3) {
          audioCallbacks.splice(i, 1);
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
  Object.defineProperty(window, 'wallpaperPropertyListener', {
    configurable: true,
    enumerable: true,
    get() { return propertyListener; },
    set(listener) {
      propertyListener = listener;
      if (listener) {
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
